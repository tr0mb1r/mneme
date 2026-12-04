//! MCP session state and method handlers.
//!
//! [`McpSession`] holds one client's protocol-independent state (the
//! registries, its scope cell, its working session) and every method
//! handler, as JSON in and JSON out. rmcp drives it for every real
//! transport through [`MnemeHandler`](super::handler::MnemeHandler),
//! which owns framing, the `initialize` lifecycle and version
//! negotiation. [`McpSession::handle_frame`] is the in-process entry
//! point for tests and embedders that hand it raw JSON-RPC frames; it
//! keeps the old lenient lifecycle (a request before `initialize` gets
//! `-32002`).
//!
//! [`Server`] runs one session over a byte stream: stdin/stdout, or a
//! connection on the daemon's Unix socket.

use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::handler::MnemeHandler;
use super::jsonrpc::{
    ErrorObject, Id, Inbound, ParseError, Request, Response, error_codes, parse_inbound,
};
use super::resources::{
    ResourceError, ResourceRegistry, descriptor_to_json as resource_to_json,
    template_descriptor_to_json as resource_template_to_json,
};
use super::tools::{ToolRegistry, descriptor_to_json as tool_to_json};
use super::{PROTOCOL_VERSION, SERVER_NAME, SERVER_VERSION};
use crate::config::AutoLogToolCalls;
use crate::memory::checkpoint_scheduler::CheckpointScheduler;
use crate::memory::episodic::EpisodicStore;
use crate::memory::working::ActiveSession;
use crate::scope::ScopeState;
use crate::storage::Storage;

pub use super::dispatch::{
    DispatchPolicy, soft_error_message, tool_call_failed_payload, tool_call_payload,
};

// Tools consume the SemanticStore directly (Phase 3); the `Storage`
// handle on `Server` is now mostly informational, kept for future
// resources (e.g. `mneme://stats` reading the redb meta table) and
// to surface to handlers that touch storage outside the tool path.

/// MCP-specific error code. -32002 = "server not initialized" (per the
/// LSP convention MCP inherits — JSON-RPC -32000..-32099 is reserved
/// for server-defined codes).
const SERVER_NOT_INITIALIZED: i32 = -32002;

/// Cap on the `message` field included in `tool_call_failed` event
/// payloads. Bounded so a verbose error message doesn't bloat the
/// L3 hot tier; the full message is still in the JSON-RPC error
/// response the caller receives.
pub(crate) const FAILED_MESSAGE_CAP: usize = 500;

/// One MCP connection over a byte stream (stdio, a Unix socket),
/// served by rmcp through [`MnemeHandler`].
pub struct Server {
    session: McpSession,
}

/// Transport-independent MCP protocol state for one client
/// connection: the registries, the per-connection scope cell, the
/// `initialized` latch, and every method handler.
///
/// [`Server`] pairs one of these with a newline-delimited stream
/// transport (stdio / Unix socket). The Streamable HTTP transport
/// (`crate::mcp::transport::http`) holds one per `Mcp-Session-Id`
/// and feeds it one POST body at a time via [`McpSession::handle_frame`].
pub struct McpSession {
    tools: Arc<ToolRegistry>,
    resources: Arc<ResourceRegistry>,
    /// Available to handlers; Phase 2 tools don't consume it yet (per
    /// locked decision — wiring lands in Phase 3 with embeddings + HNSW).
    #[allow(dead_code)]
    storage: Arc<dyn Storage>,
    /// `Some(_)` in production (`cli::run` wires it); `None` in
    /// test fixtures that don't care about session checkpointing.
    /// Each successful `tools/call` pushes a turn here and pokes
    /// the checkpoint scheduler so the turn-count trigger sees it.
    session: Option<Arc<ActiveSession>>,
    /// Wakes after every successful `tools/call` so the scheduler
    /// can re-evaluate the turn-count threshold without waiting for
    /// the next wall-clock tick. `None` when `session` is `None`.
    checkpoint_scheduler: Option<Arc<CheckpointScheduler>>,
    /// `Some(_)` in production. Each successful `tools/call` is
    /// recorded as an `EpisodicEvent { kind: "tool_call" }` in L3
    /// hot tier. Closes the producer gap that left the L3 layer
    /// permanently empty pre-v0.2.3.
    episodic: Option<Arc<EpisodicStore>>,
    /// Tags the auto-emitted L3 event with the active default scope,
    /// matching `remember`/`pin` behaviour when the caller omits an
    /// explicit `scope` argument.
    scope_state: Option<Arc<ScopeState>>,
    /// Honour `roots` from the `initialize` params as the connection's
    /// default scope. Mirrors `[scopes] derive_from_roots`; off unless
    /// the user opted in, because it changes where writes land.
    derive_scope_from_roots: bool,
    /// What a successful `tools/call` leaves behind: the L3 mirror
    /// (`[episodic] auto_log_tool_calls`, `log_tool_call_values`) and
    /// the L1 turn (`[working] record_tool_turns`).
    policy: DispatchPolicy,
    /// `true` when `session` / `checkpoint_scheduler` were opened for
    /// this MCP session alone (daemon connection, HTTP session) and so
    /// end with it; `false` for the process-lifetime pair `mneme run`
    /// shares with its single stdio client and shuts down itself.
    owns_working_session: bool,
    initialized: AtomicBool,
}

impl McpSession {
    pub fn new(
        tools: Arc<ToolRegistry>,
        resources: Arc<ResourceRegistry>,
        storage: Arc<dyn Storage>,
    ) -> Self {
        Self {
            tools,
            resources,
            storage,
            session: None,
            checkpoint_scheduler: None,
            episodic: None,
            scope_state: None,
            derive_scope_from_roots: false,
            policy: DispatchPolicy::default(),
            owns_working_session: false,
            initialized: AtomicBool::new(false),
        }
    }

    /// Builder hook: opt this connection into deriving its default
    /// scope from the client's `initialize` roots. `cli::run` passes
    /// `[scopes] derive_from_roots`.
    pub fn with_scope_from_roots(mut self, enabled: bool) -> Self {
        self.derive_scope_from_roots = enabled;
        self
    }

    /// Builder hook: choose which tool calls are mirrored into L3 as
    /// `tool_call` events. `cli::run` passes
    /// `[episodic] auto_log_tool_calls`.
    pub fn with_auto_log_tool_calls(mut self, mode: AutoLogToolCalls) -> Self {
        self.policy.auto_log = mode;
        self
    }

    /// All three dispatch settings at once; `cli::run` builds the value
    /// from the loaded config.
    pub fn with_dispatch_policy(mut self, policy: DispatchPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Mark the working session passed to [`with_session`](Self::with_session)
    /// as belonging to this MCP session only, so [`close`](Self::close)
    /// ends it.
    pub fn with_owned_working_session(mut self, owned: bool) -> Self {
        self.owns_working_session = owned;
        self
    }

    /// End this MCP session: stop its checkpoint scheduler and, if the
    /// working session recorded any turn, write the final snapshot.
    /// A no-op unless the session owns its working session. Idempotent.
    ///
    /// The HTTP transport calls this when a session is deleted, expires
    /// or the listener stops; without it a per-session scheduler would
    /// keep ticking and the last turns before the client left would
    /// never reach disk.
    pub async fn close(&self) {
        if !self.owns_working_session {
            return;
        }
        if let Some(scheduler) = &self.checkpoint_scheduler
            && let Err(e) = scheduler.shutdown_if_used().await
        {
            tracing::warn!(error = %e, "closing working session: final checkpoint failed");
        }
    }

    /// The working session's id, when one is attached.
    pub fn working_session_id(&self) -> Option<crate::ids::SessionId> {
        self.session.as_ref().map(|s| s.id())
    }

    /// Builder hook: attach the production runtime wiring so each
    /// successful `tools/call` (1) records a turn on the active
    /// session, (2) pokes the checkpoint scheduler, and (3) appends
    /// an L3 episodic event tagged with the current scope. `cli::run`
    /// calls this in production; stateless test fixtures skip it
    /// entirely (Server has `None` for all four slots).
    pub fn with_session(
        mut self,
        session: Arc<ActiveSession>,
        scheduler: Arc<CheckpointScheduler>,
        episodic: Arc<EpisodicStore>,
        scope_state: Arc<ScopeState>,
    ) -> Self {
        self.session = Some(session);
        self.checkpoint_scheduler = Some(scheduler);
        self.episodic = Some(episodic);
        self.scope_state = Some(scope_state);
        self
    }

    /// Whether the client has sent `notifications/initialized`.
    pub fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::SeqCst)
    }

    /// Process one inbound JSON-RPC frame. Returns the response to
    /// send back, or `None` when the frame needs no reply
    /// (notifications and client-side responses).
    ///
    /// Takes `&self` so a transport may run frames from the same
    /// session concurrently; every piece of mutable state behind it
    /// is atomic or internally synchronised.
    pub async fn handle_frame(&self, frame: &[u8]) -> Option<Response> {
        match parse_inbound(frame) {
            Ok(Inbound::Request(req)) => Some(self.dispatch(req).await),
            Ok(Inbound::Notification(n)) => {
                if n.method == "notifications/initialized" {
                    self.initialized.store(true, Ordering::SeqCst);
                    tracing::info!("client signalled initialized");
                } else {
                    tracing::debug!(method = %n.method, "ignoring notification");
                }
                None
            }
            Ok(Inbound::Response(_)) => {
                tracing::debug!("ignoring unsolicited response (no client requests yet)");
                None
            }
            Err(ParseError::InvalidJson(_)) => Some(Response::error(
                Id::Null,
                error_codes::PARSE_ERROR,
                "parse error",
            )),
            Err(e) => Some(Response::error(
                Id::Null,
                error_codes::INVALID_REQUEST,
                e.to_string(),
            )),
        }
    }

    async fn dispatch(&self, req: Request) -> Response {
        let id = req.id.clone();
        match req.method.as_str() {
            "initialize" => self.handle_initialize(id, req.params).await,
            "ping" => Response::success(id, json!({})),
            "shutdown" => Response::success(id, json!({})),
            method if !self.initialized.load(Ordering::SeqCst) => Response::error(
                id,
                SERVER_NOT_INITIALIZED,
                format!("server not initialized; got {method}"),
            ),
            method => match self.call(method, req.params).await {
                Ok(result) => Response::success(id, result),
                Err(error) => Response::from_error(id, error),
            },
        }
    }

    /// Run one post-handshake MCP method and return its JSON result or
    /// JSON-RPC error. The single routing table both entry points share:
    /// [`handle_frame`](Self::handle_frame) for in-process drivers, and
    /// the rmcp handler (`crate::mcp::handler`) for every real
    /// transport, which owns the lifecycle and version negotiation.
    pub async fn call(&self, method: &str, params: Option<Value>) -> Result<Value, ErrorObject> {
        let resp = match method {
            "tools/list" => self.handle_tools_list(Id::Null),
            "tools/call" => self.handle_tools_call(Id::Null, params).await,
            "resources/list" => self.handle_resources_list(Id::Null),
            "resources/templates/list" => self.handle_resource_templates_list(Id::Null),
            "resources/read" => self.handle_resources_read(Id::Null, params).await,
            "prompts/list" => Response::success(Id::Null, json!({ "prompts": [] })),
            method => Response::error(
                Id::Null,
                error_codes::METHOD_NOT_FOUND,
                format!("method not found: {method}"),
            ),
        };
        match resp.error {
            Some(error) => Err(error),
            None => Ok(resp.result.unwrap_or_else(|| json!({}))),
        }
    }

    /// Whether `[scopes] derive_from_roots` is on for this connection.
    pub fn derives_scope_from_roots(&self) -> bool {
        self.derive_scope_from_roots
    }

    /// Set the connection's default scope from a `roots` array as the
    /// client reported it (`roots/list` result or `initialize` params).
    /// Same rules as the handshake path; a no-op when the feature is off.
    pub fn apply_roots(&self, roots: &Value) {
        self.apply_roots_scope(Some(&json!({ "roots": roots })));
    }

    async fn handle_initialize(&self, id: Id, params: Option<Value>) -> Response {
        self.apply_roots_scope(params.as_ref());

        // We accept whatever protocolVersion the client requested — but
        // we always advertise our own. Per spec the client decides
        // whether to proceed if mismatched.
        let result = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {
                "tools": { "listChanged": false },
                "resources": { "listChanged": false, "subscribe": false },
                "prompts": { "listChanged": false }
            },
            "serverInfo": {
                "name": SERVER_NAME,
                "version": SERVER_VERSION
            }
        });
        Response::success(id, result)
    }

    /// Set this connection's default scope from the client's declared
    /// workspace roots, when `[scopes] derive_from_roots` is on.
    ///
    /// Per-connection matters: in daemon mode one process serves many
    /// hosts, each with its own `Server` and its own `ScopeState`
    /// (see the SEC-001 note in `cli::run`), so a Claude Code session
    /// in repo A and a Cursor session in repo B land in different
    /// scopes off the same daemon.
    ///
    /// Silent no-op when the feature is off, the client sent no roots,
    /// or nothing survives sanitisation — the configured default stands.
    fn apply_roots_scope(&self, params: Option<&Value>) {
        if !self.derive_scope_from_roots {
            return;
        }
        let Some(state) = self.scope_state.as_ref() else {
            return;
        };
        // An explicit environment override is a deliberate choice by
        // whoever wrote the MCP config; inferred roots must not silently
        // beat it.
        if std::env::var(crate::scope::SCOPE_ENV_VAR)
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
        {
            tracing::debug!(
                "roots-derived scope skipped: {} is set explicitly",
                crate::scope::SCOPE_ENV_VAR
            );
            return;
        }

        let Some(roots) = params.and_then(|p| p.get("roots")) else {
            tracing::debug!("scopes.derive_from_roots is on but the client sent no roots");
            return;
        };
        let Some(derived) = crate::scope::scope_from_roots(roots) else {
            tracing::debug!("client roots yielded no usable scope name");
            return;
        };
        match state.set(&derived) {
            Ok(()) => tracing::info!(scope = %derived, "default scope derived from client roots"),
            Err(e) => tracing::warn!(error = e, scope = %derived, "rejected roots-derived scope"),
        }
    }

    fn handle_tools_list(&self, id: Id) -> Response {
        let tools: Vec<Value> = self.tools.list().iter().map(tool_to_json).collect();
        Response::success(id, json!({ "tools": tools }))
    }

    async fn handle_tools_call(&self, id: Id, params: Option<Value>) -> Response {
        super::dispatch::handle_tools_call(
            &self.tools,
            self.session.as_deref(),
            self.checkpoint_scheduler.as_deref(),
            self.episodic.as_deref(),
            self.scope_state.as_deref(),
            self.policy,
            id,
            params,
        )
        .await
    }

    fn handle_resources_list(&self, id: Id) -> Response {
        let resources: Vec<Value> = self.resources.list().iter().map(resource_to_json).collect();
        Response::success(id, json!({ "resources": resources }))
    }

    /// `resources/templates/list` — the parameterised routes.
    ///
    /// Separate from `resources/list` per the MCP spec: templates
    /// carry a `uriTemplate` rather than a `uri`, and a client that
    /// only reads `resources/list` has no way to discover them. Before
    /// v1.3 mneme never implemented this method, so
    /// `mneme://session/{id}` was effectively undiscoverable.
    fn handle_resource_templates_list(&self, id: Id) -> Response {
        let templates: Vec<Value> = self
            .resources
            .list_templates()
            .iter()
            .map(resource_template_to_json)
            .collect();
        Response::success(id, json!({ "resourceTemplates": templates }))
    }

    async fn handle_resources_read(&self, id: Id, params: Option<Value>) -> Response {
        let uri = match params
            .as_ref()
            .and_then(|p| p.get("uri"))
            .and_then(Value::as_str)
        {
            Some(u) => u.to_string(),
            None => {
                return Response::error(id, error_codes::INVALID_PARAMS, "missing `uri`");
            }
        };

        let resource = match self.resources.get(&uri) {
            Some(r) => r,
            None => {
                return Response::error(
                    id,
                    error_codes::METHOD_NOT_FOUND,
                    format!("unknown resource: {uri}"),
                );
            }
        };

        match resource.read(&uri).await {
            Ok(content) => Response::success(id, json!({ "contents": [content.to_json()] })),
            Err(ResourceError::NotFound(msg)) => {
                Response::error(id, error_codes::METHOD_NOT_FOUND, msg)
            }
            Err(ResourceError::Internal(msg)) => {
                Response::error(id, error_codes::INTERNAL_ERROR, msg)
            }
        }
    }
}

impl Server {
    pub fn new(
        tools: Arc<ToolRegistry>,
        resources: Arc<ResourceRegistry>,
        storage: Arc<dyn Storage>,
    ) -> Self {
        Self {
            session: McpSession::new(tools, resources, storage),
        }
    }

    /// See [`McpSession::with_scope_from_roots`].
    pub fn with_scope_from_roots(mut self, enabled: bool) -> Self {
        self.session = self.session.with_scope_from_roots(enabled);
        self
    }

    /// See [`McpSession::with_auto_log_tool_calls`].
    pub fn with_auto_log_tool_calls(mut self, mode: AutoLogToolCalls) -> Self {
        self.session = self.session.with_auto_log_tool_calls(mode);
        self
    }

    /// See [`McpSession::with_dispatch_policy`].
    pub fn with_dispatch_policy(mut self, policy: DispatchPolicy) -> Self {
        self.session = self.session.with_dispatch_policy(policy);
        self
    }

    /// See [`McpSession::with_session`].
    pub fn with_session(
        mut self,
        session: Arc<ActiveSession>,
        scheduler: Arc<CheckpointScheduler>,
        episodic: Arc<EpisodicStore>,
        scope_state: Arc<ScopeState>,
    ) -> Self {
        self.session = self
            .session
            .with_session(session, scheduler, episodic, scope_state);
        self
    }

    /// Serve newline-delimited JSON-RPC over `reader`/`writer` (stdio or
    /// a Unix-socket connection) until the peer closes its end, then
    /// [`close`](McpSession::close) the session.
    pub async fn run<R, W>(self, reader: R, writer: W) -> anyhow::Result<()>
    where
        R: tokio::io::AsyncRead + Send + Unpin + 'static,
        W: tokio::io::AsyncWrite + Send + Unpin + 'static,
    {
        let session = Arc::new(self.session);
        let result = serve_connection(Arc::clone(&session), reader, writer).await;
        session.close().await;
        result
    }
}

/// Run one MCP connection over a byte stream with rmcp, returning when
/// the peer disconnects.
pub async fn serve_connection<R, W>(
    session: Arc<McpSession>,
    reader: R,
    writer: W,
) -> anyhow::Result<()>
where
    R: tokio::io::AsyncRead + Send + Unpin + 'static,
    W: tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    use rmcp::ServiceExt as _;
    use rmcp::service::ServerInitializeError;

    match MnemeHandler::fixed(session).serve((reader, writer)).await {
        Ok(running) => {
            let reason = running.waiting().await?;
            tracing::info!(?reason, "peer closed the connection, shutting down");
            Ok(())
        }
        Err(ServerInitializeError::ConnectionClosed(_)) => {
            tracing::info!("peer closed the connection before initializing");
            Ok(())
        }
        Err(e) => Err(anyhow::anyhow!("MCP handshake failed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::jsonrpc::Id;

    /// Drive the server with a sequence of input frames and collect the
    /// frames it writes back. Returns once stdin EOF is reached. The
    /// `TempDir` returned alongside the parsed responses keeps the
    /// SemanticStore's WAL directory alive long enough for tests that
    /// want to look at the side-effects on disk.
    async fn drive(input: &[u8]) -> Vec<Value> {
        use crate::embed::Embedder;
        use crate::embed::stub::StubEmbedder;
        use crate::memory::episodic::EpisodicStore;
        use crate::memory::procedural::ProceduralStore;
        use crate::memory::semantic::SemanticStore;
        use crate::orchestrator::{Orchestrator, TokenBudget};
        use crate::storage::archive::ColdArchive;

        let tmp = tempfile::TempDir::new().unwrap();
        let storage: Arc<dyn Storage> = crate::storage::memory_impl::MemoryStorage::new();
        let embedder: Arc<dyn Embedder> = Arc::new(StubEmbedder::with_dim(4));
        let semantic =
            SemanticStore::open_disabled(tmp.path(), Arc::clone(&storage), embedder).unwrap();
        let procedural = Arc::new(ProceduralStore::open(tmp.path()).unwrap());
        let episodic = Arc::new(EpisodicStore::new(Arc::clone(&storage)));
        let orchestrator = Arc::new(Orchestrator::new(
            Arc::clone(&semantic),
            Arc::clone(&procedural),
            Arc::clone(&episodic),
        ));
        let cold = ColdArchive::new(tmp.path());

        let server = Server::new(
            Arc::new(ToolRegistry::defaults(
                Arc::clone(&semantic),
                Arc::clone(&procedural),
                Arc::clone(&episodic),
                Arc::clone(&storage),
                cold.clone(),
                1,
            )),
            Arc::new(ResourceRegistry::defaults(
                semantic,
                procedural,
                episodic,
                orchestrator,
                cold,
                1,
                TokenBudget::for_tests(2000),
            )),
            storage,
        );
        let out = run_session(server, input).await;
        // `tmp` stays alive until the session has ended.
        drop(tmp);
        out
    }

    /// Registries over throwaway stores, for tests that need to poke
    /// `Server`'s private fields (scope derivation) rather than drive it
    /// through [`drive`]. The `TempDir` must outlive the server.
    #[allow(clippy::type_complexity)]
    fn bare_registries() -> (
        Arc<ToolRegistry>,
        Arc<ResourceRegistry>,
        Arc<dyn Storage>,
        tempfile::TempDir,
    ) {
        use crate::embed::Embedder;
        use crate::embed::stub::StubEmbedder;
        use crate::memory::episodic::EpisodicStore;
        use crate::memory::procedural::ProceduralStore;
        use crate::memory::semantic::SemanticStore;
        use crate::orchestrator::{Orchestrator, TokenBudget};
        use crate::storage::archive::ColdArchive;

        let tmp = tempfile::TempDir::new().unwrap();
        let storage: Arc<dyn Storage> = crate::storage::memory_impl::MemoryStorage::new();
        let embedder: Arc<dyn Embedder> = Arc::new(StubEmbedder::with_dim(4));
        let semantic =
            SemanticStore::open_disabled(tmp.path(), Arc::clone(&storage), embedder).unwrap();
        let procedural = Arc::new(ProceduralStore::open(tmp.path()).unwrap());
        let episodic = Arc::new(EpisodicStore::new(Arc::clone(&storage)));
        let orchestrator = Arc::new(Orchestrator::new(
            Arc::clone(&semantic),
            Arc::clone(&procedural),
            Arc::clone(&episodic),
        ));
        let cold = ColdArchive::new(tmp.path());
        let tools = Arc::new(ToolRegistry::defaults(
            Arc::clone(&semantic),
            Arc::clone(&procedural),
            Arc::clone(&episodic),
            Arc::clone(&storage),
            cold.clone(),
            1,
        ));
        let resources = Arc::new(ResourceRegistry::defaults(
            semantic,
            procedural,
            episodic,
            orchestrator,
            cold,
            1,
            TokenBudget::for_tests(2000),
        ));
        (tools, resources, storage, tmp)
    }

    /// Serve `input` (newline-delimited frames) through rmcp the way a
    /// well-behaved client would: one frame at a time, waiting for the
    /// reply to each request before sending the next. Terse test
    /// handshakes get the `capabilities` and `clientInfo` rmcp requires.
    /// Returns every frame the server wrote, in order.
    async fn run_session(server: Server, input: &[u8]) -> Vec<Value> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (client, server_io) = tokio::io::duplex(1 << 20);
        let (server_read, server_write) = tokio::io::split(server_io);
        let task = tokio::spawn(server.run(server_read, server_write));
        let (client_read, mut client_write) = tokio::io::split(client);
        let mut lines = BufReader::new(client_read).lines();
        let mut out = Vec::new();
        for raw in input.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
            let Ok(mut frame) = serde_json::from_slice::<Value>(raw) else {
                // Not JSON: hand it over as is; rmcp answers nothing.
                client_write.write_all(raw).await.unwrap();
                client_write.write_all(b"\n").await.unwrap();
                continue;
            };
            if frame["method"] == "initialize" {
                let params = frame["params"].as_object_mut().expect("initialize params");
                params.entry("capabilities").or_insert_with(|| json!({}));
                params
                    .entry("clientInfo")
                    .or_insert_with(|| json!({"name": "t", "version": "0"}));
            }
            let mut line = serde_json::to_string(&frame).unwrap();
            line.push('\n');
            client_write.write_all(line.as_bytes()).await.unwrap();
            if frame.get("id").is_some() && frame.get("method").is_some() {
                let reply =
                    tokio::time::timeout(std::time::Duration::from_secs(30), lines.next_line())
                        .await
                        .expect("server did not reply in time")
                        .unwrap()
                        .expect("server closed the stream");
                out.push(serde_json::from_str(&reply).expect("server emitted invalid JSON"));
            }
        }
        client_write.shutdown().await.unwrap();
        drop(client_write);
        while let Ok(Some(line)) = lines.next_line().await {
            out.push(serde_json::from_str(&line).expect("server emitted invalid JSON"));
        }
        task.await.unwrap().unwrap();
        out
    }

    fn req(id: i64, method: &str, params: Value) -> String {
        let mut s = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .unwrap();
        s.push('\n');
        s
    }

    fn req_no_params(id: i64, method: &str) -> String {
        let mut s = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
        }))
        .unwrap();
        s.push('\n');
        s
    }

    fn notif(method: &str) -> String {
        let mut s = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "method": method,
        }))
        .unwrap();
        s.push('\n');
        s
    }

    #[tokio::test]
    async fn initialize_then_tools_list() {
        let mut input = String::new();
        input.push_str(&req(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}),
        ));
        input.push_str(&notif("notifications/initialized"));
        input.push_str(&req_no_params(2, "tools/list"));

        let out = drive(input.as_bytes()).await;
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["result"]["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(out[0]["result"]["serverInfo"]["name"], SERVER_NAME);
        let tools = out[1]["result"]["tools"].as_array().unwrap();
        // Phase 6 surface + switch_scope (v0.15) + record_event
        // (v0.2.4, ADR-0008): 13 tools across L0/L3/L4 + diagnostics
        // (export, forget, list_scopes, pin, recall, recall_recent,
        // record_event, remember, stats, summarize_session,
        // switch_scope, unpin, update).
        assert_eq!(tools.len(), 13);
    }

    #[tokio::test]
    async fn before_initialize_returns_error() {
        // Over a real transport rmcp can't tell a request sent before
        // `initialize` from a stateless 2026-07-28 request missing its
        // metadata, and refuses it as the latter.
        let input = req_no_params(1, "tools/list");
        let out = drive(input.as_bytes()).await;
        assert_eq!(out[0]["error"]["code"], error_codes::INVALID_PARAMS);

        // The in-process entry point keeps its own latch.
        let (tools, resources, storage, _tmp) = bare_registries();
        let session = McpSession::new(tools, resources, storage);
        let resp = session.handle_frame(input.as_bytes()).await.unwrap();
        assert_eq!(resp.error.unwrap().code, SERVER_NOT_INITIALIZED);
    }

    #[tokio::test]
    async fn tools_call_remember_returns_ulid() {
        let mut input = String::new();
        input.push_str(&req(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}),
        ));
        input.push_str(&notif("notifications/initialized"));
        input.push_str(&req(
            2,
            "tools/call",
            json!({"name": "remember", "arguments": {"content": "hi"}}),
        ));
        let out = drive(input.as_bytes()).await;
        assert_eq!(out.len(), 2);
        let text = out[1]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("stored memory "));
    }

    #[tokio::test]
    async fn unknown_tool_returns_method_not_found() {
        let mut input = String::new();
        input.push_str(&req(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18"}),
        ));
        input.push_str(&notif("notifications/initialized"));
        input.push_str(&req(
            2,
            "tools/call",
            json!({"name": "nope", "arguments": {}}),
        ));
        let out = drive(input.as_bytes()).await;
        assert_eq!(out[1]["error"]["code"], error_codes::METHOD_NOT_FOUND);
    }

    #[tokio::test]
    async fn resources_list_and_read() {
        let mut input = String::new();
        input.push_str(&req(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18"}),
        ));
        input.push_str(&notif("notifications/initialized"));
        input.push_str(&req_no_params(2, "resources/list"));
        input.push_str(&req(3, "resources/read", json!({"uri": "mneme://stats"})));
        let out = drive(input.as_bytes()).await;
        assert_eq!(out.len(), 3);
        let resources = out[1]["result"]["resources"].as_array().unwrap();
        // Phase 5 surface: context, procedural, recent, stats.
        assert_eq!(resources.len(), 4);
        let contents = out[2]["result"]["contents"].as_array().unwrap();
        assert_eq!(contents[0]["mimeType"], "application/json");
        let body: Value = serde_json::from_str(contents[0]["text"].as_str().unwrap()).unwrap();
        // Phase 6 stats reports real counts; just assert shape here.
        assert!(body["schema_version"].is_number());
        assert!(body["memories"]["semantic"].is_number());
    }

    #[tokio::test]
    async fn malformed_json_is_skipped_and_the_connection_continues() {
        let mut input = String::from("{ not json\n");
        input.push_str(&req(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18"}),
        ));
        let out = drive(input.as_bytes()).await;
        // rmcp skips a line that isn't JSON-RPC without answering it.
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(out[0]["result"]["protocolVersion"].is_string());

        // The in-process entry point still answers with a parse error.
        let (tools, resources, storage, _tmp) = bare_registries();
        let session = McpSession::new(tools, resources, storage);
        let resp = session.handle_frame(b"{ not json").await.unwrap();
        assert_eq!(resp.error.unwrap().code, error_codes::PARSE_ERROR);
    }

    #[tokio::test]
    async fn unknown_method_after_init() {
        let mut input = String::new();
        input.push_str(&req(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18"}),
        ));
        input.push_str(&notif("notifications/initialized"));
        input.push_str(&req_no_params(2, "no/such/method"));
        let out = drive(input.as_bytes()).await;
        assert_eq!(out[1]["error"]["code"], error_codes::METHOD_NOT_FOUND);
    }

    #[tokio::test]
    async fn ping_works_before_init() {
        let input = req_no_params(1, "ping");
        let out = drive(input.as_bytes()).await;
        assert!(out[0]["result"].is_object());
        assert!(out[0].get("error").is_none() || out[0]["error"].is_null());
    }

    #[tokio::test]
    async fn id_is_preserved_on_error() {
        let mut input = String::new();
        input.push_str(&req_no_params(42, "tools/list")); // before init
        let out = drive(input.as_bytes()).await;
        assert_eq!(out[0]["id"], 42);
    }

    #[allow(dead_code)]
    fn _ensure_id_used() {
        let _ = Id::Number(0);
    }

    /// v1.3 `resources/templates/list`. Before this the method was
    /// `method not found`, so `mneme://session/{id}` was undiscoverable
    /// to a spec-compliant client.
    #[tokio::test]
    async fn resource_templates_list_returns_the_context_template() {
        let mut input = String::new();
        input.push_str(&req(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18"}),
        ));
        input.push_str(&notif("notifications/initialized"));
        input.push_str(&req_no_params(2, "resources/templates/list"));
        let out = drive(input.as_bytes()).await;

        let templates = out[1]["result"]["resourceTemplates"]
            .as_array()
            .expect("resourceTemplates must be an array");
        let uris: Vec<&str> = templates
            .iter()
            .map(|t| t["uriTemplate"].as_str().unwrap())
            .collect();
        assert!(
            uris.contains(
                &"mneme://context{?q,scope,limit,kinds,exclude_kinds,max_tokens,max_chars}"
            ),
            "got {uris:?}"
        );
        // Templates carry `uriTemplate`, never `uri` — a client keying
        // on `uri` would try to read the literal template string.
        assert!(templates[0].get("uri").is_none());
    }

    /// Session wired for roots tests: a fresh scope cell at `global`.
    fn roots_session(derive: bool) -> (McpSession, Arc<ScopeState>, tempfile::TempDir) {
        let scope_state = crate::scope::ScopeState::new("global");
        let (tools, resources, storage, tmp) = bare_registries();
        let mut session = McpSession::new(tools, resources, storage).with_scope_from_roots(derive);
        session.scope_state = Some(Arc::clone(&scope_state));
        (session, scope_state, tmp)
    }

    fn init_frame(params: Value) -> Vec<u8> {
        req(1, "initialize", params).into_bytes()
    }

    /// Roots-derived scope, the daemon-mode path to per-project memory.
    /// Roots volunteered in the `initialize` params (in-process entry).
    #[tokio::test]
    async fn roots_derive_the_default_scope_when_enabled() {
        let (session, scope_state, _tmp) = roots_session(true);
        session
            .handle_frame(&init_frame(json!({
                "protocolVersion": "2025-06-18",
                "roots": [{ "uri": "file:///home/user/code/billing-api" }]
            })))
            .await;
        assert_eq!(scope_state.current(), "billing-api");
    }

    /// Off by default: enabling derivation changes where writes land,
    /// so a user who never opted in must see no change.
    #[tokio::test]
    async fn roots_are_ignored_when_derivation_is_disabled() {
        let (session, scope_state, _tmp) = roots_session(false);
        session
            .handle_frame(&init_frame(json!({
                "protocolVersion": "2025-06-18",
                "roots": [{ "uri": "file:///home/user/code/billing-api" }]
            })))
            .await;
        session.apply_roots(&json!([{ "uri": "file:///home/user/code/billing-api" }]));
        assert_eq!(scope_state.current(), "global");
    }

    /// Derivation enabled but the client sent no roots: the configured
    /// default must survive rather than becoming empty.
    #[tokio::test]
    async fn missing_roots_leave_the_default_scope_intact() {
        let (session, scope_state, _tmp) = roots_session(true);
        session
            .handle_frame(&init_frame(json!({"protocolVersion": "2025-06-18"})))
            .await;
        assert_eq!(scope_state.current(), "global");
    }

    /// Over a real transport: a client that declares the `roots`
    /// capability is asked `roots/list` after `initialized`, and its
    /// answer sets the connection's default scope.
    #[tokio::test]
    async fn roots_list_from_the_client_sets_the_scope() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (session, scope_state, _tmp) = roots_session(true);
        let server = Server { session };
        let (client, server_io) = tokio::io::duplex(1 << 16);
        let (server_read, server_write) = tokio::io::split(server_io);
        let task = tokio::spawn(server.run(server_read, server_write));
        let (client_read, mut client_write) = tokio::io::split(client);
        let mut lines = BufReader::new(client_read).lines();
        let mut send = async |v: Value| {
            let mut line = v.to_string();
            line.push('\n');
            client_write.write_all(line.as_bytes()).await.unwrap();
        };

        send(
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {"roots": {"listChanged": false}},
                "clientInfo": {"name": "t", "version": "0"}
            }}),
        )
        .await;
        let init: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(init["id"], 1);
        send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await;

        let ask: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(ask["method"], "roots/list", "{ask}");
        send(json!({"jsonrpc": "2.0", "id": ask["id"], "result": {
            "roots": [{"uri": "file:///home/user/code/billing-api", "name": "billing-api"}]
        }}))
        .await;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while scope_state.current() != "billing-api" {
            assert!(
                std::time::Instant::now() < deadline,
                "scope was not derived"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        drop(client_write);
        drop(lines);
        task.await.unwrap().unwrap();
    }

    /// Run a read (`recall_recent`), a write (`forget` of a real
    /// memory) and a failure (`no_such_tool`) through a production-wired
    /// server in the given auto-log mode, and return the resulting
    /// timeline as sorted `"kind:tool"` strings.
    async fn timeline_for_mode(mode: AutoLogToolCalls) -> Vec<String> {
        use crate::embed::Embedder;
        use crate::embed::stub::StubEmbedder;
        use crate::memory::checkpoint_scheduler::{CheckpointScheduler, CheckpointSchedulerConfig};
        use crate::memory::episodic::{EpisodicStore, RecentFilters};
        use crate::memory::procedural::ProceduralStore;
        use crate::memory::semantic::{MemoryKind, SemanticStore};
        use crate::memory::working::ActiveSession;
        use crate::orchestrator::{Orchestrator, TokenBudget};
        use crate::scope::ScopeState;
        use crate::storage::archive::ColdArchive;

        let tmp = tempfile::TempDir::new().unwrap();
        let storage: Arc<dyn Storage> = crate::storage::memory_impl::MemoryStorage::new();
        let embedder: Arc<dyn Embedder> = Arc::new(StubEmbedder::with_dim(4));
        let semantic =
            SemanticStore::open_disabled(tmp.path(), Arc::clone(&storage), embedder).unwrap();
        let procedural = Arc::new(ProceduralStore::open(tmp.path()).unwrap());
        let episodic = Arc::new(EpisodicStore::new(Arc::clone(&storage)));
        let orchestrator = Arc::new(Orchestrator::new(
            Arc::clone(&semantic),
            Arc::clone(&procedural),
            Arc::clone(&episodic),
        ));
        let cold = ColdArchive::new(tmp.path());
        let active_session = ActiveSession::open(tmp.path().join("sessions")).unwrap();
        let checkpoint_scheduler = CheckpointScheduler::start(
            Arc::clone(&active_session),
            CheckpointSchedulerConfig::disabled(),
        );
        let scope_state = ScopeState::new("work");

        // Seeded straight into the store so the only `tool_call`
        // events on the timeline come from the calls below.
        let id = semantic
            .remember("cleanup target", MemoryKind::Fact, vec![], "work".into())
            .await
            .unwrap();

        let mut input = String::new();
        input.push_str(&req(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18"}),
        ));
        input.push_str(&notif("notifications/initialized"));
        input.push_str(&req(
            2,
            "tools/call",
            json!({"name": "recall_recent", "arguments": {}}),
        ));
        input.push_str(&req(
            3,
            "tools/call",
            json!({"name": "forget", "arguments": {"id": id.to_string()}}),
        ));
        input.push_str(&req(
            4,
            "tools/call",
            json!({"name": "no_such_tool", "arguments": {}}),
        ));
        input.push_str(&req(
            5,
            "tools/call",
            json!({"name": "switch_scope", "arguments": {"scope": "work"}}),
        ));

        let server = Server::new(
            Arc::new(ToolRegistry::defaults(
                Arc::clone(&semantic),
                Arc::clone(&procedural),
                Arc::clone(&episodic),
                Arc::clone(&storage),
                cold.clone(),
                1,
            )),
            Arc::new(ResourceRegistry::defaults(
                semantic,
                procedural,
                Arc::clone(&episodic),
                orchestrator,
                cold,
                1,
                TokenBudget::for_tests(2000),
            )),
            storage,
        )
        .with_session(
            active_session,
            checkpoint_scheduler,
            Arc::clone(&episodic),
            scope_state,
        )
        .with_auto_log_tool_calls(mode);
        run_session(server, input.as_bytes()).await;

        let events = episodic
            .recall_recent(&RecentFilters::default(), 50)
            .await
            .unwrap();
        let mut out: Vec<String> = events
            .iter()
            .map(|e| {
                let tool = e.payload_json().unwrap()["tool"]
                    .as_str()
                    .unwrap_or("?")
                    .to_string();
                format!("{}:{tool}", e.kind)
            })
            .collect();
        out.sort();
        out
    }

    /// `writes` (the default): reads leave no event (`recall_recent`;
    /// likewise `summarize_session`, which is `readOnlyHint: true`),
    /// while `forget` and `switch_scope` stay logged, and so do failures.
    #[tokio::test]
    async fn auto_log_writes_skips_reads_but_keeps_forget_and_failures() {
        assert_eq!(
            timeline_for_mode(AutoLogToolCalls::Writes).await,
            vec![
                "tool_call:forget",
                "tool_call:switch_scope",
                "tool_call_failed:no_such_tool",
            ],
        );
    }

    /// `all` restores the pre-1.5 behaviour: reads are mirrored too.
    #[tokio::test]
    async fn auto_log_all_mirrors_reads_and_writes() {
        assert_eq!(
            timeline_for_mode(AutoLogToolCalls::All).await,
            vec![
                "tool_call:forget",
                "tool_call:recall_recent",
                "tool_call:switch_scope",
                "tool_call_failed:no_such_tool",
            ],
        );
    }

    /// `off` disables the mirror entirely, failures included.
    #[tokio::test]
    async fn auto_log_off_logs_nothing() {
        assert!(timeline_for_mode(AutoLogToolCalls::Off).await.is_empty());
    }

    /// A session built without the builder defaults to `writes`.
    #[test]
    fn session_defaults_to_writes_mode() {
        let (tools, resources, storage, _tmp) = bare_registries();
        let session = McpSession::new(tools, resources, storage);
        assert_eq!(session.policy.auto_log, AutoLogToolCalls::Writes);
    }

    /// Closes the L3 producer gap. Until v0.2.3 the episodic hot
    /// tier had no production writer — every `EpisodicStore::record*`
    /// call lived in `#[cfg(test)]`. This test pins the auto-emit
    /// contract: every successful `tools/call` MUST land one
    /// `EpisodicEvent { kind: "tool_call" }` in the hot tier, tagged
    /// with the active scope and the called tool's name.
    #[tokio::test]
    async fn successful_tools_call_emits_episodic_event() {
        use crate::embed::Embedder;
        use crate::embed::stub::StubEmbedder;
        use crate::memory::checkpoint_scheduler::{CheckpointScheduler, CheckpointSchedulerConfig};
        use crate::memory::episodic::{EpisodicStore, RecentFilters};
        use crate::memory::procedural::ProceduralStore;
        use crate::memory::semantic::SemanticStore;
        use crate::memory::working::ActiveSession;
        use crate::orchestrator::{Orchestrator, TokenBudget};
        use crate::scope::ScopeState;
        use crate::storage::archive::ColdArchive;

        let tmp = tempfile::TempDir::new().unwrap();
        let storage: Arc<dyn Storage> = crate::storage::memory_impl::MemoryStorage::new();
        let embedder: Arc<dyn Embedder> = Arc::new(StubEmbedder::with_dim(4));
        let semantic =
            SemanticStore::open_disabled(tmp.path(), Arc::clone(&storage), embedder).unwrap();
        let procedural = Arc::new(ProceduralStore::open(tmp.path()).unwrap());
        let episodic = Arc::new(EpisodicStore::new(Arc::clone(&storage)));
        let orchestrator = Arc::new(Orchestrator::new(
            Arc::clone(&semantic),
            Arc::clone(&procedural),
            Arc::clone(&episodic),
        ));
        let cold = ColdArchive::new(tmp.path());
        let active_session = ActiveSession::open(tmp.path().join("sessions")).unwrap();
        let checkpoint_scheduler = CheckpointScheduler::start(
            Arc::clone(&active_session),
            CheckpointSchedulerConfig::disabled(),
        );
        let scope_state = ScopeState::new("work");

        let mut input = String::new();
        input.push_str(&req(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18"}),
        ));
        input.push_str(&notif("notifications/initialized"));
        input.push_str(&req(
            2,
            "tools/call",
            json!({"name": "remember", "arguments": {"content": "hi"}}),
        ));

        let server = Server::new(
            Arc::new(ToolRegistry::defaults(
                Arc::clone(&semantic),
                Arc::clone(&procedural),
                Arc::clone(&episodic),
                Arc::clone(&storage),
                cold.clone(),
                1,
            )),
            Arc::new(ResourceRegistry::defaults(
                semantic,
                procedural,
                Arc::clone(&episodic),
                orchestrator,
                cold,
                1,
                TokenBudget::for_tests(2000),
            )),
            storage,
        )
        .with_session(
            active_session,
            checkpoint_scheduler,
            Arc::clone(&episodic),
            Arc::clone(&scope_state),
        );
        run_session(server, input.as_bytes()).await;

        let events = episodic
            .recall_recent(&RecentFilters::default(), 10)
            .await
            .unwrap();
        assert_eq!(events.len(), 1, "expected one tool_call event");
        let evt = &events[0];
        assert_eq!(evt.kind, "tool_call");
        assert_eq!(evt.scope, "work");
        let payload = evt.payload_json().unwrap();
        assert_eq!(payload["tool"], "remember");
    }

    /// Failed tool calls emit `kind="tool_call_failed"` (ADR-0009)
    /// but DO NOT push a turn to the active session — failures
    /// don't count as turns, same logic that protects `turns_total`.
    /// Pre-v0.2.4 this test asserted no emit at all; v0.2.4 changes
    /// the contract: emit with a different kind, still no L1 turn.
    #[tokio::test]
    async fn failed_tools_call_emits_tool_call_failed_only() {
        use crate::embed::Embedder;
        use crate::embed::stub::StubEmbedder;
        use crate::memory::checkpoint_scheduler::{CheckpointScheduler, CheckpointSchedulerConfig};
        use crate::memory::episodic::{EpisodicStore, RecentFilters};
        use crate::memory::procedural::ProceduralStore;
        use crate::memory::semantic::SemanticStore;
        use crate::memory::working::ActiveSession;
        use crate::orchestrator::{Orchestrator, TokenBudget};
        use crate::scope::ScopeState;
        use crate::storage::archive::ColdArchive;

        let tmp = tempfile::TempDir::new().unwrap();
        let storage: Arc<dyn Storage> = crate::storage::memory_impl::MemoryStorage::new();
        let embedder: Arc<dyn Embedder> = Arc::new(StubEmbedder::with_dim(4));
        let semantic =
            SemanticStore::open_disabled(tmp.path(), Arc::clone(&storage), embedder).unwrap();
        let procedural = Arc::new(ProceduralStore::open(tmp.path()).unwrap());
        let episodic = Arc::new(EpisodicStore::new(Arc::clone(&storage)));
        let orchestrator = Arc::new(Orchestrator::new(
            Arc::clone(&semantic),
            Arc::clone(&procedural),
            Arc::clone(&episodic),
        ));
        let cold = ColdArchive::new(tmp.path());
        let active_session = ActiveSession::open(tmp.path().join("sessions")).unwrap();
        let checkpoint_scheduler = CheckpointScheduler::start(
            Arc::clone(&active_session),
            CheckpointSchedulerConfig::disabled(),
        );
        let scope_state = ScopeState::new("personal");

        let mut input = String::new();
        input.push_str(&req(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18"}),
        ));
        input.push_str(&notif("notifications/initialized"));
        input.push_str(&req(
            2,
            "tools/call",
            json!({"name": "no_such_tool", "arguments": {}}),
        ));

        let server = Server::new(
            Arc::new(ToolRegistry::defaults(
                Arc::clone(&semantic),
                Arc::clone(&procedural),
                Arc::clone(&episodic),
                Arc::clone(&storage),
                cold.clone(),
                1,
            )),
            Arc::new(ResourceRegistry::defaults(
                semantic,
                procedural,
                Arc::clone(&episodic),
                orchestrator,
                cold,
                1,
                TokenBudget::for_tests(2000),
            )),
            storage,
        )
        .with_session(
            active_session,
            checkpoint_scheduler,
            Arc::clone(&episodic),
            scope_state,
        );
        run_session(server, input.as_bytes()).await;

        let events = episodic
            .recall_recent(&RecentFilters::default(), 10)
            .await
            .unwrap();
        // v0.2.4: ADR-0009 turns this into a `tool_call_failed` emit
        // (was: no emit at all pre-v0.2.4). Should be exactly one
        // event, with the failed kind, payload carrying the error
        // class and the (truncated) message.
        assert_eq!(events.len(), 1, "expected one tool_call_failed event");
        let evt = &events[0];
        assert_eq!(evt.kind, "tool_call_failed");
        let payload = evt.payload_json().unwrap();
        assert_eq!(payload["tool"], "no_such_tool");
        assert_eq!(payload["error_kind"], "MethodNotFound");
        assert!(
            payload["message"]
                .as_str()
                .unwrap()
                .contains("no_such_tool")
        );
    }

    /// Soft-error tool calls — `Ok(ToolResult::with_error())` from
    /// e.g. `remember`'s size-tier rejection — emit
    /// `kind="tool_call_failed"` with `error_kind="Rejected"`, NOT
    /// `tool_call`. The L3 mirror skips the args object so rejected
    /// oversized content never lands in the cold archive (privacy +
    /// noise). Also verifies the rejection-reason code surfaces in
    /// the message field for downstream filtering.
    #[tokio::test]
    async fn soft_error_tools_call_emits_tool_call_failed_with_rejected_kind() {
        use crate::embed::Embedder;
        use crate::embed::stub::StubEmbedder;
        use crate::memory::checkpoint_scheduler::{CheckpointScheduler, CheckpointSchedulerConfig};
        use crate::memory::episodic::{EpisodicStore, RecentFilters};
        use crate::memory::procedural::ProceduralStore;
        use crate::memory::semantic::SemanticStore;
        use crate::memory::working::ActiveSession;
        use crate::orchestrator::{Orchestrator, TokenBudget};
        use crate::scope::ScopeState;
        use crate::storage::archive::ColdArchive;

        let tmp = tempfile::TempDir::new().unwrap();
        let storage: Arc<dyn Storage> = crate::storage::memory_impl::MemoryStorage::new();
        let embedder: Arc<dyn Embedder> = Arc::new(StubEmbedder::with_dim(4));
        let semantic =
            SemanticStore::open_disabled(tmp.path(), Arc::clone(&storage), embedder).unwrap();
        let procedural = Arc::new(ProceduralStore::open(tmp.path()).unwrap());
        let episodic = Arc::new(EpisodicStore::new(Arc::clone(&storage)));
        let orchestrator = Arc::new(Orchestrator::new(
            Arc::clone(&semantic),
            Arc::clone(&procedural),
            Arc::clone(&episodic),
        ));
        let cold = ColdArchive::new(tmp.path());
        let active_session = ActiveSession::open(tmp.path().join("sessions")).unwrap();
        let checkpoint_scheduler = CheckpointScheduler::start(
            Arc::clone(&active_session),
            CheckpointSchedulerConfig::disabled(),
        );
        let scope_state = ScopeState::new("work");

        // 15k chars is over the default 10k ceiling — triggers the
        // size-tier rejection path that returns
        // `Ok(ToolResult::with_error())`.
        let oversized = "z".repeat(15_000);

        let mut input = String::new();
        input.push_str(&req(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18"}),
        ));
        input.push_str(&notif("notifications/initialized"));
        input.push_str(&req(
            2,
            "tools/call",
            json!({"name": "remember", "arguments": { "content": oversized }}),
        ));

        let server = Server::new(
            Arc::new(ToolRegistry::defaults(
                Arc::clone(&semantic),
                Arc::clone(&procedural),
                Arc::clone(&episodic),
                Arc::clone(&storage),
                cold.clone(),
                10_000,
            )),
            Arc::new(ResourceRegistry::defaults(
                semantic,
                procedural,
                Arc::clone(&episodic),
                orchestrator,
                cold,
                1,
                TokenBudget::for_tests(2000),
            )),
            storage,
        )
        .with_session(
            active_session,
            checkpoint_scheduler,
            Arc::clone(&episodic),
            scope_state,
        );
        run_session(server, input.as_bytes()).await;

        let events = episodic
            .recall_recent(&RecentFilters::default(), 10)
            .await
            .unwrap();
        assert_eq!(
            events.len(),
            1,
            "soft-error rejection must produce exactly one L3 event"
        );
        let evt = &events[0];
        assert_eq!(
            evt.kind, "tool_call_failed",
            "soft-error rejection must emit tool_call_failed, not tool_call"
        );
        let payload = evt.payload_json().unwrap();
        assert_eq!(payload["tool"], "remember");
        assert_eq!(payload["error_kind"], "Rejected");
        let msg = payload["message"].as_str().unwrap();
        assert_eq!(
            msg, "memory_too_large",
            "message should carry the structured error code (size_tier::rejection sets `_meta.error.code = memory_too_large`)"
        );

        // Privacy invariant: the rejected 15k-char content must NOT
        // be mirrored into the L3 payload anywhere. tool_call_failed_payload
        // explicitly omits args; this test pins that contract for soft
        // errors.
        let serialized = serde_json::to_string(&payload).unwrap();
        assert!(
            !serialized.contains("zzzz"),
            "rejected content must not leak into the L3 mirror; got payload {serialized}"
        );
        assert!(
            serialized.len() < 200,
            "tool_call_failed payload should be compact; got {} chars",
            serialized.len()
        );
    }

    /// `tool_call` payload is enriched per-tool (ADR-0009): the
    /// value-bearing arg lands in the L3 event so `recall_recent`
    /// reconstructs intent ("we remembered <content>", "we recalled
    /// <query>"). Full args MUST NOT be mirrored — privacy.
    #[tokio::test]
    async fn successful_tools_call_payload_is_enriched_per_tool() {
        use crate::embed::Embedder;
        use crate::embed::stub::StubEmbedder;
        use crate::memory::checkpoint_scheduler::{CheckpointScheduler, CheckpointSchedulerConfig};
        use crate::memory::episodic::{EpisodicStore, RecentFilters};
        use crate::memory::procedural::ProceduralStore;
        use crate::memory::semantic::SemanticStore;
        use crate::memory::working::ActiveSession;
        use crate::orchestrator::{Orchestrator, TokenBudget};
        use crate::scope::ScopeState;
        use crate::storage::archive::ColdArchive;

        let tmp = tempfile::TempDir::new().unwrap();
        let storage: Arc<dyn Storage> = crate::storage::memory_impl::MemoryStorage::new();
        let embedder: Arc<dyn Embedder> = Arc::new(StubEmbedder::with_dim(4));
        let semantic =
            SemanticStore::open_disabled(tmp.path(), Arc::clone(&storage), embedder).unwrap();
        let procedural = Arc::new(ProceduralStore::open(tmp.path()).unwrap());
        let episodic = Arc::new(EpisodicStore::new(Arc::clone(&storage)));
        let orchestrator = Arc::new(Orchestrator::new(
            Arc::clone(&semantic),
            Arc::clone(&procedural),
            Arc::clone(&episodic),
        ));
        let cold = ColdArchive::new(tmp.path());
        let active_session = ActiveSession::open(tmp.path().join("sessions")).unwrap();
        let checkpoint_scheduler = CheckpointScheduler::start(
            Arc::clone(&active_session),
            CheckpointSchedulerConfig::disabled(),
        );
        let scope_state = ScopeState::new("work");

        let mut input = String::new();
        input.push_str(&req(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18"}),
        ));
        input.push_str(&notif("notifications/initialized"));
        input.push_str(&req(
            2,
            "tools/call",
            json!({"name": "remember", "arguments": {
                "content": "we use redb",
                "scope": "work",
                "tags": ["storage"],
            }}),
        ));

        let server = Server::new(
            Arc::new(ToolRegistry::defaults(
                Arc::clone(&semantic),
                Arc::clone(&procedural),
                Arc::clone(&episodic),
                Arc::clone(&storage),
                cold.clone(),
                1,
            )),
            Arc::new(ResourceRegistry::defaults(
                semantic,
                procedural,
                Arc::clone(&episodic),
                orchestrator,
                cold,
                1,
                TokenBudget::for_tests(2000),
            )),
            storage,
        )
        .with_session(
            active_session,
            checkpoint_scheduler,
            Arc::clone(&episodic),
            Arc::clone(&scope_state),
        )
        // The payload assertions below cover `full` mode; `ids` is the
        // default since 1.7.
        .with_dispatch_policy(DispatchPolicy {
            log_values: crate::config::LogToolCallValues::Full,
            ..DispatchPolicy::default()
        });
        run_session(server, input.as_bytes()).await;

        let events = episodic
            .recall_recent(&RecentFilters::default(), 10)
            .await
            .unwrap();
        assert_eq!(events.len(), 1);
        let evt = &events[0];
        assert_eq!(evt.kind, "tool_call");
        let payload = evt.payload_json().unwrap();
        assert_eq!(payload["tool"], "remember");
        assert_eq!(payload["content"], "we use redb");
        assert_eq!(payload["scope"], "work");
        // `tags` was passed but is NOT in the per-tool extraction
        // table (ADR-0009 keeps the payload narrow); confirm it
        // didn't leak through.
        assert!(
            payload.get("tags").is_none(),
            "tags should NOT be in payload"
        );
    }

    #[test]
    fn tool_call_payload_per_tool_extraction() {
        // White-box test of the extraction table. Catches drift if
        // someone adds a tool and forgets to add an entry to the
        // match in `tool_call_payload`.

        // remember: content + kind + scope (tags excluded). The `type`
        // alias is recorded as `kind` too.
        let p = tool_call_payload(
            "remember",
            &json!({"content": "x", "type": "fact", "scope": "work", "tags": ["a"]}),
        );
        assert_eq!(p["tool"], "remember");
        assert_eq!(p["content"], "x");
        assert_eq!(p["kind"], "fact");
        assert!(p.get("type").is_none());
        assert_eq!(p["scope"], "work");
        let p = tool_call_payload("update", &json!({"id": "x", "kind": "decision"}));
        assert_eq!(p["kind"], "decision");
        assert!(p.get("tags").is_none());

        // recall: query + limit (`k` is not a recall argument)
        let p = tool_call_payload(
            "recall",
            &json!({"query": "redb", "limit": 5, "k": 9, "scope": "x"}),
        );
        assert_eq!(p["query"], "redb");
        assert_eq!(p["limit"], 5);
        assert!(p.get("k").is_none());
        assert!(
            p.get("scope").is_none(),
            "recall has no scope arg in extraction"
        );

        // forget: id only
        let p = tool_call_payload("forget", &json!({"id": "01ABC"}));
        assert_eq!(p["id"], "01ABC");

        // switch_scope: arg `scope` exposed as `new_scope`
        let p = tool_call_payload("switch_scope", &json!({"scope": "work"}));
        assert_eq!(p["new_scope"], "work");
        assert!(p.get("scope").is_none());

        // record_event: kind only (NOT payload — would double-record)
        let p = tool_call_payload(
            "record_event",
            &json!({"kind": "decision", "payload": {"content": "secret"}}),
        );
        assert_eq!(p["kind"], "decision");
        assert!(
            p.get("payload").is_none(),
            "record_event payload must not double-record"
        );

        // Diagnostic tools: just {tool}
        for diag in ["stats", "list_scopes", "export"] {
            let p = tool_call_payload(diag, &json!({"limit": 100}));
            assert_eq!(p["tool"], diag);
            assert!(p.get("limit").is_none(), "{diag} must not leak args");
        }

        // Unknown tool: bare default, no args leak
        let p = tool_call_payload("brand_new_tool", &json!({"secret": "xyz"}));
        assert_eq!(p["tool"], "brand_new_tool");
        assert!(
            p.get("secret").is_none(),
            "unknown tools must not leak args"
        );
    }

    #[test]
    fn tool_call_failed_payload_truncates_long_messages() {
        let long = "x".repeat(800);
        let p = tool_call_failed_payload("remember", "Internal", &long);
        assert_eq!(p["tool"], "remember");
        assert_eq!(p["error_kind"], "Internal");
        let msg = p["message"].as_str().unwrap();
        assert!(msg.len() <= FAILED_MESSAGE_CAP + 4); // +4 for the `…` UTF-8 bytes
        assert!(msg.ends_with('…'));
    }

    #[test]
    fn tool_call_failed_payload_short_message_is_verbatim() {
        let p = tool_call_failed_payload("forget", "NotFound", "no such id");
        assert_eq!(p["message"], "no such id");
    }
}
