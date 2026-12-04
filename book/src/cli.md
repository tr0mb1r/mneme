# CLI surface

`mneme` ships a single binary. This page is the canonical inventory of
its subcommands.

The MCP server runs under either `mneme daemon` (v1.1 long-lived
process; default after `mneme init claude-code`) or `mneme run`
(single-host fallback). Agents connect via `mneme client`, a thin
stdio↔socket bridge — that's the subcommand listed in
`mcpServers.<name>.args` for the v1.1 default flow. Every other
subcommand is operational glue — scaffolding, diagnostics, dump,
stop, archive. The agent-facing surface lives in
[MCP surface](./mcp-surface.md); nothing on this page is reachable
through MCP.

Default data directory is `~/.mneme/` (override with `MNEME_DATA_DIR` —
see [Configuration](./configuration.md#environment-overrides)).

## MCP server modes: `daemon`, `run`, `serve`

mneme ships **three MCP server entry points**, plus a thin per-agent
bridge. Pick the one that matches your install shape; all serve the
same MCP surface against the same `~/.mneme/` data directory.

### Mode A — daemon mode (v1.1 default)

```
Claude Code     ─spawns─▶  mneme client  ─unix sock─▶  mneme daemon  ─▶  ~/.mneme/
Claude Desktop  ─spawns─▶  mneme client  ─unix sock─▶       ▲
Cursor          ─spawns─▶  mneme client  ─unix sock─▶       │
                                                            │
                                          (one daemon, many clients)
```

- **Long-lived `mneme daemon`** binds `~/.mneme/run/mneme.sock` and
  serves many MCP clients concurrently. Holds `~/.mneme/.lock` for
  its lifetime. Pays the BGE-M3 + redb + HNSW cold-start cost
  exactly once. **Self-detaches by default** — invoke `mneme daemon`
  in a shell and the prompt returns immediately with the child's
  PID printed to stdout; Ctrl-C in the spawning shell does NOT kill
  the daemon. Pass `--foreground` for systemd / launchd unit files
  or when debugging. Stop with `mneme stop` or `kill <pid>`.
- **Per-agent `mneme client`** is what each MCP host actually spawns.
  It's a stdio↔socket bridge: reads `~/.mneme/run/auth.token`,
  connects to the daemon, writes the `MNEME-AUTH:` handshake, then
  byte-pipes stdin↔socket and socket↔stdout until either side closes.
  No lockfile, no MCP frame parsing, no lifecycle events.
- **`session_start` / `session_end` events** mark the **daemon's**
  boot/shutdown — NOT individual agent sessions. Agent sessions
  start and end with `mneme client` connect/disconnect, which emit
  no lifecycle events of their own.
- **`mneme init claude-code`** (and its sibling installers) writes
  `args: ["client"]` into the agent's MCP config, so this is the
  shape users land on by default.

**Pick this mode when:** you run multiple MCP hosts against the same
data dir (Claude Code + Claude Desktop + Cursor + …); you want one
warm process serving them all.

### Mode B — single-host fallback (`mneme run`)

```
Claude Code  ─spawns─▶  mneme run  ─stdio─▶  (server in same process)  ─▶  ~/.mneme/
                              ▲
                              │
                  (also holds the exclusive lock; one host at a time)
```

- **Single-process `mneme run`** speaks JSON-RPC over stdin/stdout
  directly, no socket, no `client` bridge. Same boot path as
  `mneme daemon` (`execute_with_mode`); same `session_start` /
  `session_end` emit semantics; same `~/.mneme/.lock` acquisition.
  Differs only in the transport: stdio instead of accept-loop.
- The MCP host (e.g. Claude Code) spawns `mneme run` directly with
  no shared socket. When the host exits, stdin closes, the run loop
  unwinds, the lock drops.
- Manual install: `claude mcp add … mneme run` (instead of
  `… mneme client`).

**Pick this mode when:** you're running exactly one MCP host against
the data dir; you're in a restricted environment where Unix sockets
or daemonization are awkward (CI, sandbox, container shell);
debugging — `mneme run </dev/null` reproduces an MCP boot
end-to-end without needing a daemon to be up.

### Mode C — network service (`mneme serve`)

```
Hermes (container) ─HTTP─┐
other MCP client  ─HTTP─┼─▶  mneme serve :7878/mcp  ─▶  /data (or ~/.mneme/)
                         │
          (bearer token on every request; many sessions)
```

- **`mneme serve [--bind host:port]`** speaks MCP Streamable HTTP
  (protocols `2024-11-05` through `2026-07-28`): `POST /mcp` per
  JSON-RPC message, an `Mcp-Session-Id` per client that sends
  `initialize`, no session at all for 2026-07-28 clients, `DELETE /mcp`
  to end a session,
  `GET /healthz` for liveness. Foreground, no idle timeout, holds the
  lockfile like the other modes. This is the container entry point
  (the repo's `Dockerfile` runs it).
- Every `/mcp` request needs `Authorization: Bearer <token>`. The token
  comes from `MNEME_HTTP_TOKEN`, `MNEME_HTTP_TOKEN_FILE`,
  `[http] token_file`, or `~/.mneme/run/auth.token`.
- **`mneme daemon` can do both**: with `[http] enabled = true` it opens
  the same HTTP listener next to the Unix socket, so bare-metal agents
  keep using `mneme client` while a containerised one uses HTTP.
- Settings and the security model: [Configuration →
  `[http]`](./configuration.md#http--streamable-http-listener) and
  [Setting up with Hermes Agent](./hermes-setup.md#the-http-transport).

**Pick this mode when:** the agent runs in another container or on
another host and can't spawn `mneme client`; you want mneme as a
standalone service with its own lifecycle.

### Decision matrix

| Question | If yes, prefer |
|---|---|
| Multiple MCP hosts share one data dir? | daemon + client |
| Want to amortise the BGE-M3 cold-start cost? | daemon + client |
| Single host, want minimum moving parts? | run |
| Restricted shell / CI / sandbox without socket support? | run |
| Debugging mneme itself end-to-end on stdin? | run |
| Want `mneme init claude-code`'s default? | daemon + client |
| Agent in another container / on another host? | serve (or daemon with `[http] enabled`) |

### What `mneme client` is NOT

- It is **not** a different MCP server. It does no JSON-RPC parsing,
  no tool dispatch, no embedding. It's a transport adapter; the
  server lives in `mneme daemon` (or `mneme run` for the fallback).
- It does **not** hold `~/.mneme/.lock`. Many `mneme client`
  processes can run concurrently against one daemon.
- It does **not** emit `session_start` / `session_end` events. Those
  fire on the **server** process (daemon or run).
- It does **not** keep a copy of the auth token in memory beyond the
  spawn-time read. The token never lands in any agent config file —
  agent configs reference the path (`~/.mneme/run/auth.token`), not
  the value. Rotation via `mneme auth rotate` rewrites that one file
  and the next handshake picks up the new value.

### Where each subcommand lands in `mcpServers.<name>.args`

| Install path | `args` value | Notes |
|---|---|---|
| `mneme init claude-code` (v1.1 default) | `["client"]` | One daemon, many clients. Token reference by path. |
| `claude mcp add … mneme client` (manual, daemon mode) | `["client"]` | Same shape, hand-rolled. |
| `claude mcp add … mneme run` (manual, fallback) | `["run"]` | Single-host stdio. No daemon, no socket, no token file. |
| `mneme init hermes --url http://mneme:7878/mcp` | — (`url` + `headers`) | Streamable HTTP to `mneme serve`. The header references `${MNEME_HTTP_TOKEN}`; the value stays out of the config. |

## Subcommands (19)

### Lifecycle

| Subcommand | What it does |
|------------|--------------|
| `mneme init` | Scaffold `~/.mneme/` (config, schema_version, directory layout) and run the schema migration to the binary's `CURRENT_SCHEMA_VERSION`. Idempotent — safe to rerun; only fills in missing pieces. Writes `config.toml` if absent; leaves an existing file alone. |
| `mneme init <agent> [--upgrade\|--uninstall\|--show]` | v1.1 per-agent installer per ADR-0012 / release-planning §4. `<agent>` ∈ {`claude-code`, `claude-desktop`, `cursor`, `opencode`, `hermes`, `cline`, `codex`, `gemini-cli`}. Today `claude-code`, `claude-desktop`, `cursor`, `opencode`, and `hermes` ship fully wired; the others return `NotYetImplemented` with a tracked task pointer until each integration is validated end-to-end on a real install. Atomic (tmpfile + fsync + rename per file), idempotent (re-run is byte-identical), reversible (`--uninstall` removes mneme-owned files + entries while preserving every other key in the user's config files). `--show` previews the plan without writing. |
| `mneme daemon [--foreground]` | **v1.1 default MCP server entry point** per ADR-0012. Binds `~/.mneme/run/mneme.sock` (a Unix domain socket), accepts multiple MCP clients concurrently, gates each connection on the auth handshake (`MNEME-AUTH: <token>\n` per ADR-0012 D3), serves them via `tokio::spawn` per connection. Acquires `~/.mneme/.lock` for the lifetime of the process. Storage writes serialise through the single-writer seam (D8). Auto-shuts-down after `[daemon].idle_timeout_minutes` (default 30; `0` disables) of no clients. SIGTERM drains in-flight clients up to 30 s before runtime tears them down. Emits `session_start` on boot and `session_end` on graceful exit (ADR-0009). **Self-detaches by default** (D9): the parent spawns a detached child, prints the child PID to stdout, and exits 0 — the shell prompt returns immediately and Ctrl-C in the spawning shell does not kill the daemon. Pass `--foreground` to skip self-detach (right for systemd / launchd unit files and for debugging). Stop a detached daemon with `mneme stop` or `kill <pid>`. |
| `mneme client` | **Per-agent stdio↔socket bridge** (v1.1). MCP hosts (Claude Code, Claude Desktop, Cursor, …) spawn this as their per-session subprocess. It reads `~/.mneme/run/auth.token`, opens the socket, writes the `MNEME-AUTH:` handshake, then byte-pipes stdin↔socket and socket↔stdout until either side closes. Holds no lockfile, parses no MCP frames, emits no lifecycle events — pure transport adapter. The token value never lands in any agent config file (Invariant 3). |
| `mneme run` | **Single-host MCP server fallback.** Speaks JSON-RPC over stdio, MCP `2024-11-05` through `2026-07-28`. Acquires `~/.mneme/.lock` for the lifetime of the process; refuses to boot if another instance holds it. Right pick when the host spawns mneme directly with no shared daemon (debugging, restricted environments, CI/test). For multi-session sharing, use `mneme daemon` + `mneme client` instead. SIGTERM / Ctrl-C / SIGINT are treated as a clean exit. Same `session_start`/`session_end` emit semantics as `mneme daemon` — both share the boot path via `execute_with_mode`. |
| `mneme serve [--bind <host:port>]` | **Network MCP server** (Streamable HTTP, MCP `2024-11-05` through `2026-07-28`). Listens on `--bind`, else `MNEME_HTTP_BIND`, else `[http] bind` (default `127.0.0.1:7878`). `POST /mcp` per JSON-RPC message with `Authorization: Bearer <token>`; `initialize` returns `Mcp-Session-Id`; `DELETE /mcp` ends a session; unauthenticated `GET /healthz` for health checks. Foreground, no idle timeout; acquires `~/.mneme/.lock` like `run` / `daemon`. The container entry point. |
| `mneme init hermes [--url <url> [--token-env <VAR>]] [--hermes-home <dir>] [--keep-command] [--keep-wrapper] [--no-hook \| --scope-map <file>]` | Hermes Agent installer. Without `--url`: `mcp_servers.mneme` spawns `mneme client`. With `--url`: a Streamable HTTP entry whose `Authorization` header references `${MNEME_HTTP_TOKEN}` (or `--token-env`). Also installs the `mneme` skill, a marker block in `SOUL.md` if it exists, and a `pre_llm_call` context-reload hook (approved in Hermes' shell-hook allowlist) that re-injects pinned rules and recent state at session start and after compression; `--no-hook` skips or removes it. `--scope-map <file>` gives the hook a JSON map from thread ids to scopes, so it loads the conversation's scope plus `global` instead of everything. `--keep-command` leaves an existing hook command's value as it is. **On `--upgrade` (or a reinstall) the existing hook command is merged, not rewritten:** extra and unknown flags after the script (`--max-chars`, `--default-scope`, ...) and the item's `timeout` are kept; the flags mneme manages (`--url`, `--token-env`, `--command`, `--arg`, and `--scope-map` when given) are replaced, and any abbreviation of one is dropped with a warning. A wrapper before the script is dropped with a warning unless you pass `--keep-wrapper`, which keeps and approves it. `--keep-command` only applies to a command that runs the installed hook path. `--scope-map` is kept when not passed; remove it by editing `config.yaml` or reinstalling. The old and new commands are printed as a diff, with the kept parts listed as "now approved", before anything is written. Commands are split with Python `shlex.split` rules, as Hermes does; a multi-line YAML command value is refused and the fresh command used, with a warning; with `--keep-command`, comments on that line may be dropped and the value re-quoted. See [Setting up with Hermes Agent](./hermes-setup.md#upgrading-the-hook). Edits `config.yaml` line by line so comments survive. `--hermes-home` overrides `$HERMES_HOME` / `~/.hermes`. |
| `mneme stop` | Find the running server via the lockfile, send SIGTERM, and wait up to 10 s for it to drop the lock. Stale lockfile (PID no longer running) is cleaned up automatically. Exits 0 on either path; non-zero only if the process is alive but won't exit within the timeout. Works for both `mneme daemon` and `mneme run`. |
| `mneme demo` | Print a 4-pattern walkthrough of the v1.1 memory surface (cross-session recall, `record_event`, `pin`, `mneme://context`). Pure text — pair with a real Claude Code / Claude Desktop session to see the patterns work end-to-end. Complements `mneme init <agent>`'s post-install prompt for users who want to come back to the patterns later. |

### Diagnostics

| Subcommand | What it does |
|------------|--------------|
| `mneme stats` | Print the same JSON `mneme://stats` returns: per-layer counts, schema version, applied LSN, scheduler health (consolidation + working blocks), current scope. Reads `~/.mneme/` directly; refuses while the lockfile is held (live writers would race). |
| `mneme inspect <ULID>` | Load a single memory by id from redb and pretty-print as JSON. |
| `mneme inspect --query <text>` | Boot the live embedder, run a `recall` against the on-disk HNSW (snapshot + WAL replay), and print the top-N hits as JSON. Both inspect modes refuse while the lockfile is held — stop the server first. Exactly one of `<ULID>` / `--query` is required. |
| `mneme export [--scope <s>] [--format json\|ndjson] [--include-cold]` | Dump every memory across all three layers. `--format json` (default) is a single pretty-printed object with `procedural` / `episodic` / `semantic` keys. `--format ndjson` emits one row per line, each tagged with a `layer` key. `--scope <s>` filters all three layers by scope. Episodic rows come from the hot and warm tiers, newest first, each with a `tier` key (before 1.5.2 warm rows were left out); the cold archive is included only with `--include-cold` (rows tagged `"tier": "cold"`); `mneme backup` is still the complete, restorable copy. There is no import command: `backup` / `restore` is the round trip. Reads disk directly — no server needed; refuses while the lockfile is held. |

| `mneme eval <questions.jsonl> [--tag <t>] [--out-dir <d>] [--data-dir <d>] [--daemon] [--layers <l>] [--limit <n>] [--no-context] [--gate-mode <m>] [--min-… / --max-…]` | **Measure recall and auto-context quality** against questions with known answers, without changing the store. Writes `metrics-<tag>.json` and `summary-<tag>.md`. See [Evaluating recall quality](#evaluating-recall-quality). |

### Archive

| Subcommand | What it does |
|------------|--------------|
| `mneme backup <output> [--include-models]` | Tar+gzip the data directory to `<output>`. Excludes `~/.mneme/models/` (re-downloadable) and `~/.mneme/logs/` by default. Pass `--include-models` to ship a self-contained archive (~1–2 GB depending on the model). Symlinks are preserved as symlinks rather than followed. Refuses while the lockfile is held — a snapshot of in-flight WAL state would capture a torn write. |
| `mneme restore <input> [--force]` | Extract a `mneme backup`-produced archive back into the data directory. Atomic (temp+rename); refuses to overwrite an already-populated directory unless `--force` is given. Refuses while the lockfile is held. |

### Encryption

Encryption at rest is **opt-in** and gated by the presence of
`~/.mneme/keystore.json`. When the keystore exists, the daemon
refuses to bind without a valid KEK in the OS keyring (or the
`MNEME_RECOVERY_PHRASE` environment variable on headless hosts).
All four subcommands below refuse while a `mneme daemon` or
`mneme run` instance holds the lock — stop the server first.

| Subcommand | What it does |
|------------|--------------|
| `mneme encrypt [--force-reinit] [--no-verify]` | **Turn on encryption.** Generates `~/.mneme/keystore.json` and a DEK, derives the KEK from a freshly-generated 12-word BIP39 recovery phrase (printed once — write it down), stashes the KEK in the OS keyring, then migrates the existing data dir to encrypted in place (rebuilds the redb file from an empty file so no pre-encryption plaintext survives in freed pages). *Since v1.2.1*: re-running it on an already-initialised dir keeps the existing keys and performs an idempotent repair pass over the data migration (the recovery path for dirs broken by the v1.2.0 migration). `--force-reinit` replaces an existing keystore with fresh keys; without the current phrase, records encrypted under the old KEK become unrecoverable. `--no-verify` skips the 3-of-12 recovery-phrase verification challenge (`mnemonic_verified = false`; for scripted/CI installs; not recommended for personal use). |
| `mneme recover --mnemonic "<12 words>"` | **Restore the KEK on a new or wiped machine.** Re-derives the KEK from the recovery phrase and writes it to the OS keyring. Verifies the phrase actually unwraps the existing keystore before stashing — fails fast rather than silently overwriting with a wrong key. |
| `mneme rekey [--no-verify]` | **Rotate the recovery phrase.** Generates a new mnemonic + KEK and re-wraps the existing DEK. O(1) — no on-disk data is rewritten. The old phrase is invalidated immediately. |
| `mneme decrypt --yes-i-really-mean-it` | **Turn off encryption.** Removes `~/.mneme/keystore.json` and clears the OS-keyring entry. Records encrypted under the now-deleted KEK become unrecoverable. Run `mneme backup` first if you want to keep the data. |

See [Encryption at rest](./encryption.md) for the full setup guide,
key-custody model, and headless configuration.

## Evaluating recall quality

`mneme eval` answers "did this change make memory better or worse?"
with numbers. You give it questions whose answers you know; it asks the
store the way an agent would and scores what comes back.

```bash
mneme eval questions.jsonl --tag before --out-dir eval/
# change a setting, a model, a version ...
mneme eval questions.jsonl --tag after --out-dir eval/
diff eval/summary-before.md eval/summary-after.md
```

**Questions file.** JSON Lines; blank lines and lines starting with `#`
are skipped. Only `id` and `question` are required.

```json
{"id":"q01","question":"which port does the staging gateway use?","type":"fact","scope":"ops","gold":["01M7…"],"gold_l3":[],"stale":["01M4…"]}
```

| Field | Meaning |
|---|---|
| `gold` | ids of the L4 memories that answer the question (`mneme inspect --query`, or the `id` in a `recall` row) |
| `gold_l3` | ids of L3 events that answer it, for answers that live on the timeline only |
| `stale` | ids of superseded memories that must not rank above a current one |
| `scope` | the scope an agent would be in when asking; used for the scoped half of the grid and the context replay |
| `type` | free-form label; the report breaks hits down by it |

**What runs.** `recall` for every question in every combination of mode
(`hybrid`, `semantic`, `keyword`) × scope filter (off, on) × layers
(semantic; and semantic + episodic when the server's `recall` has a
`layers` argument, which `--layers auto` detects from the tool schema).
Then one `mneme://context?q=<question>` read per question.
`--limit <n>` sets how many rows each `recall` asks for (default 10;
MRR is computed over that many). `--no-context` skips the context reads;
the context metrics are then `null` in `metrics-<tag>.json`.

| Metric | Definition |
|---|---|
| hit@1, hit@5, MRR | rank of the first gold id in the returned rows. `L4` is over questions with `gold`; `all` is over every question with any gold, so an L3-only question is a miss when only the semantic layer is searched |
| stale over current | questions where a `stale` id ranks above every gold id (or is returned when none is) |
| off-scope@5 | mean share of the top five rows outside the question's scope; must be 0 with the scope filter on |
| context gold | share of questions whose auto-context contains one of their gold ids |
| layer shares | each context section's estimated tokens (chars / 4) over the token budget, mean and max |
| distinct event sets | how many different sets of events the context reads produced; 1 means the events ignore the query |
| latency | p50 / p95 per `recall` call and per context read, measured at the client |

**How it reaches the store.** It starts a private `mneme run` on the
data directory (`--data-dir`, else `$MNEME_DATA_DIR`, else `~/.mneme`)
and speaks MCP to it, so the numbers come from the same code path,
config and embedder an agent gets. That server takes the lockfile:
stop a running daemon first, or pass `--daemon` to evaluate through it
(`mneme client`). Evaluating a restored backup in a scratch directory
is the way to measure production data without touching it.

**Read-only.** The run calls `recall` and nothing else, and reads
`mneme://context` and `mneme://stats`. It compares memory counts, the
index's applied LSN and `turns_total` before and after, and fails
loudly if any moved. That happens when the server is configured to
record reads (`[working] record_tool_turns = "all"`, `[episodic]
auto_log_tool_calls = "all"`) or, with `--daemon`, when another client
wrote meanwhile. Two caveats: a private server logs its own
`session_start` / `session_end` events like any server start, and with
`[episodic] touch_on_recall = true` reads refresh access times; set it
to `false` for a run that must leave no trace.

**Using it as a gate.** With thresholds the command exits non-zero when
one is missed (the files are written either way):

```bash
mneme eval questions.jsonl --min-l4-hit5 0.95 --min-all-hit5 0.90 \
  --min-context-gold 0.4 --max-stale-over-current 0 \
  --max-context-stale-over-current 0
```

Thresholds read the `--gate-mode` row (default `hybrid`), unscoped. A
metric that could not be measured (no questions of that kind) fails its
threshold rather than passing it.

The repository's nightly job (`.github/workflows/quality-nightly.yml`)
runs this on a synthetic corpus with the stub embedder. Stub vectors
carry no meaning, so it gates on `--gate-mode keyword`; do the same for
any model-free run.

## Lockfile contract

`~/.mneme/.lock` is a PID file held exclusively by whichever MCP server
is serving the data dir — `mneme daemon` or `mneme run`. Four classes
of subcommand interact with it:

- **Acquires:** `mneme daemon` and `mneme run` (held for the lifetime
  of the process). Both share the same `execute_with_mode` boot path,
  so the lock semantics are identical; only the transport differs.
- **Bridges to a holder without taking the lock:** `mneme client`. The
  bridge does not touch the lockfile — it just opens the daemon's
  socket and pipes bytes. Multiple `mneme client` processes can run
  concurrently against one daemon.
- **Refuses while held:** `mneme stats`, `mneme inspect`, `mneme export`,
  `mneme backup`, `mneme restore`. These all read or rewrite live state;
  racing the WAL/HNSW writer would risk a torn read or an inconsistent
  archive.
- **Reads to find the running server:** `mneme stop`.

`mneme stop` and the refuse-while-held subcommands tolerate stale
lockfiles where the recorded PID is no longer running — the lockfile
is cleaned up rather than treated as a fatal error.

## Verifying an install

```sh
mneme --help            # subcommand list and flags
mneme stats             # zeros on a fresh install; confirms data dir intact
mneme --version         # crate version (matches Cargo.toml)
```

A comprehensive end-to-end check covering every subcommand plus
backup / restore round-trips lives at `scripts/manual_test.sh`
(source clone only):

```sh
scripts/manual_test.sh --stub   # offline, ~10 s, no model download
scripts/manual_test.sh          # real MiniLM, exercises the embedder
```

## See also

- [MCP surface](./mcp-surface.md) — the agent-facing tools and resources.
- [Configuration](./configuration.md) — every `~/.mneme/config.toml`
  knob and the two environment overrides (`MNEME_DATA_DIR`,
  `MNEME_EMBEDDER`).
- [Troubleshooting](./troubleshooting.md) — common rough edges around
  lockfiles, model downloads, and `claude mcp list` failures.
