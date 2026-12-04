//! `mneme run` — load config, take the lockfile, open storage, start
//! the MCP server on stdio. The same boot path backs `mneme daemon`
//! (Unix socket, optionally plus HTTP) and `mneme serve` (HTTP only);
//! only the [`TransportMode`] differs.
//!
//! Sequence on startup:
//!   1. Resolve `~/.mneme/` (or env-overridden root).
//!   2. Load `config.toml`, falling back to defaults if missing.
//!   3. Verify `schema_version` is no newer than this binary supports.
//!   4. Acquire the exclusive lockfile (`~/.mneme/.lock`).
//!   5. Open `RedbStorage` over `~/.mneme/episodic/` (replays WAL forward).
//!   6. Build the MCP `Server` with the storage handle.
//!   7. Run until peer EOF or SIGTERM/Ctrl-C.
//!
//! On shutdown the storage drops naturally — the WAL writer thread joins
//! synchronously in `Drop`, ensuring the active segment is fdatasync'd
//! one last time before the lockfile guard is released.

use std::sync::Arc;

use crate::Result;
use crate::config::Config;
use crate::embed::{self, Embedder};
use crate::mcp::resources::ResourceRegistry;
use crate::mcp::server::{McpSession, Server};
use crate::mcp::tools::ToolRegistry;
use crate::memory::checkpoint_scheduler::{
    CheckpointScheduler, CheckpointSchedulerConfig, WorkingSessionFactory,
};
use crate::memory::consolidation::ConsolidationParams;
use crate::memory::consolidation_scheduler::{ConsolidationScheduler, SchedulerConfig};
use crate::memory::episodic::{EpisodicStore, OPEN_SESSION_KEY};
use crate::memory::procedural::ProceduralStore;
use crate::memory::semantic::{SemanticStore, SnapshotConfig};
use crate::memory::working::ActiveSession;
use crate::orchestrator::{Orchestrator, TokenBudget};
use crate::scope::ScopeState;
use crate::storage::Storage;
use crate::storage::layout;
use crate::storage::lockfile::LockGuard;
use crate::{MnemeError, migrate};

/// Lightweight RAII guard for the daemon's per-connection
/// `active_clients` counter. Creates at accept time (increments),
/// drops on task exit (decrements + logs). Replaces three manual
/// `fetch_sub` + `tracing::info!` sites that were easy to forget
/// in an early-return path.
struct ConnectionGuard {
    counter: Arc<std::sync::atomic::AtomicUsize>,
}

impl ConnectionGuard {
    fn new(counter: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
        let n = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        tracing::info!(active = n, "transport=daemon-serve-many: client accepted");
        Self {
            counter: Arc::clone(counter),
        }
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        let n = self
            .counter
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed)
            .saturating_sub(1);
        tracing::info!(
            active = n,
            "transport=daemon-serve-many: client disconnected"
        );
    }
}

/// Env-var override that swaps the embedder for the deterministic
/// stub. Set by tests + offline CI runs; logging mentions it loudly so
/// nobody thinks they're embedding for real.
const EMBEDDER_OVERRIDE_ENV: &str = "MNEME_EMBEDDER";

/// Which transport the MCP server speaks. The boot path
/// ([`execute_with_mode`]) is identical for every mode — only the
/// reader/writer pair fed to `Server::new` differs. The `Daemon*`
/// variants share registry construction across connections via Arc;
/// per-connection auth verification (ADR-0012 D3) lands in M4.
#[derive(Debug)]
pub enum TransportMode {
    /// Read JSON-RPC frames from stdin, write replies to stdout.
    /// v1.0 default, retained as the `--stdio` opt-in per ADR-0012
    /// D10.
    Stdio,
    /// Bind `<root>/run/mneme.sock`, accept exactly one client
    /// connection, then drop the listener (RAII unlinks the socket
    /// file). Serve the accepted stream until EOF. Used by M2's
    /// `daemon_e2e` baseline test and as a debugging aid; production
    /// `mneme daemon` uses [`Self::DaemonServeMany`].
    DaemonAcceptOne,
    /// M3 production daemon mode (ADR-0012 D2/D6/D7). Bind
    /// `<root>/run/mneme.sock` and run a long-running accept loop:
    /// every accepted connection is spawned as its own tokio task
    /// that builds a `Server` wrapping the socket halves and runs
    /// until EOF. The accept loop terminates only on
    /// SIGTERM/Ctrl-C or process death. Multiple clients are served
    /// concurrently; storage writes serialise through the existing
    /// single-writer seam (ADR-0012 D8). Idle-timeout shutdown
    /// (D6 — auto-exit after `[daemon] idle_timeout_minutes` with
    /// no clients) and SSE keepalive (D7) land in following M3
    /// commits.
    DaemonServeMany,
    /// MCP Streamable HTTP on a TCP port (`mneme serve`). Foreground,
    /// multi-client, no idle timeout: built for containers, where a
    /// service manager owns the lifecycle and agents in other
    /// containers connect over the network. `bind` overrides
    /// `$MNEME_HTTP_BIND` and `[http] bind`.
    Http { bind: Option<String> },
}

/// Environment overrides for `[http]`, read only at boot.
pub const HTTP_BIND_ENV: &str = "MNEME_HTTP_BIND";
pub const HTTP_TOKEN_ENV: &str = "MNEME_HTTP_TOKEN";
pub const HTTP_TOKEN_FILE_ENV: &str = "MNEME_HTTP_TOKEN_FILE";
pub const HTTP_ALLOWED_ORIGINS_ENV: &str = "MNEME_HTTP_ALLOWED_ORIGINS";

/// Resolve the HTTP listener settings. Precedence, highest first:
/// `bind_override` (the `--bind` flag), environment, `[http]`, defaults.
///
/// Token: `$MNEME_HTTP_TOKEN` (literal), then `$MNEME_HTTP_TOKEN_FILE`,
/// then `[http] token_file`, then the daemon's `<root>/run/auth.token`,
/// generated if absent. `env` is injected so tests don't have to mutate
/// the process environment.
pub(crate) fn resolve_http_options(
    cfg: &crate::config::HttpConfig,
    root: &std::path::Path,
    bind_override: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<crate::mcp::transport::http::HttpOptions> {
    use crate::mcp::transport::http::{HttpOptions, TokenSource};

    let env_nonempty = |k: &str| env(k).filter(|v| !v.trim().is_empty());

    let bind_str = bind_override
        .map(str::to_owned)
        .or_else(|| env_nonempty(HTTP_BIND_ENV))
        .unwrap_or_else(|| cfg.bind.clone());
    let bind: std::net::SocketAddr = bind_str.trim().parse().map_err(|e| {
        MnemeError::Config(format!(
            "invalid HTTP bind address {bind_str:?} (expected host:port, e.g. 0.0.0.0:7878): {e}"
        ))
    })?;

    let token = if let Some(t) = env_nonempty(HTTP_TOKEN_ENV) {
        TokenSource::Static(t)
    } else if let Some(f) = env_nonempty(HTTP_TOKEN_FILE_ENV) {
        TokenSource::File(f.trim().into())
    } else if !cfg.token_file.trim().is_empty() {
        TokenSource::File(cfg.token_file.trim().into())
    } else {
        let path = crate::daemon::auth::ensure_token(root)
            .map_err(|e| MnemeError::Config(format!("ensure auth token: {e}")))?;
        TokenSource::File(path)
    };

    let allowed_origins = match env(HTTP_ALLOWED_ORIGINS_ENV) {
        Some(v) => v
            .split(',')
            .map(str::trim)
            .filter(|o| !o.is_empty())
            .map(str::to_owned)
            .collect(),
        None => cfg.allowed_origins.clone(),
    };

    Ok(HttpOptions {
        bind,
        token,
        allowed_origins,
        max_sessions: cfg.max_sessions,
        session_idle_ttl: std::time::Duration::from_secs(
            cfg.session_idle_minutes.max(1).saturating_mul(60),
        ),
    })
}

pub fn execute() -> Result<()> {
    execute_with_mode(TransportMode::Stdio)
}

pub fn execute_with_mode(mode: TransportMode) -> Result<()> {
    // Ignore SIGTTIN/SIGTTOU. If the user runs `mneme run &` in an
    // interactive shell, our stdin read would otherwise trigger SIGTTIN
    // → process stopped, and any SIGTERM the user sends afterwards gets
    // queued (the process can't process signals while stopped, and the
    // stdin read re-stops us immediately after SIGCONT). Ignoring these
    // makes the read return `EIO` instead, surfacing as a clean exit.
    // Real MCP hosts (Claude Desktop / Code) pipe stdin, so they never
    // trigger SIGTTIN — this is purely about manual-shell ergonomics.
    unsafe {
        libc::signal(libc::SIGTTIN, libc::SIG_IGN);
        libc::signal(libc::SIGTTOU, libc::SIG_IGN);
    }

    let root = layout::default_root().ok_or_else(|| {
        MnemeError::Config("could not resolve home directory for ~/.mneme".into())
    })?;
    // Best-effort scaffold so a fresh user can `mneme run` without
    // having explicitly invoked `mneme init` first.
    layout::scaffold(&root)?;

    let config_path = root.join("config.toml");
    let (config, config_present) = Config::load_reporting(&config_path)?;
    if !config_present {
        tracing::warn!(
            path = %config_path.display(),
            "config.toml not found; running on built-in defaults — \
             run `mneme init` to write an editable config"
        );
    }

    let on_disk_version = migrate::current_version(&root)?;
    if on_disk_version > migrate::CURRENT_SCHEMA_VERSION {
        return Err(MnemeError::Migration(format!(
            "on-disk schema_version {} is newer than this binary supports ({}); upgrade mneme",
            on_disk_version,
            migrate::CURRENT_SCHEMA_VERSION
        )));
    }
    if on_disk_version < migrate::CURRENT_SCHEMA_VERSION {
        migrate::migrate_to(&root, migrate::CURRENT_SCHEMA_VERSION)?;
    }

    let lock_path = root.join(".lock");
    let lock = LockGuard::acquire(&lock_path)?;

    // ADR-0013 P7: if the data dir has a keystore.json, the daemon
    // refuses to bind its socket without a KEK (keyring entry OR
    // MNEME_RECOVERY_PHRASE env). When encryption is off, this is a
    // single Keystore::load returning None and the legacy plaintext
    // path is taken — no observable behaviour change for v1.0/v1.1
    // users. When encryption is on, every byte written below this
    // line through `storage_dyn`, `procedural`, sessions, semantic
    // snapshot, and cold archive is sealed before it lands on disk.
    let keyring = crate::crypto::OsKeyring::new();
    let (storage_dyn, data_aead) =
        crate::crypto::boot::open_episodic_storage_and_aead(&root, &keyring)?;

    let embedder = build_embedder(&config, &root)?;
    let active_model_name = active_embedder_model_name(&config);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(MnemeError::Io)?;
    // If the active embedder differs from the one that produced the
    // on-disk vectors, re-embed every stored memory before opening the
    // semantic store. This both replaces the stale snapshot/WAL and
    // makes the existing memories searchable under the new model.
    match runtime.block_on(crate::embed::migrate::migrate_if_needed(
        &root,
        Arc::clone(&storage_dyn),
        Arc::clone(&embedder),
        &active_model_name,
        data_aead.clone(),
    ))? {
        crate::embed::migrate::Outcome::NoChange => {}
        crate::embed::migrate::Outcome::Migrated { count } => {
            tracing::info!(
                count,
                model = %active_model_name,
                dim = embedder.dim(),
                "re-embedded memories under new embedder identity"
            );
        }
    }
    // SemanticStore::open spawns a tokio task for the snapshot
    // scheduler, so it has to be constructed inside the runtime
    // context. Build the SnapshotConfig from `config.checkpoints` and
    // hand it through.
    let snap_cfg = SnapshotConfig {
        inserts_threshold: config.checkpoints.hnsw_snapshot_inserts,
        interval: std::time::Duration::from_secs(
            (config.checkpoints.hnsw_snapshot_minutes as u64).saturating_mul(60),
        ),
        enabled: true,
    };
    let semantic = runtime.block_on(async {
        SemanticStore::open_with_crypto(
            &root,
            Arc::clone(&storage_dyn),
            embedder,
            snap_cfg,
            data_aead.clone(),
        )
    })?;
    let procedural = Arc::new(ProceduralStore::open_with_crypto(&root, data_aead.clone())?);
    let episodic = Arc::new(
        EpisodicStore::new(Arc::clone(&storage_dyn))
            .with_hot_to_warm_days(config.consolidation.hot_to_warm_days)
            .with_index_kinds(config.episodic.index_kinds.clone())
            .with_touch_on_recall(config.episodic.touch_on_recall),
    );
    let auto_context_budget = TokenBudget::from_config(&config.budgets);
    let cold = crate::storage::archive::ColdArchive::new_with_crypto(&root, data_aead.clone());

    // Process-lifetime "current scope" cell. Initialised from
    // `MNEME_SCOPE` if the environment sets it, else `[scopes] default`;
    // overridden per-connection by roots derivation when
    // `[scopes] derive_from_roots` is on; mutated by `switch_scope`.
    let default_scope = crate::scope::boot_default_scope(&config.scopes.default);
    if default_scope != config.scopes.default {
        tracing::info!(
            scope = %default_scope,
            configured = %config.scopes.default,
            "default scope overridden by {}",
            crate::scope::SCOPE_ENV_VAR
        );
    }
    let scope_state = ScopeState::new(&default_scope);
    let derive_scope_from_roots = config.scopes.derive_from_roots;
    let dispatch_policy = crate::mcp::dispatch::DispatchPolicy::from_config(&config);

    // `remember` / `update` content ceiling (release-planning v2.1
    // §5.3). Configured via `[budgets] max_remember_chars`; the
    // 500/2,000-character advisory and warning bounds inside
    // `size_tier` are fixed.
    let max_remember_chars = config.budgets.max_remember_chars;

    // `[guardrails] secrets`: what the write tools do with
    // credential-shaped content. Threaded into every tool registry.
    let secrets_mode = config.guardrails.secrets;

    // Daemon idle-timeout (ADR-0012 D6). Honored only by
    // `DaemonServeMany`; stdio + DaemonAcceptOne ignore it. `0`
    // disables — daemon then only stops via SIGTERM / `mneme stop`.
    let daemon_idle_timeout_minutes = config.daemon.idle_timeout_minutes;

    // Daemon auth token (ADR-0012 D3). `ensure_token` generates the
    // file if absent (no-op if present). The handshake helper
    // reads the token from disk PER CONNECTION — not once at boot —
    // per D3's explicit "no in-memory caching that would defeat
    // rotation" requirement. An in-memory snapshot would let stale
    // `mneme auth rotate`-out tokens still pass the gate (caught by
    // `tests/daemon_e2e.rs::token_rotation_mid_session_*`). The
    // disk read is a one-syscall hop on connection establishment,
    // not the per-request hot path — D3's "once per connection,
    // not once per request" cost analysis.
    crate::daemon::auth::ensure_token(&root)
        .map_err(|e| MnemeError::Config(format!("ensure auth token: {e}")))?;
    // Share the data-dir root with each spawned connection task so
    // its handshake can re-read the current token bytes.
    let daemon_root = Arc::new(root.clone());

    // HTTP listener settings: always for `mneme serve`, and for the
    // daemon when `[http] enabled`. Resolved here so a bad bind
    // address or unreadable token setting fails before any serving.
    let http = match &mode {
        TransportMode::Http { bind } => Some(resolve_http_options(
            &config.http,
            &root,
            bind.as_deref(),
            |k| std::env::var(k).ok(),
        )?),
        TransportMode::DaemonServeMany if config.http.enabled => {
            Some(resolve_http_options(&config.http, &root, None, |k| {
                std::env::var(k).ok()
            })?)
        }
        _ => None,
    };

    // First-boot upgrade audit (release-planning §5.3, Invariant 7).
    // Scans L4 once for memories above max_remember_chars and writes
    // a passive summary to ~/.mneme/diagnostics.log so users
    // upgrading from v1.0 (which accepted arbitrary-size content)
    // can find oversized entries without spelunking. Gated by
    // ~/.mneme/run/upgrade-audit.done — runs at most once per data
    // dir. Existing memories are NEVER auto-modified (verbatim
    // principle). Best-effort: log + continue on error rather than
    // refuse to boot — the audit is informational, not load-bearing.
    match runtime.block_on(crate::upgrade_audit::run_if_needed(
        &root,
        &storage_dyn,
        max_remember_chars,
    )) {
        Ok(crate::upgrade_audit::AuditOutcome::AlreadyDone) => {}
        Ok(crate::upgrade_audit::AuditOutcome::Ran(stats)) => {
            tracing::info!(
                total = stats.total(),
                normal = stats.normal,
                advisory = stats.advisory,
                warning = stats.warning,
                over_limit = stats.over_limit,
                log_path = %crate::upgrade_audit::diagnostics_log_path(&root).display(),
                "v1.1 first-boot upgrade audit complete"
            );
        }
        Err(e) => {
            tracing::warn!(error = %e, "v1.1 first-boot upgrade audit failed; continuing");
        }
    }

    // Spawn the L3 consolidation scheduler. Watches the semantic +
    // episodic activity counters for idle windows; fires
    // `consolidation::run` on the configured cadence so hot-tier
    // growth is bounded without the agent having to ask for it.
    // Construction must happen inside the runtime context (it
    // `tokio::spawn`s).
    // The L4 handle also lets each pass sweep orphan vectors — index
    // entries whose metadata row is gone because a `forget` was
    // interrupted between the two writes.
    let consolidation_scheduler = runtime.block_on(async {
        // The shared store, so its keyword index sees rows leave for
        // cold.
        ConsolidationScheduler::start_with_shared_store(
            Arc::clone(&episodic),
            cold.clone(),
            ConsolidationParams::from_config(&config.consolidation),
            SchedulerConfig::from_config(&config.consolidation),
            vec![semantic.activity_counter(), episodic.activity_counter()],
            Some(Arc::clone(&semantic)),
        )
    });

    // L1 working session + its checkpoint scheduler. One ActiveSession
    // per `mneme run` lifetime; the scheduler flushes on the configured
    // cadence + on shutdown.
    let active_session = ActiveSession::open_with_crypto(root.join("sessions"), data_aead.clone())?;
    let checkpoint_scheduler = runtime.block_on(async {
        CheckpointScheduler::start(
            Arc::clone(&active_session),
            CheckpointSchedulerConfig::from_config(&config.checkpoints),
        )
    });

    // The orchestrator is built AFTER the active session so it can
    // pull the L1 working layer into auto-context (`mneme://context`).
    let orchestrator = Arc::new(
        Orchestrator::new(
            Arc::clone(&semantic),
            Arc::clone(&procedural),
            Arc::clone(&episodic),
        )
        .with_active_session(Arc::clone(&active_session))
        .with_auto_context(config.auto_context.clone()),
    );
    semantic.set_demote_margin(config.recall.demote_margin);

    let sessions_dir = root.join("sessions");
    // The daemon and the HTTP listener open one working session per
    // client from this; stdio keeps the boot session above.
    let working_sessions = WorkingSessionFactory::new(
        sessions_dir.clone(),
        data_aead.clone(),
        CheckpointSchedulerConfig::from_config(&config.checkpoints),
    );
    let result = runtime
        .block_on(async_main(
            BootedStorage {
                storage: Arc::clone(&storage_dyn),
                cold,
            },
            BootedMemory {
                semantic: Arc::clone(&semantic),
                procedural: Arc::clone(&procedural),
                episodic: Arc::clone(&episodic),
            },
            BootedSchedulers {
                consolidation: Arc::clone(&consolidation_scheduler),
                checkpoint_scheduler: Arc::clone(&checkpoint_scheduler),
                active_session: Arc::clone(&active_session),
            },
            DaemonRuntimeConfig {
                mode,
                root: root.clone(),
                orchestrator: Arc::clone(&orchestrator),
                scope_state,
                // The resolved boot scope, not the raw config value —
                // otherwise `MNEME_SCOPE` would apply to the shared cell
                // but not to the fresh per-connection cells that
                // `DaemonServeMany` mints.
                default_scope: default_scope.clone(),
                derive_scope_from_roots,
                dispatch_policy,
                working_sessions,
                sessions_dir,
                auto_context_budget,
                schema_version: on_disk_version.max(migrate::CURRENT_SCHEMA_VERSION),
                active_model_name: active_model_name.clone(),
                max_remember_chars,
                secrets_mode,
                daemon_idle_timeout_minutes,
                daemon_root,
                http,
            },
        ))
        .map_err(|e| MnemeError::Mcp(format!("server exited with error: {e}")));

    // Stop the checkpoint scheduler before the consolidation +
    // semantic shutdowns so its final flush lands first. shutdown()
    // also writes the clean-shutdown marker.
    if let Err(e) = runtime.block_on(checkpoint_scheduler.shutdown()) {
        tracing::warn!(error = %e, "checkpoint scheduler shutdown reported error");
    }

    // Stop the consolidation scheduler before the semantic shutdown so
    // it can't fire one more pass mid-tear-down. Its current pass (if
    // any) is awaited inside `shutdown`.
    runtime.block_on(consolidation_scheduler.shutdown());

    // Ask the snapshot scheduler to write a final HNSW snapshot
    // before tearing down the runtime — saves the next boot a full
    // WAL replay.
    if let Err(e) = runtime.block_on(semantic.shutdown()) {
        tracing::warn!(error = %e, "semantic store shutdown reported error");
    }

    // `tokio::io::stdin()` reads via `spawn_blocking`, and that worker
    // thread can still be wedged in `read(2)` after `block_on` returns.
    // Letting the runtime drop normally would block forever waiting for it.
    // Detach the blocking pool instead so the process can exit promptly.
    runtime.shutdown_background();

    // Explicit cleanup: drop the LockGuard (which removes the file) and,
    // belt-and-suspenders, force-remove if Drop somehow didn't.
    drop(lock);
    if lock_path.exists()
        && let Err(e) = std::fs::remove_file(&lock_path)
    {
        tracing::warn!(error = %e, path = %lock_path.display(), "lockfile cleanup failed");
    }

    result
}

/// Bundles the raw storage layer: the `Storage` trait handle and the
/// cold-tier archive. Constructed once in `execute_with_mode` and
/// consumed by `async_main`.
struct BootedStorage {
    storage: Arc<dyn Storage>,
    cold: crate::storage::archive::ColdArchive,
}

/// Bundles the three memory store Arcs: L4 semantic, L0 procedural,
/// L3 episodic.
struct BootedMemory {
    semantic: Arc<SemanticStore>,
    procedural: Arc<ProceduralStore>,
    episodic: Arc<EpisodicStore>,
}

/// Bundles background-task handles: L3 consolidation scheduler, L1
/// checkpoint scheduler, and the active-session tracker.
struct BootedSchedulers {
    consolidation: Arc<ConsolidationScheduler>,
    checkpoint_scheduler: Arc<CheckpointScheduler>,
    active_session: Arc<ActiveSession>,
}

/// Opens the L1 working session for one client: the session, its
/// scheduler, and whether the client owns them (and so must close them).
type OpenWorking =
    Arc<dyn Fn() -> (Arc<ActiveSession>, Arc<CheckpointScheduler>, bool) + Send + Sync>;

/// Runtime configuration knobs that don't belong to a single lifecycle
/// layer: transport mode, paths, scope state, token budget, etc.
struct DaemonRuntimeConfig {
    mode: TransportMode,
    root: std::path::PathBuf,
    orchestrator: Arc<Orchestrator>,
    scope_state: Arc<ScopeState>,
    /// Boot-time `[scopes] default` value. SEC-001: `DaemonServeMany`
    /// constructs a fresh `ScopeState` cell from this string for every
    /// accepted connection so `switch_scope` writes can't leak across
    /// concurrent agents. The shared `scope_state` above is still used
    /// by the single-client transports (`Stdio`, `DaemonAcceptOne`).
    default_scope: String,
    /// `[scopes] derive_from_roots` — whether each connection may
    /// replace its default scope with one derived from the client's
    /// `initialize` roots.
    derive_scope_from_roots: bool,
    /// What a successful tool call leaves behind: `[episodic]
    /// auto_log_tool_calls` / `log_tool_call_values` and `[working]
    /// record_tool_turns`.
    dispatch_policy: crate::mcp::dispatch::DispatchPolicy,
    /// Opens the per-client L1 working session for daemon connections
    /// and HTTP sessions.
    working_sessions: WorkingSessionFactory,
    sessions_dir: std::path::PathBuf,
    auto_context_budget: TokenBudget,
    schema_version: u32,
    active_model_name: String,
    max_remember_chars: usize,
    secrets_mode: crate::config::SecretsMode,
    daemon_idle_timeout_minutes: u64,
    daemon_root: Arc<std::path::PathBuf>,
    /// Streamable HTTP listener settings; `Some` for `mneme serve` and
    /// for a daemon with `[http] enabled`.
    http: Option<crate::mcp::transport::http::HttpOptions>,
}

async fn async_main(
    booted_storage: BootedStorage,
    booted_memory: BootedMemory,
    booted_schedulers: BootedSchedulers,
    cfg: DaemonRuntimeConfig,
) -> anyhow::Result<()> {
    // Destructure the bundles so the function body reads identically
    // to the pre-refactor 19-param version — no body changes needed.
    let BootedStorage { storage, cold } = booted_storage;
    let BootedMemory {
        semantic,
        procedural,
        episodic,
    } = booted_memory;
    let BootedSchedulers {
        consolidation,
        checkpoint_scheduler,
        active_session,
    } = booted_schedulers;
    let DaemonRuntimeConfig {
        mode,
        root,
        orchestrator,
        scope_state,
        default_scope,
        derive_scope_from_roots,
        dispatch_policy,
        working_sessions,
        sessions_dir,
        auto_context_budget,
        schema_version,
        active_model_name,
        max_remember_chars,
        secrets_mode,
        daemon_idle_timeout_minutes,
        daemon_root,
        http,
    } = cfg;

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        protocol = crate::mcp::PROTOCOL_VERSION,
        embed_dim = semantic.dim(),
        transport = ?mode,
        "mneme MCP server starting"
    );

    // ADR-0009 — emit `session_start` to L3 before serving traffic so
    // the brackets around a session are explicit in the activity log.
    // Best-effort: a failed emit logs a warning and proceeds (the
    // server still serves; missing one boundary event is degraded
    // mode, not a fatal condition).
    // Repair the bracket the previous process never closed (kill -9,
    // crash, power loss) before opening this one. Best effort.
    match close_unclosed_session(storage.as_ref(), &episodic, "boot").await {
        Ok(Some(prev)) => {
            tracing::info!(session_id = %prev, "closed previous session left open by an unclean exit");
        }
        Ok(None) => {}
        Err(e) => tracing::warn!(error = %e, "failed to close the previous session"),
    }
    let session_id = active_session.id().to_string();
    let started_at = active_session.started_at().to_rfc3339();
    let session_start_payload = serde_json::json!({
        "session_id": session_id,
        "started_at": started_at,
        "embedder": &active_model_name,
        "embed_dim": semantic.dim(),
        "version": env!("CARGO_PKG_VERSION"),
        "protocol": crate::mcp::PROTOCOL_VERSION,
    });
    if let Err(e) = episodic
        .record_json(
            "session_start",
            &scope_state.current(),
            &session_start_payload,
        )
        .await
    {
        tracing::warn!(error = %e, "failed to record session_start event");
    }
    if let Err(e) = mark_session_open(
        storage.as_ref(),
        &session_id,
        &scope_state.current(),
        &started_at,
    )
    .await
    {
        tracing::warn!(error = %e, "failed to write the open-session marker");
    }

    // Boxed trait objects so every stream transport hands
    // `Server::run` the same concrete reader/writer types — one
    // monomorphisation regardless of mode. Per-syscall virtual call
    // cost is negligible against JSON-RPC parsing + storage IO.
    type AsyncReader = Box<dyn tokio::io::AsyncRead + Send + Unpin>;
    type AsyncWriter = Box<dyn tokio::io::AsyncWrite + Send + Unpin>;

    // Build registries ONCE per process. `DaemonServeMany` Arc::clones
    // them per accepted connection; the single-shot modes also use
    // the shared instances so the construction cost (cheap, but
    // not free — every `defaults_with_schedulers` Arc-wraps every
    // tool/resource) lands once.
    let tool_registry: Arc<ToolRegistry> = Arc::new(ToolRegistry::defaults_with_schedulers(
        Arc::clone(&semantic),
        Arc::clone(&procedural),
        Arc::clone(&episodic),
        Arc::clone(&storage),
        cold.clone(),
        schema_version,
        Some(Arc::clone(&consolidation)),
        Some(Arc::clone(&checkpoint_scheduler)),
        Arc::clone(&scope_state),
        Some(Arc::clone(&active_session)),
        max_remember_chars,
        secrets_mode,
    ));
    let resource_registry: Arc<ResourceRegistry> =
        Arc::new(ResourceRegistry::defaults_with_schedulers(
            Arc::clone(&semantic),
            Arc::clone(&procedural),
            Arc::clone(&episodic),
            Arc::clone(&orchestrator),
            cold.clone(),
            schema_version,
            auto_context_budget,
            Some(Arc::clone(&consolidation)),
            Some(Arc::clone(&checkpoint_scheduler)),
            Some(Arc::clone(&active_session)),
            Some(sessions_dir.clone()),
            Some(Arc::clone(&scope_state)),
            Some((Arc::clone(&storage), max_remember_chars)),
        ));

    // Per-connection helper: build the Server for a transport pair
    // and run it until EOF. Used by every mode; the `with_signal`
    // flag wraps `server.run()` in a `tokio::select!` against
    // shutdown_signal so single-shot modes can exit on SIGTERM
    // mid-serve. `DaemonServeMany` passes `false` because the
    // outer accept loop owns the signal.
    let serve_one = |reader: AsyncReader,
                     writer: AsyncWriter,
                     with_signal: bool,
                     tool: Arc<ToolRegistry>,
                     resource: Arc<ResourceRegistry>,
                     storage: Arc<dyn Storage>,
                     active_session: Arc<ActiveSession>,
                     checkpoint_scheduler: Arc<CheckpointScheduler>,
                     episodic: Arc<EpisodicStore>,
                     scope_state: Arc<ScopeState>| {
        async move {
            let server = Server::new(tool, resource, storage)
                .with_session(active_session, checkpoint_scheduler, episodic, scope_state)
                .with_scope_from_roots(derive_scope_from_roots)
                .with_dispatch_policy(dispatch_policy);
            if with_signal {
                tokio::select! {
                    result = server.run(reader, writer) => result?,
                    _ = shutdown_signal() => {
                        tracing::info!("shutdown signal received");
                    }
                }
            } else {
                server.run(reader, writer).await?;
            }
            Ok::<(), anyhow::Error>(())
        }
    };

    // L1 is per client. Each HTTP session and each daemon connection
    // gets its own working session and checkpoint scheduler, so one
    // agent's turns never appear in another's `mneme://context` and
    // `turns_total` counts one conversation. If the session directory
    // cannot be opened the client still gets served, on the shared boot
    // session (the pre-1.6 behaviour), which it does not own and must
    // not shut down.
    let open_working: OpenWorking = {
        let shared_session = Arc::clone(&active_session);
        let shared_scheduler = Arc::clone(&checkpoint_scheduler);
        Arc::new(move || match working_sessions.open() {
            Ok((session, scheduler)) => (session, scheduler, true),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "could not open a working session for this client; using the shared one"
                );
                (
                    Arc::clone(&shared_session),
                    Arc::clone(&shared_scheduler),
                    false,
                )
            }
        })
    };

    // Builds one fully wired `McpSession` per HTTP `initialize`. Same
    // SEC-001 rule as the daemon's accept loop: a fresh `ScopeState`
    // per session so one agent's `switch_scope` can't leak into
    // another's, with the backing stores shared via Arc.
    //
    // `build_session` takes the working session to wire in: a fresh one
    // per legacy session (owned, closed with it), or the process-wide
    // boot session for the one `McpSession` that every stateless
    // (2026-07-28) request shares.
    type BuildSession =
        dyn Fn(Arc<ActiveSession>, Arc<CheckpointScheduler>, bool) -> McpSession + Send + Sync;
    let build_session: Arc<BuildSession> = {
        let semantic = Arc::clone(&semantic);
        let procedural = Arc::clone(&procedural);
        let episodic = Arc::clone(&episodic);
        let storage = Arc::clone(&storage);
        let cold = cold.clone();
        let consolidation = Arc::clone(&consolidation);
        let orchestrator = Arc::clone(&orchestrator);
        let sessions_dir = sessions_dir.clone();
        let default_scope = default_scope.clone();
        Arc::new(move |session_c, sched_c, owned| {
            let scope_c = ScopeState::new(&default_scope);
            // The orchestrator is a bundle of Arcs; a clone pointed at
            // this session's turns makes `mneme://context` read them.
            let orchestrator_c = Arc::new(
                (*orchestrator)
                    .clone()
                    .with_active_session(Arc::clone(&session_c)),
            );
            let tool = Arc::new(ToolRegistry::defaults_with_schedulers(
                Arc::clone(&semantic),
                Arc::clone(&procedural),
                Arc::clone(&episodic),
                Arc::clone(&storage),
                cold.clone(),
                schema_version,
                Some(Arc::clone(&consolidation)),
                Some(Arc::clone(&sched_c)),
                Arc::clone(&scope_c),
                Some(Arc::clone(&session_c)),
                max_remember_chars,
                secrets_mode,
            ));
            let resource = Arc::new(ResourceRegistry::defaults_with_schedulers(
                Arc::clone(&semantic),
                Arc::clone(&procedural),
                Arc::clone(&episodic),
                Arc::clone(&orchestrator_c),
                cold.clone(),
                schema_version,
                auto_context_budget,
                Some(Arc::clone(&consolidation)),
                Some(Arc::clone(&sched_c)),
                Some(Arc::clone(&session_c)),
                Some(sessions_dir.clone()),
                Some(Arc::clone(&scope_c)),
                Some((Arc::clone(&storage), max_remember_chars)),
            ));
            McpSession::new(tool, resource, Arc::clone(&storage))
                .with_session(
                    Arc::clone(&session_c),
                    Arc::clone(&sched_c),
                    Arc::clone(&episodic),
                    scope_c,
                )
                .with_scope_from_roots(derive_scope_from_roots)
                .with_dispatch_policy(dispatch_policy)
                .with_owned_working_session(owned)
        })
    };
    let http_sessions = crate::mcp::transport::http::Sessions {
        per_session: {
            let build_session = Arc::clone(&build_session);
            let open_working = Arc::clone(&open_working);
            Arc::new(move || {
                let (session_c, sched_c, owned) = open_working();
                build_session(session_c, sched_c, owned)
            })
        },
        stateless: Arc::new(build_session(
            Arc::clone(&active_session),
            Arc::clone(&checkpoint_scheduler),
            false,
        )),
    };

    match mode {
        TransportMode::Stdio => {
            tracing::info!("transport=stdio: reading frames from stdin");
            serve_one(
                Box::new(tokio::io::stdin()),
                Box::new(tokio::io::stdout()),
                true,
                Arc::clone(&tool_registry),
                Arc::clone(&resource_registry),
                Arc::clone(&storage),
                Arc::clone(&active_session),
                Arc::clone(&checkpoint_scheduler),
                Arc::clone(&episodic),
                Arc::clone(&scope_state),
            )
            .await?;
        }
        TransportMode::DaemonAcceptOne => {
            let listener = crate::daemon::bind_listener(&root)
                .await
                .map_err(|e| anyhow::anyhow!("daemon listener bind failed: {e}"))?;
            tracing::info!(
                socket = %listener
                    .path()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
                "transport=daemon-accept-one: listener bound; awaiting first client"
            );
            let (stream, _addr) = listener.as_inner().accept().await?;
            tracing::info!(
                "transport=daemon-accept-one: client accepted; unbinding listener \
                 so the socket file is gone before serving begins"
            );
            drop(listener);
            let (read, write) = stream.into_split();
            serve_one(
                Box::new(read),
                Box::new(write),
                true,
                Arc::clone(&tool_registry),
                Arc::clone(&resource_registry),
                Arc::clone(&storage),
                Arc::clone(&active_session),
                Arc::clone(&checkpoint_scheduler),
                Arc::clone(&episodic),
                Arc::clone(&scope_state),
            )
            .await?;
        }
        TransportMode::DaemonServeMany => {
            let listener = crate::daemon::bind_listener(&root)
                .await
                .map_err(|e| anyhow::anyhow!("daemon listener bind failed: {e}"))?;
            tracing::info!(
                socket = %listener
                    .path()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
                "transport=daemon-serve-many: listener bound; serving until SIGTERM"
            );

            // Track in-flight connection count. Read by the
            // idle-timeout watcher (ADR-0012 D6) below; future
            // commits will also consult it for graceful-drain on
            // SIGTERM.
            let active_clients = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let idle_watcher_counter = Arc::clone(&active_clients);

            // Shutdown broadcast. Each per-connection task clones a
            // `Receiver` and selects its `Server::run()` against
            // `Receiver::changed()`. When the daemon-level
            // `tokio::select!` resolves on `shutdown_signal` (or
            // idle timeout), we `send(true)` and every connected
            // task drops its server (and the socket halves) — the
            // client sees EOF and disconnects, and `wait_for_drain`
            // returns in milliseconds instead of always timing out
            // at `DRAIN_DEADLINE`. Marking the initial `false` as
            // seen on the outer receiver means clones inherit that
            // mark, so `changed()` reliably fires on the `send(true)`.
            let (shutdown_tx, mut shutdown_rx_outer) = tokio::sync::watch::channel(false);
            let _ = shutdown_rx_outer.borrow_and_update();

            // `[http] enabled`: serve Streamable HTTP next to the
            // socket. Bound up front so a taken port fails the boot
            // instead of being logged and forgotten. HTTP sessions are
            // stateless between requests, so the socket's
            // connected-client count can't see them; the idle timeout
            // is therefore off while HTTP is on, or the daemon would
            // exit under an active HTTP agent.
            let mut daemon_idle_timeout_minutes = daemon_idle_timeout_minutes;
            let http_task = match http {
                Some(opts) => {
                    let listener = crate::mcp::transport::http::bind(&opts).await?;
                    if daemon_idle_timeout_minutes != 0 {
                        tracing::info!(
                            "transport=daemon-serve-many: [http] enabled; idle timeout disabled"
                        );
                        daemon_idle_timeout_minutes = 0;
                    }
                    let mut rx = shutdown_rx_outer.clone();
                    Some(tokio::spawn(crate::mcp::transport::http::serve_on(
                        listener,
                        opts,
                        http_sessions,
                        async move {
                            let _ = rx.changed().await;
                        },
                    )))
                }
                None => None,
            };

            // The spawned per-connection tasks need their futures
            // to be `Send` for `tokio::spawn`. The boxed-trait-object
            // pair we use for stdio doesn't satisfy `Sync` (Stdin
            // isn't Sync), so spawning a `Server<Box<dyn _>, Box<dyn _>>`
            // future fails the `Sync`-via-Send-of-`&Server` chain.
            // The Unix socket's owned halves (`OwnedReadHalf` /
            // `OwnedWriteHalf`) are themselves `Send + Sync` — passing
            // them through directly skips the boxing problem and
            // monomorphises a separate `Server` for socket
            // connections.
            let exit_reason: &'static str;
            tokio::select! {
                _ = shutdown_signal() => {
                    exit_reason = "shutdown_signal";
                    tracing::info!(
                        active = active_clients.load(std::sync::atomic::Ordering::Relaxed),
                        "transport=daemon-serve-many: shutdown signal received"
                    );
                }
                _ = idle_timeout_watcher(idle_watcher_counter, daemon_idle_timeout_minutes) => {
                    exit_reason = "idle_timeout";
                    tracing::info!(
                        idle_minutes = daemon_idle_timeout_minutes,
                        "transport=daemon-serve-many: idle timeout reached; shutting down"
                    );
                }
                _ = async {
                    loop {
                        match listener.as_inner().accept().await {
                            Ok((stream, _addr)) => {
                                let (read, write) = stream.into_split();
                                // SEC-001: a fresh `ScopeState` cell per
                                // accepted connection so `switch_scope`
                                // writes from one agent never leak into
                                // another agent's stream. The shared
                                // boot-time `scope_state` (used by the
                                // single-client transports above) is
                                // intentionally NOT cloned in here.
                                let scope_c = ScopeState::new(&default_scope);
                                // L1 is per connection too: its own
                                // working session and scheduler,
                                // closed when the connection ends.
                                let (session_c, sched_c, owned) = open_working();
                                let orchestrator_c = Arc::new(
                                    (*orchestrator)
                                        .clone()
                                        .with_active_session(Arc::clone(&session_c)),
                                );
                                // Per-connection registries bind the
                                // fresh scope cell into every tool that
                                // reads it (`remember`, `pin`,
                                // `record_event`, `switch_scope`,
                                // `stats`) and into the resource layer
                                // (`mneme://stats` reports the agent's
                                // current scope). The backing stores
                                // (semantic / procedural / episodic /
                                // storage / cold) stay shared via
                                // Arc — only the `ScopeState` differs.
                                let tool: Arc<ToolRegistry> =
                                    Arc::new(ToolRegistry::defaults_with_schedulers(
                                        Arc::clone(&semantic),
                                        Arc::clone(&procedural),
                                        Arc::clone(&episodic),
                                        Arc::clone(&storage),
                                        cold.clone(),
                                        schema_version,
                                        Some(Arc::clone(&consolidation)),
                                        Some(Arc::clone(&sched_c)),
                                        Arc::clone(&scope_c),
                                        Some(Arc::clone(&session_c)),
                                        max_remember_chars,
                                        secrets_mode,
                                    ));
                                let resource: Arc<ResourceRegistry> =
                                    Arc::new(ResourceRegistry::defaults_with_schedulers(
                                        Arc::clone(&semantic),
                                        Arc::clone(&procedural),
                                        Arc::clone(&episodic),
                                        Arc::clone(&orchestrator_c),
                                        cold.clone(),
                                        schema_version,
                                        auto_context_budget,
                                        Some(Arc::clone(&consolidation)),
                                        Some(Arc::clone(&sched_c)),
                                        Some(Arc::clone(&session_c)),
                                        Some(sessions_dir.clone()),
                                        Some(Arc::clone(&scope_c)),
                                        Some((Arc::clone(&storage), max_remember_chars)),
                                    ));
                                let storage_c = Arc::clone(&storage);
                                let active_session_c = session_c;
                                let checkpoint_c = Arc::clone(&sched_c);
                                let episodic_c = Arc::clone(&episodic);
                                let counter = Arc::clone(&active_clients);
                                let root_for_auth = Arc::clone(&daemon_root);
                                let mut shutdown_rx = shutdown_rx_outer.clone();
                                tokio::spawn(async move {
                                    // The guard must live for the
                                    // SPAWNED task's lifetime, not the
                                    // accept-arm scope — creating it
                                    // outside the `async move` would
                                    // drop it as soon as `tokio::spawn`
                                    // returns, leaving the counter
                                    // perpetually at zero and breaking
                                    // both `wait_for_drain` and the
                                    // idle-timeout watcher (D6).
                                    let _guard = ConnectionGuard::new(&counter);
                                    // Ends the working session on
                                    // every way out of this task,
                                    // early returns included.
                                    let close_working = || async {
                                        if owned
                                            && let Err(e) = sched_c.shutdown_if_used().await
                                        {
                                            tracing::warn!(
                                                error = %e,
                                                "closing working session: final checkpoint failed"
                                            );
                                        }
                                    };
                                    // ADR-0012 D3: read the token
                                    // from disk PER CONNECTION (not
                                    // a cached snapshot) so
                                    // `mneme auth rotate` takes
                                    // effect for the next handshake
                                    // without restarting the daemon.
                                    let mut write = write;
                                    let auth_token = match crate::daemon::auth::read_token(
                                        &root_for_auth,
                                    ) {
                                        Ok(t) => t,
                                        Err(e) => {
                                            tracing::warn!(
                                                error = %e,
                                                "transport=daemon-serve-many: failed to read auth token; dropping connection"
                                            );
                                            close_working().await;
                                            return;
                                        }
                                    };
                                    // ADR-0012 D3: every connection
                                    // starts with the auth handshake
                                    // before any MCP frame is read.
                                    // `handshake` returns the
                                    // BufReader subsequent reads
                                    // share — we hand it to the
                                    // MCP server so the same
                                    // internal buffer carries
                                    // through.
                                    let buffered_read = match crate::daemon::auth::handshake(
                                        read,
                                        &mut write,
                                        &auth_token,
                                    )
                                    .await
                                    {
                                        Ok(b) => b,
                                        Err(e) => {
                                            tracing::warn!(
                                                error = %e,
                                                "transport=daemon-serve-many: auth handshake rejected; dropping connection"
                                            );
                                            close_working().await;
                                            return;
                                        }
                                    };
                                    let server = Server::new(
                                        tool,
                                        resource,
                                        storage_c,
                                    )
                                    .with_session(
                                        active_session_c,
                                        checkpoint_c,
                                        episodic_c,
                                        scope_c,
                                    )
                                    .with_scope_from_roots(derive_scope_from_roots)
                                    .with_dispatch_policy(dispatch_policy);
                                    // Race the serve loop against the
                                    // daemon-level shutdown broadcast.
                                    // `Server::run` waits on the
                                    // socket between requests; on
                                    // shutdown, dropping
                                    // the future drops the socket
                                    // halves, the client sees EOF, and
                                    // `wait_for_drain` returns
                                    // promptly. `biased` is the right
                                    // preference: a shutdown that
                                    // races with a fresh inbound frame
                                    // should still exit.
                                    tokio::select! {
                                        biased;
                                        _ = shutdown_rx.changed() => {
                                            tracing::info!(
                                                "transport=daemon-serve-many: client task observed daemon shutdown; closing connection"
                                            );
                                        }
                                        result = server.run(buffered_read, write) => {
                                            if let Err(e) = result {
                                                tracing::warn!(
                                                    error = %e,
                                                    "client serve loop ended with error"
                                                );
                                            }
                                        }
                                    }
                                    // The connection is over: flush
                                    // this client's turns (if it had
                                    // any) and stop its scheduler.
                                    close_working().await;
                                    // guard drops here → counter -= 1
                                });
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, "accept error; continuing");
                            }
                        }
                    }
                    // Unreachable, but the future has to type-check.
                    #[allow(unreachable_code)]
                    Ok::<(), anyhow::Error>(())
                } => {
                    // The accept-loop arm should never resolve;
                    // surface that as an error so a future change
                    // that accidentally makes it return doesn't
                    // exit silently.
                    exit_reason = "accept_loop_returned_unexpectedly";
                    tracing::error!(
                        "transport=daemon-serve-many: accept loop returned unexpectedly"
                    );
                }
            }

            // Graceful drain: stop accepting (the listener is moved
            // into the select arm and dropped here, so subsequent
            // connect attempts will see ECONNREFUSED), broadcast the
            // shutdown signal to active per-connection tasks so they
            // drop their socket halves (client sees EOF, exits its
            // serve loop, decrements the counter), then poll for the
            // counter to reach zero. `DRAIN_DEADLINE` is a safety cap
            // for tasks that are mid-disk-write and don't observe the
            // broadcast immediately.
            let _ = shutdown_tx.send(true);
            tracing::info!(
                exit_reason,
                active = active_clients.load(std::sync::atomic::Ordering::Relaxed),
                "transport=daemon-serve-many: entering graceful drain"
            );
            wait_for_drain(Arc::clone(&active_clients)).await;
            if let Some(task) = http_task {
                match task.await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => tracing::warn!(error = %e, "HTTP listener ended with error"),
                    Err(e) => tracing::warn!(error = %e, "HTTP listener task panicked"),
                }
            }
        }
        TransportMode::Http { .. } => {
            let opts = http.ok_or_else(|| anyhow::anyhow!("HTTP options were not resolved"))?;
            crate::mcp::transport::http::serve(opts, http_sessions, shutdown_signal()).await?;
        }
    }

    // ADR-0009 — emit `session_end` after the run loop returns, before
    // the storage drop unwinds. Same best-effort contract as
    // `session_start`. `clean_shutdown=true` here because we exited
    // via the loop or the shutdown signal — kill -9 wouldn't reach
    // this branch.
    let session_end_payload = serde_json::json!({
        "session_id": session_id,
        "ended_at": chrono::Utc::now().to_rfc3339(),
        "clean_shutdown": true,
        "turns_total": active_session.turns_total(),
        "checkpoints_total": active_session.checkpoints_total(),
    });
    if let Err(e) = episodic
        .record_json("session_end", &scope_state.current(), &session_end_payload)
        .await
    {
        tracing::warn!(error = %e, "failed to record session_end event");
    } else if let Err(e) = clear_session_marker(storage.as_ref()).await {
        tracing::warn!(error = %e, "failed to clear the open-session marker");
    }

    tracing::info!("mneme MCP server stopped");
    Ok(())
}

/// Build the embedder per spec §10.3, honouring the
/// [`EMBEDDER_OVERRIDE_ENV`] escape hatch.
///
/// Production path: read `config.embeddings.model`, hand it to
/// [`embed::load_from_config`] which will download the model into
/// `<root>/models/` on first call. If the user hasn't run `mneme init`
/// and is offline, this is where they'll see the failure. The error
/// message points at `mneme init` so the fix is obvious.
///
/// Test/offline path: when `MNEME_EMBEDDER=stub` is set, swap in
/// [`crate::embed::stub::StubEmbedder`]. The boot log has a `WARN`
/// line so this isn't accidentally left on in production.
fn build_embedder(config: &Config, root: &std::path::Path) -> Result<Arc<dyn Embedder>> {
    if matches!(std::env::var(EMBEDDER_OVERRIDE_ENV).as_deref(), Ok("stub")) {
        tracing::warn!(
            "{EMBEDDER_OVERRIDE_ENV}=stub: using deterministic stub embedder; \
             stored vectors will not be portable to real models"
        );
        return Ok(Arc::new(crate::embed::stub::StubEmbedder::new()));
    }
    let cache = root.join("models");
    embed::load_from_config(&config.embeddings.model, &cache).map_err(|e| {
        MnemeError::Embedding(format!(
            "failed to load embedder `{}`: {e}. Try `mneme init` first to download model weights.",
            config.embeddings.model
        ))
    })
}

/// Identifying name for the active embedder. Stored in the embedder
/// sidecar so we can detect "user swapped models" between boots.
/// `MNEME_EMBEDDER=stub` overrides the config-named model, so the name
/// has to come from the same control flow as `build_embedder`.
fn active_embedder_model_name(config: &Config) -> String {
    if matches!(std::env::var(EMBEDDER_OVERRIDE_ENV).as_deref(), Ok("stub")) {
        "stub".to_owned()
    } else {
        config.embeddings.model.clone()
    }
}

/// Idle-timeout watcher for `DaemonServeMany` (ADR-0012 D6).
///
/// Polls `active_clients` every [`IDLE_POLL_INTERVAL`]; tracks the
/// most recent moment the count was non-zero. When the count has
/// been zero for at least `idle_timeout_minutes`, the future
/// resolves — the caller wires this into a `tokio::select!` arm
/// next to `shutdown_signal()`. `idle_timeout_minutes == 0` disables
/// the timeout (the future pends forever) per the config knob's
/// documented "0 = never" semantics.
///
/// Counted from "last client disconnected", not "last request
/// seen": a long HNSW snapshot that blocks requests but not
/// connections doesn't accidentally trigger shutdown.
async fn idle_timeout_watcher(
    active_clients: Arc<std::sync::atomic::AtomicUsize>,
    idle_timeout_minutes: u64,
) {
    if idle_timeout_minutes == 0 {
        std::future::pending::<()>().await;
        return;
    }
    let timeout = std::time::Duration::from_secs(idle_timeout_minutes * 60);
    // First measurement: assume the daemon was just-spawned with no
    // clients, so the idle clock starts now.
    let mut last_nonzero = tokio::time::Instant::now();
    loop {
        tokio::time::sleep(IDLE_POLL_INTERVAL).await;
        if active_clients.load(std::sync::atomic::Ordering::Relaxed) > 0 {
            last_nonzero = tokio::time::Instant::now();
        } else if last_nonzero.elapsed() >= timeout {
            return;
        }
    }
}

/// How often `idle_timeout_watcher` checks the client counter.
/// 30 s gives ≤ 30 s overshoot on the configured timeout — fine for
/// the default 30-minute idle and frugal on syscalls.
const IDLE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Maximum time `wait_for_drain` will wait for active connections to
/// finish before letting the runtime tear them down. 30 s is long
/// enough for typical MCP exchanges to complete, short enough that a
/// stuck client doesn't wedge a daemon shutdown for minutes.
const DRAIN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// How often `wait_for_drain` polls the counter while draining.
/// 100 ms is responsive enough that a normal client closing within a
/// second is barely waited on; rare enough that a stuck-but-large
/// drain isn't a tight CPU loop.
const DRAIN_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

/// Wait for the active-client counter to reach zero, capped by
/// [`DRAIN_DEADLINE`]. Logs `info` on clean drain, `warn` on
/// timeout. Used by `DaemonServeMany` after the accept loop exits
/// (SIGTERM or idle timeout) to give in-flight MCP exchanges a
/// chance to complete before the runtime aborts their tasks.
async fn wait_for_drain(active_clients: Arc<std::sync::atomic::AtomicUsize>) {
    let initial = active_clients.load(std::sync::atomic::Ordering::Relaxed);
    if initial == 0 {
        return;
    }
    tracing::info!(active = initial, "draining active clients before exit");
    let start = tokio::time::Instant::now();
    loop {
        let now = active_clients.load(std::sync::atomic::Ordering::Relaxed);
        if now == 0 {
            tracing::info!(
                drained_count = initial,
                elapsed_ms = start.elapsed().as_millis() as u64,
                "all clients drained cleanly"
            );
            return;
        }
        if start.elapsed() >= DRAIN_DEADLINE {
            tracing::warn!(
                active = now,
                deadline_s = DRAIN_DEADLINE.as_secs(),
                "drain deadline reached; remaining clients will abort with the runtime"
            );
            return;
        }
        tokio::time::sleep(DRAIN_POLL_INTERVAL).await;
    }
}

async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut sigterm = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("failed to install SIGTERM handler: {e}");
            std::future::pending::<()>().await;
            return;
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = sigterm.recv() => {}
    }
}

/// Write the `session_end` the previous process never wrote.
///
/// O(1): one `get` of the [`OPEN_SESSION_KEY`] marker, which each
/// process puts next to its `session_start` and deletes after its clean
/// `session_end`. A marker found at boot means that process died
/// (kill -9, crash, power loss), so an unclean `session_end` is
/// recorded in the marker's scope and the repaired session id is
/// returned. The marker is left in place; [`mark_session_open`]
/// overwrites it with the new session. `None` when there is no marker.
///
/// The first boot after an upgrade has no marker and so repairs
/// nothing: a session left open by the pre-marker version stays open.
pub(crate) async fn close_unclosed_session(
    storage: &dyn Storage,
    episodic: &EpisodicStore,
    detected_by: &str,
) -> anyhow::Result<Option<String>> {
    let Some(raw) = storage.get(OPEN_SESSION_KEY).await? else {
        return Ok(None);
    };
    let marker: serde_json::Value = serde_json::from_slice(&raw)?;
    let (Some(sid), Some(scope)) = (
        marker.get("session_id").and_then(|v| v.as_str()),
        marker.get("scope").and_then(|v| v.as_str()),
    ) else {
        anyhow::bail!("malformed open-session marker");
    };
    let payload = serde_json::json!({
        "session_id": sid,
        "clean_shutdown": false,
        "reason": "unclean_exit",
        "detected_at": chrono::Utc::now().to_rfc3339(),
        "detected_by": detected_by,
    });
    episodic.record_json("session_end", scope, &payload).await?;
    Ok(Some(sid.to_owned()))
}

/// Record this process's open session in the [`OPEN_SESSION_KEY`] marker.
pub(crate) async fn mark_session_open(
    storage: &dyn Storage,
    session_id: &str,
    scope: &str,
    started_at: &str,
) -> anyhow::Result<()> {
    let marker = serde_json::json!({
        "session_id": session_id,
        "scope": scope,
        "started_at": started_at,
    });
    storage
        .put(OPEN_SESSION_KEY, &serde_json::to_vec(&marker)?)
        .await?;
    Ok(())
}

/// Drop the marker after a clean `session_end`.
pub(crate) async fn clear_session_marker(storage: &dyn Storage) -> anyhow::Result<()> {
    Ok(storage.delete(OPEN_SESSION_KEY).await?)
}

#[cfg(test)]
mod http_option_tests {
    use super::*;
    use crate::config::HttpConfig;
    use crate::mcp::transport::http::TokenSource;
    use std::collections::HashMap;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn defaults_bind_loopback_and_use_the_daemon_token_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let o =
            resolve_http_options(&HttpConfig::default(), tmp.path(), None, env_of(&[])).unwrap();
        assert_eq!(o.bind.to_string(), "127.0.0.1:7878");
        match o.token {
            TokenSource::File(p) => {
                assert_eq!(p, crate::daemon::auth::token_path(tmp.path()));
                assert!(p.exists(), "token file must be generated");
            }
            other => panic!("expected file token, got {other:?}"),
        }
        assert!(o.allowed_origins.is_empty());
        assert_eq!(o.max_sessions, 256);
        assert_eq!(
            o.session_idle_ttl,
            std::time::Duration::from_secs(1440 * 60)
        );
    }

    #[test]
    fn flag_beats_env_beats_config_for_bind() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cfg = HttpConfig {
            bind: "127.0.0.1:1111".into(),
            ..HttpConfig::default()
        };
        let env = env_of(&[(HTTP_BIND_ENV, "0.0.0.0:2222")]);
        let o = resolve_http_options(&cfg, tmp.path(), None, &env).unwrap();
        assert_eq!(o.bind.to_string(), "0.0.0.0:2222");
        let o = resolve_http_options(&cfg, tmp.path(), Some("0.0.0.0:3333"), &env).unwrap();
        assert_eq!(o.bind.to_string(), "0.0.0.0:3333");
        let o = resolve_http_options(&cfg, tmp.path(), None, env_of(&[])).unwrap();
        assert_eq!(o.bind.to_string(), "127.0.0.1:1111");
    }

    #[test]
    fn token_precedence_env_value_then_env_file_then_config_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cfg = HttpConfig {
            token_file: "/cfg/token".into(),
            ..HttpConfig::default()
        };
        let o = resolve_http_options(
            &cfg,
            tmp.path(),
            None,
            env_of(&[
                (HTTP_TOKEN_ENV, "s3cret"),
                (HTTP_TOKEN_FILE_ENV, "/env/token"),
            ]),
        )
        .unwrap();
        assert!(matches!(o.token, TokenSource::Static(ref t) if t == "s3cret"));

        let o = resolve_http_options(
            &cfg,
            tmp.path(),
            None,
            env_of(&[(HTTP_TOKEN_FILE_ENV, "/env/token")]),
        )
        .unwrap();
        assert!(matches!(o.token, TokenSource::File(ref p) if p.as_os_str() == "/env/token"));

        let o = resolve_http_options(&cfg, tmp.path(), None, env_of(&[])).unwrap();
        assert!(matches!(o.token, TokenSource::File(ref p) if p.as_os_str() == "/cfg/token"));
    }

    #[test]
    fn blank_env_values_are_ignored() {
        let tmp = tempfile::TempDir::new().unwrap();
        let o = resolve_http_options(
            &HttpConfig::default(),
            tmp.path(),
            None,
            env_of(&[(HTTP_TOKEN_ENV, "  "), (HTTP_BIND_ENV, "")]),
        )
        .unwrap();
        assert_eq!(o.bind.to_string(), "127.0.0.1:7878");
        assert!(matches!(o.token, TokenSource::File(_)));
    }

    #[test]
    fn allowed_origins_env_is_comma_separated() {
        let tmp = tempfile::TempDir::new().unwrap();
        let o = resolve_http_options(
            &HttpConfig::default(),
            tmp.path(),
            None,
            env_of(&[(HTTP_ALLOWED_ORIGINS_ENV, "http://a, http://b ,")]),
        )
        .unwrap();
        assert_eq!(o.allowed_origins, vec!["http://a", "http://b"]);
    }

    #[test]
    fn invalid_bind_is_a_config_error() {
        let tmp = tempfile::TempDir::new().unwrap();
        let err = resolve_http_options(
            &HttpConfig::default(),
            tmp.path(),
            Some("mneme:7878"),
            env_of(&[]),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("invalid HTTP bind address"),
            "{err}"
        );
    }
}

// The daemon's idle-timeout watcher and graceful-drain helpers.
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// `idle_timeout_minutes == 0` is the documented "never auto-
    /// shutdown" sentinel — the future must pend forever so the
    /// `tokio::select!` arm never fires.
    #[tokio::test(start_paused = true)]
    async fn watcher_with_zero_timeout_pends_forever() {
        let counter = Arc::new(AtomicUsize::new(0));
        let watcher = idle_timeout_watcher(counter, 0);
        let result = tokio::time::timeout(std::time::Duration::from_secs(86_400), watcher).await;
        assert!(result.is_err(), "watcher with timeout=0 must never resolve");
    }

    /// With a non-zero timeout and a counter that stays at zero
    /// for the full duration, the watcher resolves shortly after
    /// the timeout elapses (within one poll interval of slack).
    #[tokio::test(start_paused = true)]
    async fn watcher_resolves_when_idle_for_timeout() {
        let counter = Arc::new(AtomicUsize::new(0));
        // 1 minute timeout — the test-clock advances instantly.
        let watcher = idle_timeout_watcher(Arc::clone(&counter), 1);
        let bound = IDLE_POLL_INTERVAL + std::time::Duration::from_secs(60 + 5);
        tokio::time::timeout(bound, watcher)
            .await
            .expect("watcher resolved within timeout + one poll");
    }

    /// A non-zero counter keeps resetting the idle clock — the
    /// watcher must NOT resolve while clients are connected, even
    /// across many timeout-worth of paused time.
    #[tokio::test(start_paused = true)]
    async fn watcher_does_not_resolve_while_clients_connected() {
        let counter = Arc::new(AtomicUsize::new(1));
        let watcher = idle_timeout_watcher(Arc::clone(&counter), 1);
        // Advance way past 10 minute-equivalents of paused time.
        let result = tokio::time::timeout(std::time::Duration::from_secs(10 * 60), watcher).await;
        assert!(
            result.is_err(),
            "watcher must NOT resolve while a client is connected"
        );
    }

    /// Already-drained counter (count == 0 at entry) returns
    /// immediately — no syscalls, no log noise. The fast path
    /// matters because most graceful-shutdown calls happen with
    /// no clients connected (idle daemon receives SIGTERM).
    #[tokio::test(start_paused = true)]
    async fn drain_returns_immediately_when_empty() {
        let counter = Arc::new(AtomicUsize::new(0));
        let start = tokio::time::Instant::now();
        wait_for_drain(counter).await;
        assert!(
            start.elapsed() < std::time::Duration::from_millis(50),
            "empty drain must be near-instant, took {:?}",
            start.elapsed()
        );
    }

    /// Counter that ticks down to zero before the deadline returns
    /// cleanly. Drives the counter externally to mimic spawned
    /// connection tasks finishing their work.
    #[tokio::test(start_paused = true)]
    async fn drain_returns_when_clients_finish_before_deadline() {
        let counter = Arc::new(AtomicUsize::new(3));
        let drain_counter = Arc::clone(&counter);

        let driver = async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            counter.fetch_sub(1, Ordering::Relaxed);
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            counter.fetch_sub(1, Ordering::Relaxed);
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            counter.fetch_sub(1, Ordering::Relaxed);
        };

        // Tokio paused-clock advances both the driver's sleeps and
        // the drain's poll interval simultaneously.
        tokio::join!(wait_for_drain(drain_counter), driver);
    }

    /// Counter that never reaches zero: drain should bail at the
    /// `DRAIN_DEADLINE` bound rather than wait forever. The bounded
    /// timeout is the load-bearing safety: a stuck client must not
    /// wedge daemon shutdown.
    #[tokio::test(start_paused = true)]
    async fn drain_bails_at_deadline_on_stuck_clients() {
        let counter = Arc::new(AtomicUsize::new(2));
        let start = tokio::time::Instant::now();
        wait_for_drain(Arc::clone(&counter)).await;
        let elapsed = start.elapsed();
        // Should take at least DRAIN_DEADLINE (counter never moves)
        // but not significantly more.
        assert!(
            elapsed >= DRAIN_DEADLINE,
            "drain must hit deadline, only waited {elapsed:?}"
        );
        assert!(
            elapsed < DRAIN_DEADLINE + std::time::Duration::from_millis(500),
            "drain ran past deadline + slack, took {elapsed:?}"
        );
        // Counter is still at the original 2 (we don't touch it
        // from the drain) — the spawned tasks abort with the
        // runtime when async_main returns.
        assert_eq!(counter.load(Ordering::Relaxed), 2);
    }

    /// Counter goes 1 → 0 → 1 mid-window resets the idle clock —
    /// the watcher should not resolve based on the earlier zero
    /// observation. Only a continuous full-timeout zero stretch
    /// triggers shutdown.
    #[tokio::test(start_paused = true)]
    async fn watcher_resets_clock_on_reconnect() {
        let counter = Arc::new(AtomicUsize::new(1));
        let watcher_counter = Arc::clone(&counter);
        let watcher = idle_timeout_watcher(watcher_counter, 1);

        let driver = async move {
            // Idle for 30 s — not enough to fire.
            counter.store(0, Ordering::Relaxed);
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            // Client reconnects — the watcher's poll on next tick
            // sees > 0 and resets last_nonzero.
            counter.store(1, Ordering::Relaxed);
            tokio::time::sleep(std::time::Duration::from_secs(45)).await;
            // 75 s elapsed total but the idle stretch was only 30 s
            // before the reconnect. Watcher should still be pending.
            counter.store(0, Ordering::Relaxed);
            // Let the new idle stretch run the full 1-minute
            // timeout; the watcher should resolve here.
            tokio::time::sleep(IDLE_POLL_INTERVAL + std::time::Duration::from_secs(60 + 5)).await;
        };

        tokio::select! {
            _ = watcher => {
                // Driver may have exited or still be running; either
                // is fine. Assertion is that the watcher resolved
                // ONLY after the second idle stretch.
            }
            _ = driver => {
                panic!("driver finished without watcher firing; \
                        idle clock didn't reset on reconnect");
            }
        }
    }
}

#[cfg(test)]
mod session_bracket_tests {
    use super::*;
    use crate::memory::episodic::{RecentFilters, WarmRead};
    use crate::storage::memory_impl::MemoryStorage;

    fn fixture() -> (Arc<dyn Storage>, EpisodicStore) {
        let storage: Arc<dyn Storage> = MemoryStorage::new();
        let store = EpisodicStore::new(Arc::clone(&storage));
        (storage, store)
    }

    async fn ends(store: &EpisodicStore) -> Vec<crate::memory::episodic::EpisodicEvent> {
        store
            .recall_recent(
                &RecentFilters {
                    kind: Some("session_end".into()),
                    warm: WarmRead::Always,
                    ..Default::default()
                },
                100,
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn marker_present_is_closed_in_its_scope() {
        let (st, s) = fixture();
        mark_session_open(st.as_ref(), "a", "proj", "t0")
            .await
            .unwrap();
        let closed = close_unclosed_session(st.as_ref(), &s, "boot")
            .await
            .unwrap();
        assert_eq!(closed.as_deref(), Some("a"));
        let e = ends(&s).await;
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].scope, "proj");
        let v: serde_json::Value = serde_json::from_str(&e[0].payload).unwrap();
        assert_eq!(v["session_id"], "a");
        assert_eq!(v["clean_shutdown"], false);
        assert_eq!(v["reason"], "unclean_exit");
        assert_eq!(v["detected_by"], "boot");
        assert!(v.get("ended_at").is_none());
        assert!(v["detected_at"].is_string());
    }

    #[tokio::test]
    async fn no_marker_is_a_no_op() {
        let (st, s) = fixture();
        assert_eq!(
            close_unclosed_session(st.as_ref(), &s, "boot")
                .await
                .unwrap(),
            None
        );
        assert!(ends(&s).await.is_empty());
    }

    #[tokio::test]
    async fn boot_after_clean_shutdown_is_a_no_op() {
        let (st, s) = fixture();
        mark_session_open(st.as_ref(), "a", "p", "t0")
            .await
            .unwrap();
        clear_session_marker(st.as_ref()).await.unwrap();
        assert_eq!(
            close_unclosed_session(st.as_ref(), &s, "boot")
                .await
                .unwrap(),
            None
        );
        assert!(ends(&s).await.is_empty());
    }

    #[tokio::test]
    async fn two_crashes_in_a_row_are_each_closed() {
        let (st, s) = fixture();
        // Boot 1 crashes.
        mark_session_open(st.as_ref(), "one", "p", "t1")
            .await
            .unwrap();
        // Boot 2 repairs it, opens its own session, then crashes too.
        let c = close_unclosed_session(st.as_ref(), &s, "boot")
            .await
            .unwrap();
        assert_eq!(c.as_deref(), Some("one"));
        mark_session_open(st.as_ref(), "two", "q", "t2")
            .await
            .unwrap();
        // Boot 3 repairs the second.
        let c = close_unclosed_session(st.as_ref(), &s, "boot")
            .await
            .unwrap();
        assert_eq!(c.as_deref(), Some("two"));
        let e = ends(&s).await;
        assert_eq!(e.len(), 2);
        assert!(e.iter().any(|x| x.scope == "p"));
        assert!(e.iter().any(|x| x.scope == "q"));
    }
}
