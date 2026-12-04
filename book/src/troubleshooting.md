# Troubleshooting

The `claude mcp list` says `mneme: failed to start`, the first call
takes 30+ seconds, `recall` returns nothing — common rough edges and
their fixes.

## `claude mcp list` shows `mneme: failed to start`

Run the binary directly to see stderr:

```sh
# v1.1 daemon-mode install (the default after `mneme init claude-code`):
mneme daemon                    # self-detaches; prints PID; shell prompt returns
mneme stop                      # stop the daemon (or `kill <pid>`)
mneme client </dev/null         # in another shell, exercises the bridge end-to-end

# Foreground variant for systemd/launchd or when debugging:
mneme daemon --foreground       # stays attached; Ctrl-C stops it

# Single-host fallback install (args=["run"] in mcpServers):
mneme run </dev/null
```

Anything fatal will print before the process exits. Also tail
`~/.mneme/logs/mneme.log`.

## `~/.mneme/config.toml` is missing — what does that mean?

When `~/.mneme/config.toml` is absent the daemon boots on all-default
values rather than failing. Since v1.2 it no longer does so silently —
the boot path emits a `WARN` to `~/.mneme/logs/mneme.log`:

```text
WARN config.toml not found; running on built-in defaults — run `mneme init` to write an editable config path=/home/you/.mneme/config.toml
```

If you see that line after renaming or deleting the file and want your
settings back:

```sh
mneme init                                  # writes a fresh defaults file
diff ~/.mneme/config.toml ~/.mneme/config.toml.bak  # if you kept a backup
mneme stop                                  # restart so the new file lands
```

## First tool call takes 30+ seconds, then succeeds

The embedding model is downloading (~1.5 GB for `bge-m3`, ~80 MB for
`minilm-l6`). Subsequent starts reuse `~/.mneme/models/`. Tail
`~/.mneme/logs/mneme.log` to confirm download progress.

## "Another mneme is running" / lockfile error

`~/.mneme/.lock` is held by a live process. Find it
(`pgrep -af "mneme (daemon|run)"`) and shut it down with `mneme stop`.
Only delete `.lock` manually if you've confirmed no process holds it
— a stale lockfile is rare and usually means a previous crash.

(`mneme client` does NOT take the lockfile — it's just a stdio↔socket
bridge. The lock is held by whichever MCP server is serving the data
dir: `mneme daemon` for the v1.1 default flow, `mneme run` for the
single-host fallback.)

## `/mcp` doesn't list mneme

MCP servers are loaded once per Claude Code session. Quit Claude Code
fully and relaunch. If it's still missing, run `claude mcp list` from
the same directory and the same shell — the user/project/local scope
distinction can bite if you registered at one scope and launched at
another.

## macOS Gatekeeper blocks the binary ("cannot be opened")

```sh
xattr -d com.apple.quarantine /path/to/mneme
```

This applies to any binary you didn't build yourself. If you built
locally with `cargo build --release`, this shouldn't trigger.

## Tool calls succeed but `recall` returns nothing

`recall` is semantic, not lexical — it returns nothing when the query
embedding is far from any stored memory. This is not an error. Try a
broader query, or `export` to confirm what's actually stored, or
`recall_recent` to see what's in the episodic log.

## Embedding model fails to download (HF 404)

The default `bge-m3` is the BAAI release; some mirrors don't ship
`model.safetensors`. Switch to `minilm-l6` in `~/.mneme/config.toml`,
delete `~/.mneme/models/`, and restart. The fallback path
(`pytorch_model.bin`) is also wired but can occasionally trip if HF
returns a partial response — a clean re-download usually resolves it.

## Backup says EISDIR with `--include-models`

Fixed in current builds (the walker now uses `symlink_metadata` so
symlink-to-dir entries land in the archive as symlinks). If you see
this on a current build, the symlink chain in `~/.mneme/models/` is
unusual; report with the full path listing
(`ls -la ~/.mneme/models/`).

## Where did `~/.mneme/diagnostics.log` come from?

v1.1's first boot against an existing data directory runs a one-shot
upgrade audit (release-planning v2.1 §5.3). It scans L4 once for
memories above `[budgets].max_remember_chars` (default 10,000) and
appends a passive summary to `~/.mneme/diagnostics.log`. Format:

```
2026-05-09T12:34:56+00:00 v1.1 upgrade audit | max_remember_chars=10000 | total=1234 normal=1180 advisory=45 warning=8 over_limit=1
  over-limit memory IDs (use `mneme inspect <id>` to view; `mneme.forget` to remove if desired):
    01HABC...
  Existing oversized memories remain readable + recall-able (verbatim principle preserved). Only NEW writes/updates above 10000 chars are rejected by the `remember`/`update` tools.
```

Gated by `~/.mneme/run/upgrade-audit.done` so it runs at most once
per data directory. **Existing oversized memories are NEVER
auto-modified** — they remain `recall`-able. Only new writes/updates
above the limit are rejected.

To re-run the audit (e.g. after `mneme.forget`-ing oversized
entries) delete the marker:

```sh
rm ~/.mneme/run/upgrade-audit.done
```

The next MCP server boot (`mneme daemon` or `mneme run`) will scan
again and append a fresh entry.

## Diagnosing scheduler health

The `stats` MCP tool and the `mneme://stats` resource surface (the
`mneme stats` CLI does not print the `consolidation` block):

- `consolidation.last_consolidation_at` — null until the first idle pass
- `consolidation.runs_total` — successful pass count since boot
- `consolidation.thresholds`, `hot_oldest_age_days`,
  `hot_eligible_for_warm`, `next_promotion_in_days` — why nothing has
  been promoted yet (nothing is promoted before an event is 28 days old
  by default; zero promotions in the first four weeks is expected)
- `working.session_id` — active session id; matches `mneme://session/{id}`
- `working.checkpoints_total` — successful flush count

If `consolidation.runs_total` is `0` after several hours, the system
has never been quiet long enough for the idle gate to close.

---

# v1.1 daemon mode

The next sections cover failure modes specific to v1.1's
[daemon mode](./release-notes-v1_1.md). `mneme init claude-code`
(and its siblings) writes `args: ["client"]` so the host launches
the bridge — these sections apply. Manual `args: ["run"]` installs
that skip the daemon are unaffected.

## Daemon dies on boot after `mneme encrypt`; clients report `-32000`

Symptom: you ran `mneme encrypt` on **v1.2.0**, and since then every
daemon start dies before binding its socket. MCP hosts show
`Failed to reconnect to mneme: -32000`. The log
(`~/.mneme/logs/mneme.log`) shows
`failed to load HNSW snapshot; starting cold ... AEAD operation
failed` as the last line of each boot attempt.

Cause: the v1.2.0 migration sealed the HNSW and session snapshots
under AAD positions the runtime doesn't open with, and left the
semantic WAL in plaintext — the encrypted boot's WAL replay then
aborted the startup. Fixed in v1.2.1.

Fix — upgrade and re-run the migration as a repair pass (your keys
and data are intact; see
[Re-running `mneme encrypt`](./encryption.md#re-running-mneme-encrypt-repair-pass)):

```sh
brew upgrade mneme       # >= 1.2.1
mneme encrypt            # repair pass under the existing keystore
mneme daemon             # or let the MCP host respawn it
```

If you already ran `mneme decrypt --yes-i-really-mean-it` to get
unblocked: that worked (the broken seal/open pair was symmetric), your
data dir is plaintext and healthy. Upgrade, then run `mneme encrypt`
when you want encryption back — it will print a new recovery phrase.

## `mneme daemon` exits immediately with "another mneme daemon is already serving"

A previous daemon is alive. The stale-cleanup probe in
`daemon::listener::bind_listener` connect()-tested the existing
socket, got a successful connect, and refused to stomp on it.

```sh
pgrep -af "mneme daemon"     # find the live PID
mneme stop                    # graceful SIGTERM via the lockfile
```

If `mneme stop` reports no live process but the bind still
fails, the lockfile is held by something else — see "Another
mneme is running" / lockfile error above.

## `mneme daemon` exits with "stale socket file detected"

The previous daemon crashed (kernel reaped its fd before the
RAII unlink ran). `bind_listener`'s stale-cleanup probe handles
this automatically — `connect()` returns `ECONNREFUSED`, the
file is unlinked, the new daemon binds. If you see this error
anyway, the file may be a non-socket entry (e.g. a regular file
left by a restored backup). Inspect:

```sh
ls -la ~/.mneme/run/mneme.sock
```

If it's not a socket (`s` first character), delete it
manually — the cleanup probe's "ENOTSOCK fast path" handles
this case automatically in v1.1.0+, but if you're on a pre-fix
build you may need:

```sh
rm ~/.mneme/run/mneme.sock
mneme daemon                  # re-bind cleanly
```

## Daemon idle-shutdown: "no clients for 30 minutes"

By design (ADR-0012 D6 / `[daemon] idle_timeout_minutes`).
Either:

- Reconnect — the next client connection auto-respawns the daemon
  via D12's spawn-and-connect flow (transparent to the agent;
  exponential backoff up to a 30 s budget).
- Disable: set `[daemon] idle_timeout_minutes = 0` in
  `~/.mneme/config.toml`. Daemon then only stops via
  `mneme stop` / SIGTERM.
- Extend: set the value to a higher number of minutes.

The shutdown is logged at `info` level so you can see it in
`~/.mneme/logs/mneme.log`:

```
INFO transport=daemon-serve-many: idle timeout reached; shutting down
```

## Daemon shutdown takes 30 seconds on SIGTERM

In-flight client connections are draining. `wait_for_drain`
gives them up to 30 seconds to finish their MCP exchanges
before the runtime aborts the spawned tasks. To skip the
drain (force immediate exit), send SIGKILL instead — but
expect any in-flight `remember`/`update` calls to lose their
write.

## `session_start` rows outnumber `session_end` rows

Each `mneme run` / `mneme serve` / `mneme daemon` process writes one
`session_start` at boot and one `session_end` when it shuts down cleanly,
so the two counts differ whenever a process was killed: `SIGKILL`, an
out-of-memory kill, a power cut, or a container stopped before its
shutdown finished. An HTTP client reconnecting does not add either row.

Since 1.7, mneme writes a small marker (`episodic_meta:open_session`,
holding the session id, scope and start time) at session start and deletes
it on clean shutdown. If the marker is still there at the next boot, the
previous process did not shut down cleanly, and mneme writes a
`session_end` with `clean_shutdown: false`, `reason: "unclean_exit"`,
`detected_at` and `detected_by: "boot"`, in the scope the session was in.
Only 1.7+ processes leave a marker: the first boot after upgrading repairs
nothing, and sessions left open by 1.6 or earlier stay open. To avoid the unclean exits in Docker, give the service
time to drain (the daemon waits up to 30 seconds, see above):

```yaml
services:
  mneme:
    stop_grace_period: 30s
```

## Writes land in the wrong scope after a reconnect

`switch_scope` is held per MCP session: it resets to the configured
default when the client reconnects, the idle session expires (24 hours
over HTTP) or mneme restarts, and a client that reconnects transparently
(Hermes does) never sees it. Every successful write returns
`structuredContent.current_scope`, this session's scope after the call;
if it is not the one you set, the connection was reset. Pass `scope` on
every write, or set a fixed default with `[scopes] default` or
`MNEME_SCOPE`. See [Scopes](./mcp-surface.md#scopes).

## A scope shows up in `list_scopes` that I never wrote to

Before 1.7 the server's own `tool_call` rows were filed under the session
scope and counted, so a bare `switch_scope("x")` created `x`. Rows are now
filed under the call's scope and `list_scopes` ignores `tool_call`,
`tool_call_failed`, `session_start` and `session_end`, so a scope listed
holds memories, pins or events an agent recorded. Old rows still sit in
the scope they were filed under, but no longer make it appear.

## Auth handshake errors

Every connection to a v1.1 daemon must present
`MNEME-AUTH: <token>\n` as its first line, where `<token>` is
the contents of `~/.mneme/run/auth.token`. The daemon emits
distinct rejection types — find them in `~/.mneme/logs/mneme.log`
or on stderr:

| Daemon log line | What it means |
|---|---|
| `auth handshake rejected: client disconnected before completing auth handshake` | Client closed without sending anything. Often port-scan / health-probe traffic. |
| `auth handshake rejected: auth line exceeded 256 bytes without a newline` | Malformed protocol or attempted resource exhaustion. |
| `auth handshake rejected: auth handshake timed out after 5s` | Slow / silent peer; daemon dropped the connection. |
| `auth handshake rejected: auth line missing 'MNEME-AUTH: ' prefix` | Client sent something but not the auth header. Likely an MCP client that doesn't know the daemon protocol. |
| `auth handshake rejected: auth token does not match the daemon's expected value` | Client presented a token that doesn't match `~/.mneme/run/auth.token`. Probably a stale token from before `mneme auth rotate`. |

For the `TokenMismatch` case specifically, the fix is to make
sure the client is reading the current token from the file
(not a cached value from before the rotation). Existing
in-flight connections stay valid through rotation — the check
only runs on new connections.

## `mneme auth rotate` semantics

```sh
mneme auth rotate             # generates a fresh token at ~/.mneme/run/auth.token
mneme auth show-path          # prints the path agents reference
```

The token value lives in **exactly one file**. Agents that
reference it by path (the canonical pattern — `mneme init`
writes the right shape) keep working without reconfiguration.

After rotation:

- Existing daemon connections stay valid (the check only fires
  at handshake; in-progress sessions aren't dropped).
- New connections must read the rotated token from disk on
  their next handshake. If a client cached the old value, it
  will fail with `TokenMismatch` until it re-reads.

## Removing or recreating the auth token

The daemon auto-generates `~/.mneme/run/auth.token` on first
boot if it doesn't exist (mode 0600). To force a fresh token:

```sh
rm ~/.mneme/run/auth.token
mneme stop                    # graceful exit + free the socket
mneme daemon                  # next boot writes a new token
```

Equivalent to `mneme auth rotate` on a stopped daemon.

---

# v1.1 `mneme init` issues

## "config already present at ~/.mneme/config.toml" — but I want a fresh start

`mneme init` (no agent, the v1.0 scaffold-only mode) refuses
to overwrite an existing `config.toml`. Either edit it
manually, or:

```sh
mv ~/.mneme/config.toml ~/.mneme/config.toml.backup
mneme init                    # writes a fresh default config
```

Per-agent installers (`mneme init claude-code`,
`mneme init claude-desktop`) are different — they DO overwrite
the mneme-owned files (`MNEME.md`, marker block, hook scripts).
Use `--upgrade` for the explicit semantics:

```sh
mneme init claude-code --upgrade
```

## "Claude Code doesn't see the new MCP server after install"

Claude Code reads `mcpServers` only at startup. **Quit and
relaunch** Claude Code after `mneme init claude-code`.

Verify the entry landed:

```sh
jq .mcpServers.mneme ~/.claude.json
# expect: {"command": "mneme", "args": ["client"]}
# (older v1.0 installs may show "args": ["run"] — same end state,
# just the single-host fallback rather than the daemon bridge.)
```

Verify the binary is on Claude Code's PATH (matters when
Claude Code is launched from the Dock / Spotlight rather than
your shell):

```sh
which mneme                   # in the same shell that launches Claude Code
```

If `which` finds it but Claude Code doesn't, the binary
isn't on Claude Code's launch-time PATH. Either install to
`/usr/local/bin/` (which Claude Code does pick up), or use
the absolute path in `settings.json`:

```sh
mneme init claude-code --uninstall
# edit settings.json to use absolute path:
#   "command": "/Users/<you>/.local/bin/mneme"
```

(`mneme init claude-code --upgrade` will preserve a
hand-edited `command` field if it's not exactly `"mneme"`,
but the safest path is to put `mneme` on the launch PATH.)

## SessionStart hook doesn't fire after install

Claude Code reads the `hooks` block at startup too. Restart
Claude Code first. If the nudge still doesn't appear:

```sh
ls -la ~/.claude/hooks/mneme/
# expect: 3 *.sh files, mode 0755
bash ~/.claude/hooks/mneme/session-start.sh
# expect: the SessionStart nudge text on stdout
```

If the script doesn't exist or isn't executable, re-run the
install with `--upgrade`:

```sh
mneme init claude-code --upgrade
```

If the script runs but Claude Code doesn't surface its
output, check `~/.claude/settings.json` for the `hooks`
block — `mneme init` writes the canonical Claude Code format
(`{"hooks": [{"type": "command", "command": "..."}]}`).

## `mneme init claude-code --uninstall` left files behind

`--uninstall` removes mneme-owned files but preserves user
content. Specifically NOT removed:
- Other `mcpServers` entries in `settings.json` (preserved)
- User content in `CLAUDE.md` outside the marker block
  (preserved — the file stays unless the marker block was
  the only content)
- Other hook events in `settings.json` (preserved)

If you see leftovers, they're either user-owned (preserved by
design) or they're Claude Code's auto-generated fallback (e.g.
empty `{}` settings.json — Claude Code writes that on its own).

---

# v1.1 → v1.0 rollback

The hard promise: rolling back from v1.1 to v1.0 doesn't lose
memories. Per ADR-0012, v1.1 doesn't bump on-disk
`schema_version` (Invariant 1), so a v1.0 binary boots cleanly
against a v1.1-populated `~/.mneme/`.

**Known caveat (until v1.0.1 ships).** If you `mneme backup`
under v1.0.0 against a v1.1-populated data dir, you'll see:

```
WARN skipping unsupported file type during backup walk path=~/.mneme/run/mneme.sock
```

…and the `auth.token` will land in the backup tarball. Both
are fixed in v1.1 (`mneme backup` skips `~/.mneme/run/`
entirely) and are queued for backport to v1.0.1.

Until v1.0.1 is released, the safe rollback shape is:

```sh
mneme stop                          # if a v1.1 daemon is running
rm -rf ~/.mneme/run/                # one-shot; v1.0 re-creates an empty run/
# Switch back to v1.0 via your install path (cargo install
# mneme-mcp@1.0.0, or from a checkout of the v1.0.0 tag).
mneme stats                          # confirm v1.0 boots clean
```

Memories carry forward identically. You lose the auth token
(regenerated on next v1.1 boot), not memories.
