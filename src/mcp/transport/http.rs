//! MCP Streamable HTTP transport, served by rmcp.
//!
//! Lets an agent that can't spawn a local subprocess — typically one
//! running in another container on the same Docker / Compose network —
//! talk to mneme over TCP. `mneme serve` runs this as its only
//! transport; `mneme daemon` runs it next to the Unix socket when
//! `[http] enabled = true`.
//!
//! rmcp's `StreamableHttpService` speaks the protocol: legacy sessions
//! (`initialize` mints an `Mcp-Session-Id`) for clients on 2025-11-25
//! and older, and the stateless per-request mode of 2026-07-28, picked
//! per request. mneme wraps it in a guard layer that keeps the
//! behaviour clients of earlier mneme releases rely on.
//!
//! Endpoints:
//!
//! - `POST /mcp` — one JSON-RPC message per request body. Requests get
//!   `200 application/json` carrying the response; notifications and
//!   client responses get `202 Accepted` with no body. rmcp answers
//!   legacy-session requests as a one-message SSE stream; mneme has
//!   nothing to stream mid-call, so the guard returns that message as
//!   plain JSON, which every client handles (and the Hermes hook that
//!   ships in `templates/hermes` requires).
//! - `GET /mcp` — `405`. The spec lets a server decline the standalone
//!   SSE stream, and mneme has nothing to push.
//! - `DELETE /mcp` — ends the session named by `Mcp-Session-Id`.
//! - `GET /healthz` (alias `GET /health`) — unauthenticated liveness
//!   probe for container health checks. Reveals nothing beyond "the
//!   process is up".
//! - `GET /version` — `{"version": "<crate version>"}`. Requires the
//!   bearer token: version disclosure stays behind auth, unlike the
//!   health probes.
//!
//! Sessions: each legacy session gets its own [`McpSession`] (its own
//! scope cell, same SEC-001 isolation as the daemon's per-connection
//! registries, and its own working session). A non-`initialize`
//! request without `Mcp-Session-Id` or 2026-07-28 request metadata gets
//! `400`; an unknown or expired id gets `404`, which tells a
//! spec-compliant client to re-initialize. Sessions idle for longer
//! than the TTL are closed, and the table is capped so a misbehaving
//! client can't grow it unbounded. Stateless requests share one
//! `McpSession` on the process-wide working session (see
//! [`crate::mcp::handler`]).
//!
//! Security:
//!
//! - Every `/mcp` request must carry `Authorization: Bearer <token>`.
//!   The token comes from `$MNEME_HTTP_TOKEN`, a file named by
//!   `$MNEME_HTTP_TOKEN_FILE` / `[http] token_file` (Docker secrets),
//!   or the daemon's own `<root>/run/auth.token`. File-backed tokens
//!   are re-read per request so `mneme auth rotate` applies without a
//!   restart. Comparison is constant-time.
//! - Requests carrying an `Origin` header are rejected unless the
//!   origin is allow-listed (DNS-rebinding defence the spec requires).
//!   Non-browser MCP clients don't send `Origin`, so the default empty
//!   list blocks browsers without affecting agents. rmcp's own
//!   loopback-only `Host` check is off: mneme is reached by container
//!   and host names, and the bearer token is the gate.
//! - Bodies are capped at 16 MiB.

use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response as HttpResponse};
use axum::routing::{get, post_service};
use http_body_util::BodyExt as _;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::mcp::handler::{MnemeHandler, SessionTracker};
use crate::mcp::jsonrpc::{Id, Response, error_codes};
use crate::mcp::server::McpSession;

pub use crate::mcp::handler::SessionFactory;

/// Path of the MCP endpoint.
pub const MCP_PATH: &str = "/mcp";
/// Path of the unauthenticated liveness probe.
pub const HEALTH_PATH: &str = "/healthz";
/// Alias of [`HEALTH_PATH`]; agents and orchestrators guess this
/// spelling at least as often as the Kubernetes-style one.
pub const HEALTH_ALIAS_PATH: &str = "/health";
/// Path of the authenticated version probe.
pub const VERSION_PATH: &str = "/version";
/// Session header name. HTTP header names are case-insensitive; the
/// spec spells it `Mcp-Session-Id`.
pub const SESSION_HEADER: &str = "mcp-session-id";

/// Largest request body accepted, the same 16 MiB a stdio frame was
/// allowed before rmcp took over framing.
pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
/// Default cap on concurrent sessions.
pub const DEFAULT_MAX_SESSIONS: usize = 256;
/// Default idle lifetime of a session. Long, because agents such as
/// Hermes keep one MCP connection open for the life of a gateway
/// process; a swept session costs the client a re-initialize.
pub const DEFAULT_SESSION_IDLE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// How long `DELETE /mcp` waits for the session's final checkpoint
/// before replying anyway.
const DELETE_FLUSH_DEADLINE: Duration = Duration::from_secs(10);

/// Request `_meta` key a 2026-07-28 client puts on every request.
const META_PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";

/// Where the bearer token comes from.
#[derive(Debug, Clone)]
pub enum TokenSource {
    /// A fixed value, e.g. from `$MNEME_HTTP_TOKEN`.
    Static(String),
    /// A file re-read on every request, so rotating it takes effect
    /// without restarting mneme.
    File(PathBuf),
}

impl TokenSource {
    /// Current token, surrounding whitespace trimmed (Docker secrets
    /// and `echo > file` both leave a trailing newline).
    fn load(&self) -> std::io::Result<String> {
        match self {
            Self::Static(s) => Ok(s.trim().to_owned()),
            Self::File(p) => Ok(std::fs::read_to_string(p)?.trim().to_owned()),
        }
    }

    /// Human-readable origin for boot logs. Never includes the value.
    pub fn describe(&self) -> String {
        match self {
            Self::Static(_) => "$MNEME_HTTP_TOKEN".to_owned(),
            Self::File(p) => p.display().to_string(),
        }
    }
}

/// Everything the HTTP listener needs besides the sessions.
#[derive(Debug, Clone)]
pub struct HttpOptions {
    pub bind: SocketAddr,
    pub token: TokenSource,
    /// Exact `Origin` values to accept; `"*"` accepts any.
    pub allowed_origins: Vec<String>,
    pub max_sessions: usize,
    pub session_idle_ttl: Duration,
}

/// Where the listener gets its [`McpSession`]s: a fresh one per legacy
/// session, and the one every stateless request shares.
#[derive(Clone)]
pub struct Sessions {
    pub per_session: SessionFactory,
    pub stateless: Arc<McpSession>,
}

/// State the guard layer and the probes share.
struct Guard {
    token: TokenSource,
    allowed_origins: Vec<String>,
    max_sessions: usize,
    rmcp_sessions: Arc<LocalSessionManager>,
    tracker: Arc<SessionTracker>,
}

/// Bind `opts.bind` and serve until `shutdown` resolves.
pub async fn serve<F>(opts: HttpOptions, sessions: Sessions, shutdown: F) -> std::io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let listener = bind(&opts).await?;
    serve_on(listener, opts, sessions, shutdown).await
}

/// Bind the listening socket without serving yet, so a caller that runs
/// HTTP next to another transport can fail fast on a taken port.
pub async fn bind(opts: &HttpOptions) -> std::io::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind(opts.bind).await.map_err(|e| {
        std::io::Error::new(
            e.kind(),
            format!("could not bind HTTP listener on {}: {e}", opts.bind),
        )
    })
}

/// Serve on an already-bound listener until `shutdown` resolves.
pub async fn serve_on<F>(
    listener: tokio::net::TcpListener,
    opts: HttpOptions,
    sessions: Sessions,
    shutdown: F,
) -> std::io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let local = listener.local_addr()?;
    let ct = CancellationToken::new();
    let (router, tracker) = build(&opts, sessions, ct.clone());
    tracing::info!(
        bind = %local,
        token_source = %opts.token.describe(),
        "transport=http: listening on http://{local}{MCP_PATH}"
    );
    let result = axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            shutdown.await;
            ct.cancel();
        })
        .await;
    // Sessions still open when the listener stops are closed here, so
    // their working turns are flushed before the process exits.
    let open = tracker.live_count();
    tracker.close_all().await;
    if open > 0 {
        tracing::info!(closed = open, "transport=http: closed open sessions");
    }
    tracing::info!("transport=http: listener stopped");
    result
}

/// The router on its own, for in-process tests, plus the tracker that
/// can close its sessions.
pub fn router(opts: &HttpOptions, sessions: Sessions) -> (Router, Arc<SessionTracker>) {
    build(opts, sessions, CancellationToken::new())
}

fn build(
    opts: &HttpOptions,
    sessions: Sessions,
    ct: CancellationToken,
) -> (Router, Arc<SessionTracker>) {
    let tracker = SessionTracker::new();
    let mut manager = LocalSessionManager::default();
    manager.session_config.keep_alive = Some(opts.session_idle_ttl);
    let manager = Arc::new(manager);

    let config = StreamableHttpServerConfig::default()
        .disable_allowed_hosts()
        .with_sse_keep_alive(None)
        .with_cancellation_token(ct)
        .with_max_request_body_bytes(MAX_BODY_BYTES);
    let service = {
        let tracker = Arc::clone(&tracker);
        StreamableHttpService::new(
            move || {
                Ok(MnemeHandler::http(
                    Arc::clone(&sessions.per_session),
                    Arc::clone(&sessions.stateless),
                    Arc::clone(&tracker),
                ))
            },
            Arc::clone(&manager),
            config,
        )
    };

    let guard = Arc::new(Guard {
        token: opts.token.clone(),
        allowed_origins: opts.allowed_origins.clone(),
        max_sessions: opts.max_sessions.max(1),
        rmcp_sessions: manager,
        tracker: Arc::clone(&tracker),
    });
    let mcp = post_service(service.clone())
        .delete_service(service)
        .get(get_mcp)
        .layer(middleware::from_fn_with_state(
            Arc::clone(&guard),
            guard_mcp,
        ));
    let router = Router::new()
        .route(MCP_PATH, mcp)
        .route(HEALTH_PATH, get(health))
        .route(HEALTH_ALIAS_PATH, get(health))
        .route(VERSION_PATH, get(version))
        .with_state(guard);
    (router, tracker)
}

impl Guard {
    fn check_origin(&self, headers: &HeaderMap) -> Result<(), Reject> {
        let Some(origin) = headers.get(header::ORIGIN) else {
            return Ok(());
        };
        let origin = origin.to_str().unwrap_or("");
        if self.allowed_origins.iter().any(|o| o == "*" || o == origin) {
            return Ok(());
        }
        tracing::warn!(
            origin,
            "transport=http: rejected request from disallowed Origin"
        );
        Err(Reject(StatusCode::FORBIDDEN, "origin not allowed"))
    }

    fn check_auth(&self, headers: &HeaderMap) -> Result<(), Reject> {
        let expected = match self.token.load() {
            Ok(t) if !t.is_empty() => t,
            Ok(_) => {
                tracing::error!(
                    source = %self.token.describe(),
                    "transport=http: auth token is empty; refusing every request"
                );
                return Err(Reject(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "server auth token is not configured",
                ));
            }
            Err(e) => {
                tracing::error!(
                    error = %e,
                    source = %self.token.describe(),
                    "transport=http: failed to read auth token"
                );
                return Err(Reject(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "server auth token is unreadable",
                ));
            }
        };
        let presented = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| {
                let (scheme, rest) = v.split_once(' ')?;
                scheme.eq_ignore_ascii_case("bearer").then(|| rest.trim())
            });
        match presented {
            Some(p) if crate::daemon::auth::tokens_match(p.as_bytes(), expected.as_bytes()) => {
                Ok(())
            }
            _ => {
                tracing::warn!(
                    "transport=http: rejected request with missing or wrong bearer token"
                );
                Err(Reject(
                    StatusCode::UNAUTHORIZED,
                    "missing or invalid bearer token",
                ))
            }
        }
    }

    fn check(&self, headers: &HeaderMap) -> Result<(), Reject> {
        self.check_origin(headers)?;
        self.check_auth(headers)
    }
}

/// Everything mneme adds in front of rmcp on `/mcp`.
async fn guard_mcp(State(guard): State<Arc<Guard>>, mut req: Request, next: Next) -> HttpResponse {
    if let Err(r) = guard.check(req.headers()) {
        return r.into_response();
    }
    // rmcp refuses a request without `Host` even with its host check
    // off. HTTP/1.0 clients may omit it, and mneme never needed it.
    if !req.headers().contains_key(header::HOST) {
        req.headers_mut()
            .insert(header::HOST, HeaderValue::from_static("localhost"));
    }
    match *req.method() {
        Method::POST => post_mcp(&guard, req, next).await,
        Method::DELETE => {
            let id = req
                .headers()
                .get(SESSION_HEADER)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            if let Some(id) = &id
                && !guard
                    .rmcp_sessions
                    .sessions
                    .read()
                    .await
                    .contains_key(id.as_str())
            {
                return plain(StatusCode::NOT_FOUND, "unknown session");
            }
            let mut resp = next.run(req).await;
            if resp.status().is_success() {
                // rmcp says 202; mneme has always said 204, and there is
                // nothing still pending to accept.
                *resp.status_mut() = StatusCode::NO_CONTENT;
                // rmcp replies before its session worker drops the
                // handler, whose drop starts the close. Wait for that
                // close so the client's turns are on disk once it sees
                // the reply.
                if let Some(id) = id {
                    guard.tracker.wait_closed(&id, DELETE_FLUSH_DEADLINE).await;
                }
                tracing::info!(
                    active = guard.tracker.live_count(),
                    "transport=http: session closed by client"
                );
            }
            resp
        }
        _ => next.run(req).await,
    }
}

async fn post_mcp(guard: &Guard, req: Request, next: Next) -> HttpResponse {
    let (mut parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => return plain(StatusCode::PAYLOAD_TOO_LARGE, "request body too large"),
    };
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => {
            return rpc(
                StatusCode::BAD_REQUEST,
                &Response::error(Id::Null, error_codes::PARSE_ERROR, "parse error"),
            );
        }
    };
    if value.is_array() {
        // MCP 2025-06-18 removed JSON-RPC batching.
        return rpc(
            StatusCode::BAD_REQUEST,
            &Response::error(
                Id::Null,
                error_codes::INVALID_REQUEST,
                "JSON-RPC batches are not supported; send one message per request",
            ),
        );
    }

    let has_session = parts
        .headers
        .get(SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| !s.is_empty());
    let is_initialize = value.get("method").and_then(Value::as_str) == Some("initialize")
        && value.get("id").is_some();
    let is_stateless = value
        .pointer("/params/_meta")
        .and_then(Value::as_object)
        .is_some_and(|m| m.contains_key(META_PROTOCOL_VERSION));
    if is_initialize && !has_session {
        let params = value.get("params");
        let missing: Vec<&str> = ["protocolVersion", "capabilities", "clientInfo"]
            .into_iter()
            .filter(|k| params.and_then(|p| p.get(k)).is_none())
            .collect();
        if !missing.is_empty() {
            // rmcp would read a malformed handshake as a stateless
            // request and complain about `_meta`; say what is wrong.
            let id = value
                .get("id")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or(Id::Null);
            return rpc(
                StatusCode::OK,
                &Response::error(
                    id,
                    error_codes::INVALID_PARAMS,
                    format!("initialize params are missing: {}", missing.join(", ")),
                ),
            );
        }
        let open = guard.rmcp_sessions.sessions.read().await.len();
        if open >= guard.max_sessions {
            tracing::warn!(
                max = guard.max_sessions,
                "transport=http: session table full; rejecting initialize"
            );
            return plain(
                StatusCode::SERVICE_UNAVAILABLE,
                "too many open MCP sessions; close one with DELETE /mcp",
            );
        }
    } else if !has_session && !is_stateless {
        return plain(
            StatusCode::BAD_REQUEST,
            "missing Mcp-Session-Id header; send initialize first",
        );
    }

    // rmcp insists on both media types; earlier mneme releases served
    // clients that list only JSON, and still do.
    parts.headers.insert(
        header::ACCEPT,
        HeaderValue::from_static("application/json, text/event-stream"),
    );
    let resp = next
        .run(Request::from_parts(parts, Body::from(bytes)))
        .await;
    if resp.status() == StatusCode::OK
        && resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.starts_with("text/event-stream"))
    {
        return sse_to_json(resp).await;
    }
    if is_initialize && resp.status().is_success() {
        let active = guard.rmcp_sessions.sessions.read().await.len();
        tracing::info!(active, "transport=http: session opened");
    }
    resp
}

/// Turn rmcp's one-message SSE reply into `application/json`, keeping
/// the status and headers (`Mcp-Session-Id` above all). Reads only as
/// far as the first JSON-RPC response, so an SSE stream rmcp keeps open
/// doesn't hold the client.
async fn sse_to_json(resp: HttpResponse) -> HttpResponse {
    let (mut parts, mut body) = resp.into_parts();
    let mut buf = String::new();
    let mut data = String::new();
    let mut message: Option<String> = None;
    'read: while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else { break };
        let Ok(chunk) = frame.into_data() else {
            continue;
        };
        buf.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(pos) = buf.find('\n') {
            let line: String = buf.drain(..=pos).collect();
            let line = line.trim_end_matches(['\n', '\r']);
            if line.is_empty() {
                if is_rpc_response(&data) {
                    message = Some(std::mem::take(&mut data));
                    break 'read;
                }
                data.clear();
            } else if let Some(rest) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
            }
        }
    }
    if message.is_none() && is_rpc_response(&data) {
        message = Some(data);
    }
    let Some(message) = message else {
        tracing::warn!("transport=http: rmcp's SSE reply carried no JSON-RPC response");
        return plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "no response from the MCP handler",
        );
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.remove(header::CACHE_CONTROL);
    parts.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    HttpResponse::from_parts(parts, Body::from(message))
}

fn is_rpc_response(data: &str) -> bool {
    serde_json::from_str::<Value>(data)
        .ok()
        .is_some_and(|v| v.get("result").is_some() || v.get("error").is_some())
}

async fn get_mcp() -> HttpResponse {
    let mut resp = plain(
        StatusCode::METHOD_NOT_ALLOWED,
        "mneme does not offer a server-to-client SSE stream",
    );
    resp.headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static("POST, DELETE"));
    resp
}

async fn health() -> &'static str {
    "ok"
}

/// `GET /version`. Behind the same origin and bearer checks as `/mcp`,
/// so an unauthenticated scanner cannot fingerprint the build.
async fn version(State(guard): State<Arc<Guard>>, headers: HeaderMap) -> HttpResponse {
    if let Err(r) = guard.check(&headers) {
        return r.into_response();
    }
    // `axum::Json` needs the `json` feature, which this build leaves
    // off; the body is a fixed shape, so build it by hand.
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        format!("{{\"version\":\"{}\"}}", env!("CARGO_PKG_VERSION")),
    )
        .into_response()
}

fn rpc(status: StatusCode, resp: &Response) -> HttpResponse {
    match serde_json::to_vec(resp) {
        Ok(body) => (
            status,
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            )],
            Bytes::from(body),
        )
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn plain(status: StatusCode, msg: &'static str) -> HttpResponse {
    (status, msg).into_response()
}

/// Early exit from a request check: a status plus a fixed message.
/// Kept as a small value rather than a built `Response` so `Result<_,
/// Reject>` stays cheap to return (clippy::result_large_err).
struct Reject(StatusCode, &'static str);

impl IntoResponse for Reject {
    fn into_response(self) -> HttpResponse {
        let mut resp = plain(self.0, self.1);
        if self.0 == StatusCode::UNAUTHORIZED {
            resp.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Bearer realm=\"mneme\""),
            );
        }
        resp
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::resources::ResourceRegistry;
    use crate::mcp::tools::ToolRegistry;
    use crate::memory::checkpoint_scheduler::{CheckpointSchedulerConfig, WorkingSessionFactory};
    use crate::memory::working::ActiveSession;
    use crate::scope::ScopeState;
    use crate::storage::Storage;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use serde_json::json;
    use std::sync::Mutex;
    use std::time::Instant;
    use tower::ServiceExt;

    const TOKEN: &str = "test-token-value";

    struct Fixture {
        app: Router,
        /// Where working-session snapshots land.
        sessions_dir: std::path::PathBuf,
        _tmp: tempfile::TempDir,
    }

    impl Fixture {
        /// Number of working-session snapshots on disk.
        fn snapshots(&self) -> usize {
            std::fs::read_dir(&self.sessions_dir)
                .map(|d| d.count())
                .unwrap_or(0)
        }
    }

    /// One successful `tools/call`; returns the JSON-RPC response.
    async fn tool(app: &Router, session: &str, name: &str, args: Value) -> Value {
        let body = json!({
            "jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": {"name": name, "arguments": args}
        });
        let v = body_json(send(app, post(&body, Some(session))).await).await;
        assert_eq!(v["result"]["isError"], false, "{name}: {v}");
        v
    }

    /// The `working` section of `mneme://context` for one session.
    async fn working_turns(app: &Router, session: &str) -> Value {
        let body = json!({
            "jsonrpc": "2.0", "id": 9, "method": "resources/read",
            "params": {"uri": "mneme://context"}
        });
        let v = body_json(send(app, post(&body, Some(session))).await).await;
        let text = v["result"]["contents"][0]["text"].as_str().unwrap();
        serde_json::from_str::<Value>(text).unwrap()["working"].clone()
    }

    fn delete(session: &str) -> Request<Body> {
        Request::builder()
            .method(Method::DELETE)
            .uri(MCP_PATH)
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header(SESSION_HEADER, session)
            .body(Body::empty())
            .unwrap()
    }

    fn options(token: TokenSource) -> HttpOptions {
        HttpOptions {
            bind: "127.0.0.1:0".parse().unwrap(),
            token,
            allowed_origins: vec!["http://allowed.example".into()],
            max_sessions: 4,
            session_idle_ttl: DEFAULT_SESSION_IDLE_TTL,
        }
    }

    fn fixture_with(opts: HttpOptions) -> Fixture {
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
        // As in `cli::run`: every session gets its own working session,
        // scheduler, registries and an orchestrator pointed at its turns.
        let sessions_dir = tmp.path().join("sessions");
        let working = WorkingSessionFactory::new(
            sessions_dir.clone(),
            None,
            CheckpointSchedulerConfig::production(),
        );
        let factory: SessionFactory = Arc::new(move || {
            let (session, scheduler) = working.open().unwrap();
            let scope = ScopeState::new("personal");
            let tools = Arc::new(ToolRegistry::defaults_with_schedulers(
                Arc::clone(&semantic),
                Arc::clone(&procedural),
                Arc::clone(&episodic),
                Arc::clone(&storage),
                cold.clone(),
                1,
                None,
                Some(Arc::clone(&scheduler)),
                Arc::clone(&scope),
                Some(Arc::clone(&session)),
                crate::mcp::tools::size_tier::DEFAULT_MAX_CHARS,
                crate::config::SecretsMode::default(),
            ));
            let resources = Arc::new(ResourceRegistry::defaults(
                Arc::clone(&semantic),
                Arc::clone(&procedural),
                Arc::clone(&episodic),
                Arc::new(
                    (*orchestrator)
                        .clone()
                        .with_active_session(Arc::clone(&session)),
                ),
                cold.clone(),
                1,
                TokenBudget::for_tests(2000),
            ));
            McpSession::new(tools, resources, Arc::clone(&storage))
                .with_session(session, scheduler, Arc::clone(&episodic), scope)
                .with_owned_working_session(true)
        });
        let stateless = Arc::new(factory());
        let (app, _tracker) = router(
            &opts,
            Sessions {
                per_session: factory,
                stateless,
            },
        );
        Fixture {
            app,
            sessions_dir,
            _tmp: tmp,
        }
    }

    fn fixture() -> Fixture {
        fixture_with(options(TokenSource::Static(TOKEN.into())))
    }

    fn post(body: &Value, session: Option<&str>) -> Request<Body> {
        let mut b = Request::builder()
            .method(Method::POST)
            .uri(MCP_PATH)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
        if let Some(s) = session {
            b = b.header(SESSION_HEADER, s);
        }
        b.body(Body::from(serde_json::to_vec(body).unwrap()))
            .unwrap()
    }

    fn initialize() -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"}
            }
        })
    }

    async fn send(app: &Router, req: Request<Body>) -> HttpResponse {
        app.clone().oneshot(req).await.unwrap()
    }

    async fn body_json(resp: HttpResponse) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// initialize + notifications/initialized; returns the session id.
    async fn open_session(app: &Router) -> String {
        let resp = send(app, post(&initialize(), None)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let id = resp
            .headers()
            .get(SESSION_HEADER)
            .expect("initialize must return Mcp-Session-Id")
            .to_str()
            .unwrap()
            .to_owned();
        let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        let resp = send(app, post(&note, Some(&id))).await;
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        id
    }

    #[tokio::test]
    async fn health_needs_no_auth() {
        let f = fixture();
        let req = Request::get(HEALTH_PATH).body(Body::empty()).unwrap();
        let resp = send(&f.app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn health_alias_answers_like_healthz() {
        let f = fixture();
        let a = send(
            &f.app,
            Request::get(HEALTH_PATH).body(Body::empty()).unwrap(),
        )
        .await;
        let b = send(
            &f.app,
            Request::get(HEALTH_ALIAS_PATH).body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(a.status(), StatusCode::OK);
        assert_eq!(b.status(), StatusCode::OK);
        let a = axum::body::to_bytes(a.into_body(), 1024).await.unwrap();
        let b = axum::body::to_bytes(b.into_body(), 1024).await.unwrap();
        assert_eq!(a, b);
    }

    #[tokio::test]
    async fn version_requires_the_bearer_token() {
        let f = fixture();
        let resp = send(
            &f.app,
            Request::get(VERSION_PATH).body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let mut req = Request::get(VERSION_PATH).body(Body::empty()).unwrap();
        req.headers_mut().insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer nope"),
        );
        assert_eq!(send(&f.app, req).await.status(), StatusCode::UNAUTHORIZED);

        let mut req = Request::get(VERSION_PATH).body(Body::empty()).unwrap();
        req.headers_mut().insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {TOKEN}")).unwrap(),
        );
        let resp = send(&f.app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
    }

    #[tokio::test]
    async fn missing_or_wrong_token_is_unauthorized() {
        let f = fixture();
        let mut req = post(&initialize(), None);
        req.headers_mut().remove(header::AUTHORIZATION);
        let resp = send(&f.app, req).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(resp.headers().contains_key(header::WWW_AUTHENTICATE));

        let mut req = post(&initialize(), None);
        req.headers_mut().insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer nope"),
        );
        let resp = send(&f.app, req).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn bearer_scheme_is_case_insensitive() {
        let f = fixture();
        let mut req = post(&initialize(), None);
        req.headers_mut().insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("bearer {TOKEN}")).unwrap(),
        );
        assert_eq!(send(&f.app, req).await.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn disallowed_origin_is_forbidden_and_allowed_origin_passes() {
        let f = fixture();
        let mut req = post(&initialize(), None);
        req.headers_mut().insert(
            header::ORIGIN,
            HeaderValue::from_static("http://evil.example"),
        );
        assert_eq!(send(&f.app, req).await.status(), StatusCode::FORBIDDEN);

        let mut req = post(&initialize(), None);
        req.headers_mut().insert(
            header::ORIGIN,
            HeaderValue::from_static("http://allowed.example"),
        );
        assert_eq!(send(&f.app, req).await.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn initialize_then_tools_list_round_trips() {
        let f = fixture();
        let id = open_session(&f.app).await;
        let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
        let resp = send(&f.app, post(&list, Some(&id))).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json"
        );
        let v = body_json(resp).await;
        assert_eq!(v["id"], 2);
        let tools = v["result"]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|t| t["name"] == "remember"));
    }

    #[tokio::test]
    async fn initialize_reports_the_protocol_version() {
        let f = fixture();
        let resp = send(&f.app, post(&initialize(), None)).await;
        let v = body_json(resp).await;
        assert_eq!(v["result"]["protocolVersion"], crate::mcp::PROTOCOL_VERSION);
        assert_eq!(v["result"]["serverInfo"]["name"], "mneme");
    }

    /// A 2026-07-28 request: no session, per-request protocol metadata.
    fn stateless(id: i64, method: &str, params: Value) -> Request<Body> {
        let mut params = params;
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {}
        });
        let name = params
            .get("name")
            .or_else(|| params.get("uri"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let body = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let mut req = post(&body, None);
        let h = req.headers_mut();
        h.insert(
            "mcp-protocol-version",
            HeaderValue::from_static("2026-07-28"),
        );
        // SEP-2243 standard headers, required from 2026-07-28 on.
        h.insert("mcp-method", HeaderValue::from_str(method).unwrap());
        if let Some(name) = name {
            h.insert("mcp-name", HeaderValue::from_str(&name).unwrap());
        }
        req
    }

    #[tokio::test]
    async fn initialize_echoes_every_supported_version() {
        let mut opts = options(TokenSource::Static(TOKEN.into()));
        opts.max_sessions = 16;
        let f = fixture_with(opts);
        for v in ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"] {
            let mut init = initialize();
            init["params"]["protocolVersion"] = json!(v);
            let r = body_json(send(&f.app, post(&init, None)).await).await;
            assert_eq!(r["result"]["protocolVersion"], v, "{r}");
        }
        // Unknown, and 2026-07-28 (which has no handshake): the newest
        // version that does.
        for v in ["2099-01-01", "2026-07-28"] {
            let mut init = initialize();
            init["params"]["protocolVersion"] = json!(v);
            let r = body_json(send(&f.app, post(&init, None)).await).await;
            assert_eq!(r["result"]["protocolVersion"], "2025-11-25", "{v}: {r}");
        }
    }

    #[tokio::test]
    async fn incomplete_initialize_says_what_is_missing() {
        let f = fixture();
        let init = json!({"jsonrpc": "2.0", "id": 4, "method": "initialize",
                          "params": {"protocolVersion": "2025-06-18"}});
        let r = body_json(send(&f.app, post(&init, None)).await).await;
        assert_eq!(r["id"], 4);
        assert_eq!(r["error"]["code"], -32602);
        let msg = r["error"]["message"].as_str().unwrap();
        assert!(
            msg.contains("capabilities") && msg.contains("clientInfo"),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn server_discover_advertises_both_eras() {
        let f = fixture();
        let resp = send(&f.app, stateless(1, "server/discover", json!({}))).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let r = body_json(resp).await;
        let text = r.to_string();
        assert!(
            text.contains("2026-07-28") && text.contains("2025-06-18"),
            "{r}"
        );
        assert!(text.contains("mneme"), "{r}");
    }

    /// The new protocol end to end: no `initialize`, no session id, and
    /// tools work.
    #[tokio::test]
    async fn stateless_requests_are_served_without_a_session() {
        let f = fixture();
        let resp = send(&f.app, stateless(1, "tools/list", json!({}))).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().get(SESSION_HEADER).is_none());
        let r = body_json(resp).await;
        assert_eq!(r["result"]["tools"].as_array().unwrap().len(), 13, "{r}");

        let call = |id, name: &str, args: Value| {
            stateless(id, "tools/call", json!({"name": name, "arguments": args}))
        };
        let r = body_json(
            send(
                &f.app,
                call(2, "remember", json!({"content": "stateless works"})),
            )
            .await,
        )
        .await;
        assert_eq!(r["result"]["isError"], false, "{r}");
        let r =
            body_json(send(&f.app, call(3, "recall", json!({"query": "stateless"}))).await).await;
        assert!(r.to_string().contains("stateless works"), "{r}");
        // Nothing per-session was opened for these calls.
        assert_eq!(f.snapshots(), 0);
    }

    #[tokio::test]
    async fn stateless_switch_scope_is_refused_with_a_reason() {
        let f = fixture();
        let req = stateless(
            1,
            "tools/call",
            json!({"name": "switch_scope", "arguments": {"scope": "work"}}),
        );
        let r = body_json(send(&f.app, req).await).await;
        assert_eq!(r["result"]["isError"], true, "{r}");
        let text = r["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("statelessly") && text.contains("scope"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn sessions_are_isolated() {
        let f = fixture();
        let a = open_session(&f.app).await;
        let b = open_session(&f.app).await;
        assert_ne!(a, b);
        // One agent's `switch_scope` stays in its own session.
        tool(&f.app, &a, "switch_scope", json!({"scope": "work"})).await;
        let stats = |sid: String| {
            let app = f.app.clone();
            async move {
                let v = tool(&app, &sid, "stats", json!({})).await;
                v["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            }
        };
        assert!(stats(a).await.contains("work"));
        assert!(!stats(b).await.contains("\"work\""));
    }

    /// L1 working turns belong to the session that produced them.
    #[tokio::test]
    async fn working_turns_are_isolated_between_sessions() {
        let f = fixture();
        let a = open_session(&f.app).await;
        let b = open_session(&f.app).await;

        let said = "which tulip varieties did we order";
        tool(
            &f.app,
            &a,
            "record_event",
            json!({"kind": "user_message", "payload": {"content": said}}),
        )
        .await;
        tool(&f.app, &a, "remember", json!({"content": "Queen of Night"})).await;

        let turns_a = working_turns(&f.app, &a).await;
        assert!(turns_a.to_string().contains(said), "{turns_a}");
        assert_eq!(working_turns(&f.app, &b).await, json!([]));

        let turns_total = |v: Value| {
            let text = v["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned();
            serde_json::from_str::<Value>(&text).unwrap()["working"]["turns_total"].clone()
        };
        // record_event: the message turn and the tool turn; remember: one.
        assert_eq!(turns_total(tool(&f.app, &a, "stats", json!({})).await), 3);
        assert_eq!(turns_total(tool(&f.app, &b, "stats", json!({})).await), 0);

        // B's own turns appear in B only.
        tool(&f.app, &b, "pin", json!({"content": "water on Mondays"})).await;
        let turns_b = working_turns(&f.app, &b).await;
        assert_eq!(turns_b.as_array().unwrap().len(), 1, "{turns_b}");
        assert!(!turns_b.to_string().contains("tulip"));
        assert_eq!(working_turns(&f.app, &a).await, turns_a);
    }

    /// DELETE flushes the session's turns before it answers; a session
    /// that never recorded a turn leaves no file behind.
    #[tokio::test]
    async fn delete_flushes_the_working_session_only_if_it_has_turns() {
        let f = fixture();
        let used = open_session(&f.app).await;
        let unused = open_session(&f.app).await;
        tool(&f.app, &used, "remember", json!({"content": "x marks it"})).await;
        tool(&f.app, &unused, "recall", json!({"query": "x"})).await;
        assert_eq!(
            f.snapshots(),
            0,
            "one turn is below the checkpoint threshold"
        );

        assert_eq!(
            send(&f.app, delete(&unused)).await.status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(f.snapshots(), 0, "no turns, no snapshot");
        assert_eq!(
            send(&f.app, delete(&used)).await.status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(f.snapshots(), 1, "DELETE must flush before replying");
    }

    /// A session that expires is closed like a deleted one: its turns
    /// are flushed. Both expiry paths are covered: the request that
    /// finds its own session expired, and the `initialize` that makes
    /// room in the table.
    #[tokio::test]
    async fn expired_sessions_are_flushed() {
        let mut opts = options(TokenSource::Static(TOKEN.into()));
        opts.session_idle_ttl = Duration::from_millis(400);
        let f = fixture_with(opts);
        let wait_for = |n: usize| {
            let f = &f;
            async move {
                let deadline = Instant::now() + Duration::from_secs(5);
                while f.snapshots() != n {
                    assert!(Instant::now() < deadline, "expected {n} snapshot(s)");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        };

        let first = open_session(&f.app).await;
        tool(&f.app, &first, "remember", json!({"content": "first"})).await;
        tokio::time::sleep(Duration::from_millis(450)).await;
        let ping = json!({"jsonrpc": "2.0", "id": 2, "method": "ping"});
        let resp = send(&f.app, post(&ping, Some(&first))).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        wait_for(1).await;

        let second = open_session(&f.app).await;
        tool(&f.app, &second, "remember", json!({"content": "second"})).await;
        tokio::time::sleep(Duration::from_millis(450)).await;
        open_session(&f.app).await;
        wait_for(2).await;
    }

    /// Idle expiry and listener shutdown both close sessions, and only
    /// a session with turns writes a snapshot.
    #[tokio::test]
    async fn expired_and_drained_sessions_are_flushed() {
        let mut opts = options(TokenSource::Static(TOKEN.into()));
        opts.session_idle_ttl = Duration::from_millis(400);
        let tmp = tempfile::TempDir::new().unwrap();
        let working = WorkingSessionFactory::new(
            tmp.path().to_path_buf(),
            None,
            CheckpointSchedulerConfig::production(),
        );
        let storage: Arc<dyn Storage> = crate::storage::memory_impl::MemoryStorage::new();
        let opened: Arc<Mutex<Vec<Arc<ActiveSession>>>> = Arc::default();
        let bare = {
            let storage = Arc::clone(&storage);
            move |session, scheduler| {
                McpSession::new(
                    Arc::new(ToolRegistry::new()),
                    Arc::new(ResourceRegistry::new()),
                    Arc::clone(&storage),
                )
                .with_session(
                    session,
                    scheduler,
                    Arc::new(crate::memory::episodic::EpisodicStore::new(Arc::clone(
                        &storage,
                    ))),
                    ScopeState::new("personal"),
                )
            }
        };
        let (s0, k0) = working.open().unwrap();
        let stateless = Arc::new(bare(s0, k0));
        let factory: SessionFactory = {
            let opened = Arc::clone(&opened);
            let bare = bare.clone();
            Arc::new(move || {
                let (session, scheduler) = working.open().unwrap();
                opened.lock().unwrap().push(Arc::clone(&session));
                bare(session, scheduler).with_owned_working_session(true)
            })
        };
        let (app, tracker) = router(
            &opts,
            Sessions {
                per_session: factory,
                stateless,
            },
        );
        let snapshots = || std::fs::read_dir(tmp.path()).unwrap().count();
        let wait_for = |n: usize| async move {
            let deadline = Instant::now() + Duration::from_secs(5);
            while snapshots() != n {
                assert!(Instant::now() < deadline, "expected {n} snapshot(s)");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };

        open_session(&app).await;
        open_session(&app).await;
        assert_eq!(tracker.live_count(), 2);
        opened.lock().unwrap()[0].push_turn("user", "expired");
        wait_for(1).await;
        let deadline = Instant::now() + Duration::from_secs(5);
        while tracker.live_count() != 0 {
            assert!(Instant::now() < deadline, "idle sessions were not closed");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(snapshots(), 1, "only the session with a turn is written");

        open_session(&app).await;
        opened.lock().unwrap()[2].push_turn("user", "drained");
        tracker.close_all().await;
        assert_eq!(snapshots(), 2);
        assert_eq!(tracker.live_count(), 0);
    }

    #[tokio::test]
    async fn missing_session_header_is_bad_request() {
        let f = fixture();
        let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
        let resp = send(&f.app, post(&list, None)).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn unknown_session_is_not_found() {
        let f = fixture();
        let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
        let resp = send(&f.app, post(&list, Some("does-not-exist"))).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn delete_ends_the_session() {
        let f = fixture();
        let id = open_session(&f.app).await;
        let del = || delete(&id);
        assert_eq!(send(&f.app, del()).await.status(), StatusCode::NO_CONTENT);
        assert_eq!(send(&f.app, del()).await.status(), StatusCode::NOT_FOUND);
        let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
        let resp = send(&f.app, post(&list, Some(&id))).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn get_is_method_not_allowed() {
        let f = fixture();
        let req = Request::get(MCP_PATH)
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .body(Body::empty())
            .unwrap();
        let resp = send(&f.app, req).await;
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(resp.headers()[header::ALLOW], "POST, DELETE");
    }

    #[tokio::test]
    async fn batches_and_bad_json_are_rejected() {
        let f = fixture();
        let batch = json!([{"jsonrpc": "2.0", "id": 1, "method": "ping"}]);
        let resp = send(&f.app, post(&batch, None)).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(resp).await["error"]["code"], -32600);

        let mut req = post(&json!({}), None);
        *req.body_mut() = Body::from("{not json");
        let resp = send(&f.app, req).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(resp).await["error"]["code"], -32700);
    }

    #[tokio::test]
    async fn session_table_is_capped() {
        let f = fixture();
        for _ in 0..4 {
            let resp = send(&f.app, post(&initialize(), None)).await;
            assert_eq!(resp.status(), StatusCode::OK);
        }
        let resp = send(&f.app, post(&initialize(), None)).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn idle_sessions_expire() {
        let mut opts = options(TokenSource::Static(TOKEN.into()));
        opts.session_idle_ttl = Duration::from_millis(1);
        let f = fixture_with(opts);
        let resp = send(&f.app, post(&initialize(), None)).await;
        let id = resp.headers()[SESSION_HEADER].to_str().unwrap().to_owned();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let ping = json!({"jsonrpc": "2.0", "id": 2, "method": "ping"});
        let resp = send(&f.app, post(&ping, Some(&id))).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn file_token_is_reread_per_request() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("token");
        std::fs::write(&path, format!("{TOKEN}\n")).unwrap();
        let f = fixture_with(options(TokenSource::File(path.clone())));
        // Trailing newline in the file is ignored.
        assert_eq!(
            send(&f.app, post(&initialize(), None)).await.status(),
            StatusCode::OK
        );
        std::fs::write(&path, "rotated").unwrap();
        assert_eq!(
            send(&f.app, post(&initialize(), None)).await.status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn empty_token_refuses_everything() {
        let f = fixture_with(options(TokenSource::Static("  ".into())));
        let mut req = post(&initialize(), None);
        req.headers_mut()
            .insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer "));
        let resp = send(&f.app, req).await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn serve_binds_and_shuts_down() {
        // Exercise `serve` end-to-end over a real socket. No
        // `initialize` is sent, so the factory is never called.
        let factory: SessionFactory = Arc::new(|| unreachable!("no session is opened"));
        let storage: Arc<dyn Storage> = crate::storage::memory_impl::MemoryStorage::new();
        let stateless = Arc::new(McpSession::new(
            Arc::new(ToolRegistry::new()),
            Arc::new(ResourceRegistry::new()),
            storage,
        ));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let mut opts = options(TokenSource::Static(TOKEN.into()));
        opts.bind = addr;
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let sessions = Sessions {
            per_session: factory,
            stateless,
        };
        let handle = tokio::spawn(serve(opts, sessions, async {
            let _ = rx.await;
        }));
        // Poll /healthz over raw TCP until the listener is up.
        let mut ok = false;
        for _ in 0..50 {
            if let Ok(mut s) = tokio::net::TcpStream::connect(addr).await {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                s.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
                let mut buf = String::new();
                s.read_to_string(&mut buf).await.unwrap();
                ok = buf.starts_with("HTTP/1.1 200");
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(ok, "healthz did not answer 200");
        tx.send(()).unwrap();
        handle.await.unwrap().unwrap();
    }
}
