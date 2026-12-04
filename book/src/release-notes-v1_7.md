# v1.7 release notes

> **Status: v1.7.0 shipped 2026-12-04.**
> Previous: v1.6.0 (2026-11-15).

v1.7.0 is **the Hermes-feedback release**. It answers a written review from
a deployment where Hermes Agent has used mneme as its main long-term
memory for two months (401 memories, 12 pins, about 1,800 timeline
events). Most of the findings were about the server's own bookkeeping:
about 70% of the timeline was auto-logged `tool_call` rows, filed in the wrong
scope. The rest were about the Hermes hook and `mneme init hermes
--upgrade`. Separately, the MCP protocol layer moved to the official Rust
SDK, `rmcp` 3.12, which adds protocol revision `2026-07-28`.

This is a **minor** bump per [Versioning](./versioning.md): new behaviour
and config keys, one default that changed (listed first). No migration
runs; `schema_version` stays 1.

---

## Behaviour changes — check these before upgrading

- **`[episodic] log_tool_call_values` now defaults to `ids`** (was
  `full`). New `tool_call` rows hold the id, the content's length and a
  hash, not the text. Set `"full"` to get the old rows back. Existing rows
  are not rewritten.
- **`update` on a pin's id edits the pin** instead of answering "no such
  memory".
- **`list_scopes` ignores auto-logged rows** (`tool_call`,
  `tool_call_failed`, `session_start`, `session_end`). A scope that only
  has such rows is no longer listed.
- **`tool_call` rows are filed under the call's scope**: its `scope`
  argument, else the session scope from before the call. `switch_scope`
  rows use the scope it left. Rows written by 1.6 stay where they are.
- **Hermes hook:** `--max-chars` now sheds events and memories in balance
  (see below), and `mneme init hermes --upgrade` keeps your local hook
  flags.
- **`auto_kinds_ttl_days` is opt-in.** The default `0` deletes nothing.
- **A blank or whitespace-only `scope` counts as omitted** on `remember`,
  `pin` and `record_event`. It used to be stored as given.
- **`--scope-map` is kept on `--upgrade`** when not passed. To remove it,
  edit `config.yaml`.
- **Write replies gain `structuredContent`.** The text block is
  unchanged; strict clients see a new key.
- **Compaction summaries use `payload.content`** (was `payload.text`),
  with tags and the thread scope, so queries on `payload.text` need
  updating.
- **`initialize` must carry `capabilities` and `clientInfo`**, as the MCP
  spec requires. Over HTTP an incomplete one gets a -32602 naming the
  missing fields. See [MCP protocol layer](#mcp-protocol-layer).
- **`initialize` echoes the client's revision** when it is one mneme
  supports, instead of always answering `2025-06-18`.

## From the Hermes deployment feedback

| # | Finding | Status |
|---|---|---|
| 1 | Auto-logged `tool_call` rows: wrong scope, too much volume, copies of forgotten text | **Fixed.** Rows use the call's scope; `list_scopes` ignores them; `log_tool_call_values` defaults to `ids`; `[consolidation] auto_kinds_ttl_days` expires them. `forget` already redacted hot and warm rows in 1.5.2 |
| 2 | Compaction summaries recorded without scope or tags, under `text` | **Fixed.** Recorded in the thread's scope with `tags ["compaction", "hermes"]` and `payload.content`. A lower `retrieval_weight` for them was declined |
| 3 | Pins cannot be edited in place | **Fixed.** `update` takes a pin's id |
| 4 | Hermes passes no thread id to the hook | **Not changed in mneme.** Hermes-internal; the docs give a wrapper recipe and the real fix is an upstream request. See [Roadmap](./roadmap.md) |
| 5 | An unmapped thread loads every scope | **Fixed.** `--default-scope` and a stderr warning, one line per run |
| 6 | `init hermes --upgrade` drops local hook settings | **Fixed.** Merge, diff and `--keep-command` |
| 7 | `--max-chars` removes all events before any memory | **Fixed in the hook**; `mneme://context` also takes `max_tokens` / `max_chars` |
| 8 | `remember` replies with a plain string | **Fixed.** `structuredContent` on every write |
| 9 | Keyword recall has no stemming | **Deferred.** New dependency, tokenizer change and full reindex, behind the `mneme eval` gates. On the [Roadmap](./roadmap.md) |
| 10 | Provenance mostly unspecified; per-client default | **Deferred.** The client name is unauthenticated, so a default keyed on it needs per-session identity first. On the [Roadmap](./roadmap.md) |
| 11 | Cold tier unreachable | **Already shipped in 1.6.0** (`include_cold` on `recall_recent` and `export`). Searching cold events by content is on the [Roadmap](./roadmap.md) |
| 12 | Unclosed sessions | **Fixed** (1.7+ processes only). A boot-time `session_end` for the previous process |
| 13 | `switch_scope` resets silently | **Fixed.** `current_scope` in every write result |

Not done by design: a separate listing for auto-logged kinds (item 1),
since ignoring them in `list_scopes` and expiring them covers the need.

## Auto-logged rows

- **Scope.** A `tool_call` / `tool_call_failed` row is filed under the
  call's non-blank `scope` argument, else under the session scope in force
  when the call arrived. `switch_scope` always uses the scope it left (the
  new scope is in its payload). A `remember(scope="trading")` no longer
  leaves a row in `global`.
- **`list_scopes`** skips the four auto-logged kinds, so `switch_scope` on
  its own never adds a scope. Agent-recorded and archived events still
  count.
- **Values.** `log_tool_call_values = "ids"` is the default; see
  [Configuration](./configuration.md#log_tool_call_values).
- **Retention.** `[consolidation] auto_kinds_ttl_days` (default `0`, keep)
  deletes the four kinds after N days from the hot and warm tiers. Other
  kinds are never touched. `stats` reports `last_expired_auto_events`.
  `30` is a sensible setting for a busy agent.
- **Unclean exits.** At boot, mneme writes a `session_end` with
  `clean_shutdown: false`, `reason: "unclean_exit"` and
  `detected_by: "boot"` (and `detected_at`) in the scope the session was
  in. A marker (`episodic_meta:open_session`) is written at session start
  and deleted on clean shutdown; if it is present at boot, the previous
  process did not shut down cleanly. The first boot after upgrading
  repairs nothing: sessions left open by 1.6 or earlier stay open. See
  [Troubleshooting](./troubleshooting.md#session_start-rows-outnumber-session_end-rows).

## Tools

- **`update` on a pin** edits `content`, `tags` and/or `scope` in place;
  the id and `created_at` are kept and `_meta.previous` holds the old
  values. `kind`, `type`, `status`, `supersedes`, `relations`,
  `provenance` and `source` are rejected for pins. See
  [MCP surface → Editing a pin](./mcp-surface.md#editing-a-pin).
- **Structured write results.** Every successful call to a non-read-only
  tool returns `structuredContent` (`text`, `current_scope` and its
  `_meta` keys); these four add their own fields.
  `remember` returns `{id, deduplicated, scope, kind}` (`kind` is absent
  when `deduplicated` is true), `pin`
  `{id, scope}`, `record_event` `{id, scope, kind}`, `switch_scope`
  `{previous_scope, scope}`. No `outputSchema` is declared. See
  [MCP surface → Write results](./mcp-surface.md#write-results).
- `remember`, `pin` and `record_event` treat a blank or whitespace-only
  `scope` as omitted.

## `mneme://context` budget

`mneme://context` takes `max_tokens` and `max_chars`, a budget for that
read. It can only lower `auto_context_token_budget`; `max_chars` counts
as N/4 tokens and the smaller of the two wins. Junk or non-positive
values are ignored. The estimate counts the full content of memories and
events. The URI template is now
`mneme://context{?q,scope,limit,kinds,exclude_kinds,max_tokens,max_chars}`.

## Hermes hook and installer

- **Balanced shedding.** The hook keeps its own `--max-chars` budget and
  does not send `max_chars` to the server (the server counts a memory at
  full length; the hook shows it clipped). Over the cap, events go first
  only while they exceed 40% of the text and number more than 3;
  memories go down to 5; below those minimums the remaining bullets are
  clipped, then dropped from the layer holding more text. One event
  survives while two or more memories remain. Pins are never cut.
- **`--default-scope`** / `MNEME_HOOK_DEFAULT_SCOPE` reads a fallback scope
  for threads the map does not list, and the hook prints one stderr
  line per run naming the thread (or saying it "maps to an invalid scope").
- **Compaction summaries** are recorded in the thread's scope with tags
  `compaction` and `hermes` and the text under `payload.content`.
- **`mneme init hermes --upgrade`** merges with the existing hook command:
  extra and unknown flags after the script and the timeout are kept;
  `--url`, `--token-env`, `--command`, `--arg` and `--scope-map` (when
  given) are replaced; any abbreviated managed flag is dropped with a
  warning. A wrapper before the script is dropped by default (with a
  warning); pass `--keep-wrapper` to keep and approve it. The command
  diff is printed, and kept parts are listed as "now approved", before
  anything is written. `--scope-map` is kept when not passed; to remove it, edit
  `config.yaml` or reinstall. Commands are parsed with Python
  `shlex.split` rules, like Hermes. An item that mentions
  `mneme-context.py` only in a comment is not treated as mneme's. A
  multi-line YAML command value is refused (the fresh command is used,
  with a warning).
- **`--keep-command`** keeps the command's value as it is, only when it
  runs the installed hook path. Comments on that line may be dropped and
  the value re-quoted.
- **Skill 1.3.0** teaches passing `scope` on every write, reading
  `current_scope`, and editing pins with `update`.

Details: [Setting up with Hermes Agent](./hermes-setup.md).

## MCP protocol layer

mneme's hand-written protocol code (stdio framing, the `initialize`
lifecycle, the Streamable HTTP session table) is replaced by the official
Rust SDK, [`rmcp`](https://crates.io/crates/rmcp) 3.12. Tools, resources
and per-session state are unchanged; a thin adapter routes `rmcp`'s
requests to the same handlers.

- **Version negotiation per spec.** `initialize` echoes any supported
  revision (`2024-11-05`, `2025-03-26`, `2025-06-18`, `2025-11-25`) and
  otherwise answers with the newest one that has a handshake.
- **MCP `2026-07-28`.** `server/discover`, and stateless requests
  (per-request `_meta`, no `initialize`, no `Mcp-Session-Id`) on stdio and
  HTTP. Stateless HTTP requests share the process-wide working session;
  `switch_scope` is refused there because there is no session to hold the
  change, so pass `scope` on each call.
- **Roots.** A client that declares the `roots` capability is asked
  `roots/list` after `initialized`, so `[scopes] derive_from_roots` works
  with hosts that follow the spec, not only those that put roots in
  `initialize` params.
- **HTTP keeps its contract:** bearer auth, the Origin allow-list, the
  16 MiB body cap, the session cap (503), 404 for unknown sessions, 405 on
  `GET`, 204 on `DELETE`. Replies are still `application/json`.

Non-conforming input is handled differently:

| Input | 1.6 | 1.7 |
|---|---|---|
| A stdio line that is not JSON-RPC | `-32700` reply | skipped, connection continues |
| A request before `initialize` | `-32002` | `-32602` (missing `2026-07-28` request metadata), connection stays open |
| `initialize` without `capabilities` or `clientInfo` | accepted | rejected (`-32602` over HTTP, naming the fields) |

## Upgrading

- Binary: `brew upgrade mneme` or `cargo install mneme-mcp`. Restart
  running servers. No migration runs.
- Hermes installs: re-run `mneme init hermes --upgrade` with the same
  `--hermes-home` / `--url`. The hook and skill are copies; upgrading the
  binary does not update them. Upgrade the server before the hook. Your
  wrapper, `--max-chars` and timeout are kept; check the printed diff.
- To keep full `content` in `tool_call` rows, set
  `[episodic] log_tool_call_values = "full"`.
- To bound the timeline, set `[consolidation] auto_kinds_ttl_days = 30`.
- Scripts that parsed the text of a write reply can read
  `structuredContent` instead; the text is unchanged.
