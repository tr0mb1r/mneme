use std::path::PathBuf;

use crate::Result;
use clap::{Parser, Subcommand};

pub mod auth;
pub mod backup;
pub mod client;
pub mod daemon;
pub mod demo;
pub mod encrypt;
pub mod eval;
pub mod export;
pub mod init;
pub mod inspect;
pub mod restore;
pub mod run;
pub mod stats;
pub mod stop;

#[derive(Parser, Debug)]
#[command(
    name = "mneme",
    version,
    about = "Persistent memory tool for AI agents"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum AuthCommand {
    /// Generate a fresh auth token at `~/.mneme/run/auth.token`,
    /// atomically replacing any existing token. Agents that
    /// reference the file by path keep working; existing daemon
    /// connections stay valid until they re-handshake.
    Rotate,
    /// Print the auth-token path. Useful for agent config
    /// snippets that want to embed the path string.
    ShowPath,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Scaffold `~/.mneme/`, or install mneme into a specific
    /// agent (`claude-code`, `claude-desktop`, `cursor`, `opencode`,
    /// and `hermes` are fully wired today; the remaining Tier-1
    /// agents land per release-planning §4.7 B.M3-M4).
    Init {
        /// Target agent. Omit for v1.0 scaffold-only behaviour
        /// (writes ~/.mneme/, schema migration, default config).
        #[arg(value_enum)]
        agent: Option<crate::init::agents::Agent>,
        /// Re-run the install: same effect as a plain install (per
        /// §4.6 the install is the upgrade). mneme-owned files are
        /// rewritten; for hermes, local flags and the timeout on the
        /// hook command in config.yaml are kept (see --keep-command
        /// and --keep-wrapper).
        #[arg(long, conflicts_with_all = ["uninstall", "show"])]
        upgrade: bool,
        /// Reverse the install: remove every artifact mneme created.
        /// Idempotent — safe to re-run.
        #[arg(long, conflicts_with_all = ["upgrade", "show"])]
        uninstall: bool,
        /// Print the install plan to stdout without writing
        /// anything. Useful for "what would `mneme init <agent>`
        /// do?" before committing.
        #[arg(long, conflicts_with_all = ["upgrade", "uninstall"])]
        show: bool,
        /// hermes only: connect to a remote mneme over Streamable HTTP
        /// instead of spawning `mneme client`, e.g.
        /// `http://mneme:7878/mcp` when both run in one Compose network.
        #[arg(long, value_name = "URL")]
        url: Option<String>,
        /// hermes only, with --url: environment variable Hermes reads
        /// the bearer token from (default `MNEME_HTTP_TOKEN`). The
        /// config references it as `${VAR}`; the value is never written.
        #[arg(long, value_name = "VAR", requires = "url")]
        token_env: Option<String>,
        /// hermes only: Hermes' home directory. Defaults to
        /// `$HERMES_HOME`, then `~/.hermes`. Point it at the host
        /// directory mounted as the container's `/opt/data`.
        #[arg(long, value_name = "DIR")]
        hermes_home: Option<PathBuf>,
        /// hermes only: don't install the context-reload hook (a
        /// `pre_llm_call` shell hook that re-injects pinned rules and
        /// recent state at session start and after context compression).
        #[arg(long)]
        no_hook: bool,
        /// hermes only: JSON file mapping thread ids to scopes. The
        /// hook then loads each conversation's own scope plus `global`
        /// instead of everything. Give the path as the hook sees it
        /// (inside the container, e.g. `/opt/data/threads.json`); the
        /// file need not exist yet. Needs a mneme 1.6 server.
        #[arg(long, value_name = "FILE", conflicts_with = "no_hook")]
        scope_map: Option<PathBuf>,
        /// hermes only: keep an existing hook command's value exactly as it
        /// is on install/upgrade (comments on that line may be dropped and
        /// the value may be re-quoted; the script and its approval are
        /// still refreshed).
        #[arg(long)]
        keep_command: bool,
        /// hermes only: keep a wrapper command found before the hook script on install/upgrade, and approve it.
        #[arg(long)]
        keep_wrapper: bool,
    },
    /// Start the MCP server (stdio). Right pick when the host
    /// (Claude Desktop, Cursor, etc.) spawns mneme directly as a
    /// subprocess with no shared daemon. For multi-session sharing,
    /// use `mneme daemon` + `mneme client` instead.
    Run,
    /// Start the v1.1 daemon (ADR-0012). Binds
    /// `~/.mneme/run/mneme.sock`, accepts many concurrent client
    /// connections (each gated by the `MNEME-AUTH:` handshake against
    /// `~/.mneme/run/auth.token`), serves them through the same
    /// in-process MCP `Server`. Storage writes serialise through
    /// the existing single-writer seam (D8). Auto-shuts-down after
    /// `[daemon].idle_timeout_minutes`. Pair with `mneme client`
    /// in each agent's MCP config so multiple agents share one daemon.
    ///
    /// By default the daemon **self-detaches** from the controlling
    /// terminal (ADR-0012 D9): the parent process spawns a detached
    /// child, prints the child PID, and exits 0 — the shell prompt
    /// returns immediately and Ctrl-C / shell exit do not kill the
    /// daemon. Pass `--foreground` to keep the daemon attached for
    /// systemd/launchd unit files (which manage their own lifecycle)
    /// and for debugging.
    Daemon {
        /// Run the daemon in the foreground, attached to the
        /// controlling terminal. Skips the self-detach step. Use
        /// when running under a service manager (systemd, launchd)
        /// that expects the process to stay in the foreground, or
        /// when debugging.
        #[arg(long)]
        foreground: bool,
    },
    /// Serve MCP over Streamable HTTP (`POST /mcp`) in the foreground.
    /// The pick for containers: run mneme as its own service and point
    /// agents in other containers at `http://<host>:7878/mcp`. Every
    /// request must carry `Authorization: Bearer <token>`; the token
    /// comes from `$MNEME_HTTP_TOKEN`, `$MNEME_HTTP_TOKEN_FILE`,
    /// `[http] token_file`, or `~/.mneme/run/auth.token`. `GET /healthz`
    /// is an unauthenticated liveness probe. Takes the same lockfile as
    /// `run` / `daemon`; to serve HTTP and the Unix socket from one
    /// process, set `[http] enabled = true` and use `mneme daemon`.
    Serve {
        /// `host:port` to listen on. Overrides `$MNEME_HTTP_BIND` and
        /// `[http] bind` (default `127.0.0.1:7878`). Use `0.0.0.0:7878`
        /// inside a container.
        #[arg(long)]
        bind: Option<String>,
    },
    /// Stdio↔unix-socket bridge to a running `mneme daemon`. Spawned
    /// by MCP hosts as their per-session subprocess; reads the auth
    /// token from `~/.mneme/run/auth.token`, presents it to the
    /// daemon, then byte-pipes stdin↔socket and socket↔stdout. The
    /// agent sees a normal stdio MCP server; the daemon sees a
    /// normal authenticated client. Token never lands in any agent
    /// config file (Invariant 3).
    Client,
    /// Show memory health and size
    Stats,
    /// Inspect a memory by id or query
    Inspect {
        /// Memory id (ULID)
        id: Option<String>,
        /// Or a search query
        #[arg(long)]
        query: Option<String>,
    },
    /// Measure recall and auto-context quality against a questions
    /// file with known answers. Read-only: it calls `recall` and reads
    /// `mneme://context`, and fails if the store changed during the
    /// run. Writes `metrics-<tag>.json` and `summary-<tag>.md`.
    Eval(eval::EvalArgs),
    /// Export memories for backup
    Export {
        #[arg(long)]
        scope: Option<String>,
        #[arg(long, default_value = "json")]
        format: String,
        /// Also dump episodic events from the cold archive
        #[arg(long)]
        include_cold: bool,
    },
    /// Stop a running mneme instance
    Stop,
    /// Tar+gzip the data directory to a single file
    Backup {
        /// Output path for the .tar.gz archive
        output: PathBuf,
        /// Include the model cache (~1-2 GB depending on the model)
        #[arg(long)]
        include_models: bool,
    },
    /// Print a 4-pattern walkthrough of the v1.1 memory surface
    /// (remember/recall, record_event, pin, mneme://context).
    /// Pure text — pair it with a real Claude Code session to
    /// see the patterns work end-to-end. Complements
    /// `mneme init claude-code`'s post-install prompt.
    Demo,
    /// Daemon auth-token administration (ADR-0012 D3/D4).
    /// `mneme auth rotate` regenerates the token at
    /// `~/.mneme/run/auth.token` (atomic; existing connections
    /// stay valid, the new token fires at next handshake).
    /// `mneme auth show-path` prints the path agents reference.
    Auth {
        #[command(subcommand)]
        command: AuthCommand,
    },
    /// Restore a `mneme backup`-produced archive into the data directory
    Restore {
        /// Path to the .tar.gz archive
        input: PathBuf,
        /// Overwrite an already-populated data directory
        #[arg(long)]
        force: bool,
    },
    /// Initialise encryption at rest (ADR-0013).
    ///
    /// Generates a fresh 12-word BIP39 recovery phrase, derives the
    /// KEK, wraps a random DEK in `~/.mneme/keystore.json`, and
    /// stashes the KEK in the OS keyring. The recovery phrase is
    /// shown ONCE — write it down. Refuses while a `mneme run` /
    /// `mneme daemon` instance holds the lockfile.
    Encrypt {
        /// Replace an existing keystore.json. You must already have
        /// the current recovery phrase (otherwise existing encrypted
        /// records become unrecoverable).
        #[arg(long)]
        force_reinit: bool,
        /// Skip the 3-of-12 verification challenge. The keystore is
        /// marked `mnemonic_verified=false`; useful for scripted /
        /// CI installs where you'll never need to recover. NOT
        /// recommended for personal installs.
        #[arg(long)]
        no_verify: bool,
    },
    /// Recover access on a fresh machine (cleared keyring, new
    /// laptop, restored backup): re-derive the KEK from the recovery
    /// phrase and write it to the OS keyring. Verifies that the
    /// phrase actually unwraps the existing keystore before
    /// stashing.
    Recover {
        /// The 12 BIP39 words, space-separated.
        #[arg(long)]
        mnemonic: String,
    },
    /// Rotate the recovery phrase: generates a new mnemonic + KEK
    /// and re-wraps the existing DEK. No on-disk data has to be
    /// rewritten (O(1)).
    Rekey {
        /// Skip the verification challenge for the new phrase.
        #[arg(long)]
        no_verify: bool,
    },
    /// Remove the keystore and clear the OS-keyring entry. Records
    /// encrypted under the now-deleted KEK become unrecoverable.
    /// Gated behind an explicit flag.
    Decrypt {
        #[arg(long = "yes-i-really-mean-it")]
        force: bool,
    },
}

pub fn dispatch(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Init {
            agent,
            upgrade,
            uninstall,
            show,
            url,
            token_env,
            hermes_home,
            no_hook,
            scope_map,
            keep_command,
            keep_wrapper,
        } => init::execute(
            agent,
            upgrade,
            uninstall,
            show,
            crate::init::agents::InstallOptions {
                url,
                token_env,
                agent_home: hermes_home,
                no_hook,
                scope_map,
                keep_command,
                keep_wrapper,
            },
        ),
        Command::Run => run::execute(),
        Command::Daemon { foreground } => daemon::execute(foreground),
        Command::Serve { bind } => run::execute_with_mode(run::TransportMode::Http { bind }),
        Command::Client => client::execute(),
        Command::Stats => stats::execute(),
        Command::Inspect { id, query } => inspect::execute(id, query),
        Command::Eval(args) => eval::execute(args),
        Command::Export {
            scope,
            format,
            include_cold,
        } => export::execute(scope, format, include_cold),
        Command::Stop => stop::execute(),
        Command::Backup {
            output,
            include_models,
        } => backup::execute(output, include_models),
        Command::Demo => demo::execute(),
        Command::Auth { command } => match command {
            AuthCommand::Rotate => auth::rotate(),
            AuthCommand::ShowPath => auth::show_path(),
        },
        Command::Restore { input, force } => restore::execute(input, force),
        Command::Encrypt {
            force_reinit,
            no_verify,
        } => encrypt::run_encrypt(force_reinit, no_verify),
        Command::Recover { mnemonic } => encrypt::run_recover(&mnemonic),
        Command::Rekey { no_verify } => encrypt::run_rekey(no_verify),
        Command::Decrypt { force } => encrypt::run_decrypt(force),
    }
}
