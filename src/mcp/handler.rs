//! rmcp [`ServerHandler`] in front of [`McpSession`].
//!
//! rmcp owns the protocol: framing, the `initialize` lifecycle,
//! protocol-version negotiation (2024-11-05 through 2026-07-28),
//! `server/discover`, and the stateless per-request mode the
//! 2026-07-28 revision introduced. This module only translates rmcp's
//! typed requests into the JSON handlers on [`McpSession`] and back, so
//! every tool and resource behaves exactly as it does through
//! [`McpSession::handle_frame`].
//!
//! # Which `McpSession` serves a request
//!
//! * stdio and the daemon's Unix socket: one session per connection,
//!   fixed up front ([`MnemeHandler::fixed`]).
//! * Streamable HTTP ([`MnemeHandler::http`]): rmcp builds one handler
//!   per legacy session (clients that send `initialize`) and one per
//!   request for stateless 2026-07-28 clients. Legacy sessions get their
//!   own `McpSession`, built on first use, with its own scope cell and
//!   working session, as before. Stateless requests all go to a single
//!   shared `McpSession` on the process-wide working session, so a
//!   stateless client doesn't open (and checkpoint) a working session
//!   per call. `switch_scope` is refused there: with no session to hold
//!   it, the change could not outlive the call.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorCode,
    Implementation, InitializeRequestParams, InitializeResult, ListPromptsResult,
    ListResourceTemplatesResult, ListResourcesResult, ListToolsResult, PaginatedRequestParams,
    ProtocolVersion, ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult,
    ServerCapabilities, ServerConfig,
};
use rmcp::service::{NotificationContext, RequestContext};
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::jsonrpc::ErrorObject;
use super::server::McpSession;
use super::{SERVER_NAME, SERVER_VERSION};

/// How long to wait for the client's `roots/list` answer before
/// keeping the configured default scope.
const ROOTS_TIMEOUT: Duration = Duration::from_secs(5);

/// Message a stateless caller gets from `switch_scope`.
pub const STATELESS_SWITCH_SCOPE: &str = "switch_scope needs an MCP session, and this \
request was served statelessly (protocol 2026-07-28 has no sessions), so the change \
could not outlive this call. Pass `scope` on each `remember`, `pin` and filtered read \
instead, or set MNEME_SCOPE on the server for a fixed default.";

/// Builds a fresh, fully wired [`McpSession`] for each legacy HTTP
/// session.
pub type SessionFactory = Arc<dyn Fn() -> McpSession + Send + Sync>;

/// The legacy HTTP sessions that are still open, so the listener can
/// cap them, close them all on shutdown, and wait for one to finish
/// closing.
#[derive(Default)]
pub struct SessionTracker {
    live: Mutex<Vec<Weak<McpSession>>>,
    /// `Mcp-Session-Id` → session, learnt from the first request after
    /// `initialize` (rmcp assigns the id after the handshake).
    by_id: Mutex<HashMap<String, Weak<McpSession>>>,
    closing: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl SessionTracker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn track(&self, session: &Arc<McpSession>) {
        let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        live.retain(|w| w.strong_count() > 0);
        live.push(Arc::downgrade(session));
    }

    fn bind_id(&self, id: &str, session: &Arc<McpSession>) {
        let mut by_id = self.by_id.lock().unwrap_or_else(|p| p.into_inner());
        if !by_id.contains_key(id) {
            by_id.retain(|_, w| w.strong_count() > 0);
            by_id.insert(id.to_owned(), Arc::downgrade(session));
        }
    }

    /// Wait until the session named `id` has finished closing (its last
    /// reference is the close task's), or `deadline` passes. Returns at
    /// once for an id this tracker never saw.
    pub async fn wait_closed(&self, id: &str, deadline: Duration) {
        let Some(weak) = self
            .by_id
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id)
        else {
            return;
        };
        let start = Instant::now();
        while weak.strong_count() > 0 {
            if start.elapsed() >= deadline {
                tracing::warn!("transport=http: session still closing at the DELETE deadline");
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Open legacy sessions.
    pub fn live_count(&self) -> usize {
        let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        live.retain(|w| w.strong_count() > 0);
        live.len()
    }

    /// Close `session` off the caller's path (a handler's `Drop`).
    fn close_detached(&self, session: Arc<McpSession>) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let task = rt.spawn(async move { session.close().await });
        let mut closing = self.closing.lock().unwrap_or_else(|p| p.into_inner());
        closing.retain(|t| !t.is_finished());
        closing.push(task);
    }

    /// Wait for every close started so far to finish.
    pub async fn wait_for_closes(&self) {
        let tasks: Vec<_> = {
            let mut closing = self.closing.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut *closing)
        };
        for task in tasks {
            let _ = task.await;
        }
    }

    /// Close every open session and wait for the closes (listener
    /// shutdown).
    pub async fn close_all(&self) {
        let live: Vec<Arc<McpSession>> = {
            let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut *live)
                .into_iter()
                .filter_map(|w| w.upgrade())
                .collect()
        };
        for session in live {
            session.close().await;
        }
        self.wait_for_closes().await;
    }
}

enum Source {
    Fixed(Arc<McpSession>),
    Http {
        factory: SessionFactory,
        legacy: OnceLock<Arc<McpSession>>,
        stateless: Arc<McpSession>,
        tracker: Arc<SessionTracker>,
    },
}

/// The rmcp handler. Cheap to build; see the module docs for which
/// [`McpSession`] it routes to.
pub struct MnemeHandler {
    source: Source,
}

impl MnemeHandler {
    /// One session for the whole connection (stdio, Unix socket).
    pub fn fixed(session: Arc<McpSession>) -> Self {
        Self {
            source: Source::Fixed(session),
        }
    }

    /// For rmcp's Streamable HTTP service factory.
    pub fn http(
        factory: SessionFactory,
        stateless: Arc<McpSession>,
        tracker: Arc<SessionTracker>,
    ) -> Self {
        Self {
            source: Source::Http {
                factory,
                legacy: OnceLock::new(),
                stateless,
                tracker,
            },
        }
    }

    /// The session for a request negotiated at `version`, and whether
    /// it is the shared stateless one.
    fn session_for(&self, version: Option<&ProtocolVersion>) -> (Arc<McpSession>, bool) {
        match &self.source {
            Source::Fixed(s) => (Arc::clone(s), false),
            Source::Http {
                factory,
                legacy,
                stateless,
                tracker,
            } => {
                if version.is_some_and(|v| !v.has_initialize()) {
                    return (Arc::clone(stateless), true);
                }
                let s = legacy.get_or_init(|| {
                    let s = Arc::new(factory());
                    tracker.track(&s);
                    s
                });
                (Arc::clone(s), false)
            }
        }
    }

    fn session(&self, ctx: &RequestContext<RoleServer>) -> (Arc<McpSession>, bool) {
        let (session, stateless) = self.session_for(ctx.protocol_version().as_ref());
        if !stateless {
            self.note_session_id(&ctx.extensions, &session);
        }
        (session, stateless)
    }

    /// Remember which `Mcp-Session-Id` this legacy HTTP session got, so
    /// `DELETE` can wait for exactly its close.
    fn note_session_id(&self, extensions: &rmcp::model::Extensions, session: &Arc<McpSession>) {
        let Source::Http { tracker, .. } = &self.source else {
            return;
        };
        if let Some(id) = extensions
            .get::<axum::http::request::Parts>()
            .and_then(|p| p.headers.get("mcp-session-id"))
            .and_then(|v| v.to_str().ok())
        {
            tracker.bind_id(id, session);
        }
    }
}

impl Drop for MnemeHandler {
    fn drop(&mut self) {
        // A legacy HTTP session ends when rmcp drops its handler
        // (DELETE, idle expiry, listener shutdown).
        if let Source::Http {
            legacy, tracker, ..
        } = &mut self.source
            && let Some(session) = legacy.take()
        {
            tracker.close_detached(session);
        }
    }
}

fn to_mcp_error(e: ErrorObject) -> McpError {
    McpError::new(ErrorCode(e.code), e.message, e.data)
}

fn params<T: Serialize>(p: &T) -> Result<Option<Value>, McpError> {
    serde_json::to_value(p)
        .map(Some)
        .map_err(|e| McpError::internal_error(format!("encoding request params: {e}"), None))
}

fn result<T: DeserializeOwned>(v: Value) -> Result<T, McpError> {
    serde_json::from_value(v)
        .map_err(|e| McpError::internal_error(format!("decoding handler result: {e}"), None))
}

async fn call<T: DeserializeOwned>(
    session: &McpSession,
    method: &str,
    p: Option<Value>,
) -> Result<T, McpError> {
    result(session.call(method, p).await.map_err(to_mcp_error)?)
}

impl ServerHandler for MnemeHandler {
    fn get_info(&self) -> ServerConfig {
        let capabilities: ServerCapabilities = serde_json::from_value(json!({
            "tools": { "listChanged": false },
            "resources": { "listChanged": false, "subscribe": false },
            "prompts": { "listChanged": false }
        }))
        .unwrap_or_default();
        let mut info = InitializeResult::new(capabilities);
        info.protocol_version = ProtocolVersion::LATEST_WITH_INITIALIZE;
        info.server_info = Implementation::new(SERVER_NAME, SERVER_VERSION);
        info
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, McpError> {
        context.peer.set_peer_info(request.clone());
        // Build the legacy session now, so its lifetime matches rmcp's.
        let _ = self.session_for(Some(&request.protocol_version));
        self.negotiate_initialize(&request)
    }

    async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
        let (session, stateless) = self.session_for(None);
        if !stateless {
            self.note_session_id(&context.extensions, &session);
        }
        if stateless || !session.derives_scope_from_roots() {
            return;
        }
        let declares_roots = context
            .peer
            .peer_info()
            .is_some_and(|info| info.capabilities.roots.is_some());
        if !declares_roots {
            tracing::debug!("scopes.derive_from_roots is on but the client declares no roots");
            return;
        }
        // Asked off the notification path: the answer arrives through
        // the same service loop that is running this handler.
        //
        // Roots are deprecated by SEP-2577 and gone from 2026-07-28, but
        // hosts on older revisions still send them, and they are what
        // `[scopes] derive_from_roots` is built on.
        let peer = context.peer.clone();
        #[allow(deprecated)]
        tokio::spawn(async move {
            match tokio::time::timeout(ROOTS_TIMEOUT, peer.list_roots()).await {
                Ok(Ok(list)) => match serde_json::to_value(&list.roots) {
                    Ok(roots) => session.apply_roots(&roots),
                    Err(e) => tracing::warn!(error = %e, "could not encode client roots"),
                },
                Ok(Err(e)) => {
                    tracing::debug!(error = %e, "roots/list failed; keeping default scope")
                }
                Err(_) => tracing::debug!("roots/list timed out; keeping default scope"),
            }
        });
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let (session, _) = self.session(&context);
        call(&session, "tools/list", None).await
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let (session, stateless) = self.session(&context);
        if stateless && request.name == "switch_scope" {
            return Ok(
                CallToolResult::error(vec![ContentBlock::text(STATELESS_SWITCH_SCOPE)]).into(),
            );
        }
        let r: CallToolResult = call(&session, "tools/call", params(&request)?).await?;
        Ok(r.into())
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let (session, _) = self.session(&context);
        call(&session, "resources/list", None).await
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        let (session, _) = self.session(&context);
        call(&session, "resources/templates/list", None).await
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let (session, _) = self.session(&context);
        let r: ReadResourceResult = call(&session, "resources/read", params(&request)?).await?;
        Ok(r.into())
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        let (session, _) = self.session(&context);
        call(&session, "prompts/list", None).await
    }
}
