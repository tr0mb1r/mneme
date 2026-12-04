//! `mneme://context` — Phase 5. The auto-context the agent reads at
//! session start: pinned procedural anchors (L0) + working-session
//! turns (L1) + recent episodic events (L3) + — when the read carries
//! a query — semantically-similar long-term memories (L4), all packed
//! inside the configured token budget.
//!
//! # Query parameters
//!
//! The bare URI `mneme://context` returns L0 + L1 + L3. A vector
//! search needs something to be similar *to*, so L4 participates only
//! when the caller seeds it. Parameters ride on the URI, which is the
//! only channel MCP's `resources/read` gives a client (it takes a URI
//! and nothing else):
//!
//! | Param   | Meaning |
//! |---------|---------|
//! | `q`     | Natural-language seed for the L4 semantic layer. Percent-decoded. |
//! | `scope` | Restrict L3 / L4 to one scope, or to several (`scope=a,b`). L0 returns the pins of those scopes plus `[auto_context] pin_scopes` (default `global`). L1 turns are session-local and always included. |
//! | `limit` | Semantic over-fetch before the budget pass trims. Clamped by the orchestrator. |
//! | `kinds` | Comma-separated episodic kinds to include, and only those. Naming an auto-logged kind here (e.g. `tool_call`) opts back in to it. |
//! | `exclude_kinds` | Comma-separated episodic kinds to hide, on top of the default exclusions. |
//! | `max_tokens` | Token budget for this read. Can only *lower* the configured budget, never raise it. |
//! | `max_chars` | Same, in characters (`max(1, N/4)` tokens). With both given, the smaller wins. |
//!
//! The budget is an estimate over the full content of every memory and
//! event, so a client that shows clipped text (the Hermes hook does)
//! should not send it. Zero, negative or non-numeric budgets are ignored. The layer shares
//! apply to the lowered budget, so a small `max_chars` shrinks every
//! layer instead of starving one.
//!
//! By default the episodic section omits the auto-logged kinds
//! (`tool_call`, `tool_call_failed`, `session_start`, `session_end`):
//! in one deployment 56 of 61 context events were `tool_call` and ate
//! most of the token budget. Pass `?kinds=tool_call` to see them.
//! Events of kind `archived`, and events whose `retrieval_weight` is at
//! or below `[auto_context] min_event_weight`, are left out too: both
//! are how an agent marks an event as not worth startup space, and
//! dropping them server-side keeps them from being charged against the
//! budget first.
//!
//! Event payloads longer than `[auto_context] event_clip_chars` are
//! clipped and the row carries `"truncated": true`. Read the full
//! event with `recall_recent`.
//!
//! # Scopes and pins
//!
//! `scope=a,b` is split on commas *before* any other handling, each
//! name trimmed. Since 1.6 a scoped read also returns the pins of
//! `[auto_context] pin_scopes`: before, `?scope=myproject` silently
//! dropped every `global` rule. Set `pin_scopes = []` for the old
//! behaviour.
//!
//! `query` is accepted as an alias for `q`. Unknown parameters are
//! ignored rather than rejected — a host that appends a cache-buster
//! should still get its context.
//!
//! Before v1.3 this resource passed no query and emitted a hardcoded
//! empty `semantic` array, so the entire L4 layer was unreachable
//! through auto-context even though the docs advertised it. The
//! sections below are all live now.
//!
//! The output is JSON with four layer sections + a `total_tokens`
//! count; the agent's host renders it however it likes. `request`
//! echoes how the read was interpreted, including the scope set and
//! the layer `shares` in force; `layer_tokens` says where the budget
//! went.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;

use super::{Resource, ResourceContent, ResourceDescriptor, ResourceError};
use crate::memory::semantic::similarity_from_distance;
use crate::orchestrator::{ContextRequest, LayerShares, Orchestrator, TokenBudget};

/// Fixed URI — the no-parameter form, and what `resources/list`
/// advertises.
pub const URI: &str = "mneme://context";

/// Prefix the registry matches so parameterised reads
/// (`mneme://context?q=…`) route here too.
pub const URI_QUERY_PREFIX: &str = "mneme://context?";

/// RFC 6570 form advertised in `resources/templates/list`.
pub const URI_TEMPLATE: &str =
    "mneme://context{?q,scope,limit,kinds,exclude_kinds,max_tokens,max_chars}";

pub struct Context {
    orchestrator: Arc<Orchestrator>,
    budget: TokenBudget,
}

impl Context {
    pub fn new(orchestrator: Arc<Orchestrator>, budget: TokenBudget) -> Self {
        Self {
            orchestrator,
            budget,
        }
    }

    /// Turn `mneme://context?q=how%20do%20we%20deploy&scope=work` into
    /// a [`ContextRequest`].
    ///
    /// Deliberately lenient: a malformed `limit`, an unknown key, or a
    /// stray `&` yields a request that still assembles something
    /// useful rather than an error. The one thing we do reject is
    /// nothing — auto-context is the resource an agent reads
    /// unattended, and failing it closed would strand the session with
    /// no memory at all.
    fn parse_request(uri: &str) -> ContextRequest {
        let Some((_, raw_query)) = uri.split_once('?') else {
            return ContextRequest::default();
        };
        // Drop any fragment; it is not part of the query string.
        let raw_query = raw_query.split('#').next().unwrap_or("");

        let mut req = ContextRequest::default();
        for pair in raw_query.split('&').filter(|s| !s.is_empty()) {
            let (key, value) = match pair.split_once('=') {
                Some((k, v)) => (k, v),
                // A bare flag has no value to use; skip it.
                None => continue,
            };
            let decoded = percent_decode(value);
            if decoded.trim().is_empty() {
                continue;
            }
            match key {
                "q" | "query" => req.query = Some(decoded),
                "scope" => req.scope = split_scopes(&decoded),
                "limit" => req.semantic_limit = decoded.trim().parse::<usize>().ok(),
                "kinds" => req.kinds = split_kinds(&decoded),
                "exclude_kinds" => req.exclude_kinds = split_kinds(&decoded),
                _ => {}
            }
        }
        req
    }
}

/// Requested token budget from `max_tokens=N` / `max_chars=N`.
///
/// `max_chars` converts to `max(1, N/4)` tokens; with both present the
/// smaller wins. Values that are not positive integers (junk, `0`,
/// negatives, overflow) are ignored. The caller takes
/// `min(configured, requested)`, so this can only lower the budget.
fn parse_budget(uri: &str) -> Option<usize> {
    let (_, raw_query) = uri.split_once('?')?;
    let raw_query = raw_query.split('#').next().unwrap_or("");
    let mut tokens: Option<usize> = None;
    let mut chars: Option<usize> = None;
    for pair in raw_query.split('&').filter(|s| !s.is_empty()) {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        let parsed = percent_decode(value)
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|n| *n > 0);
        match (key, parsed) {
            ("max_tokens", Some(n)) => tokens = Some(n),
            ("max_chars", Some(n)) => chars = Some((n / 4).max(1)),
            _ => {}
        }
    }
    match (tokens, chars) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Split `scope=a,b` into its scope names: trimmed, blanks dropped,
/// duplicates removed, order kept. Deliberately nothing more — the
/// names are compared for equality against stored scopes, and running
/// them through a sanitiser would turn `a,b` into one scope `a-b`.
fn split_scopes(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for scope in s.split(',').map(str::trim).filter(|x| !x.is_empty()) {
        if !out.iter().any(|have| have == scope) {
            out.push(scope.to_owned());
        }
    }
    out
}

/// Split a comma-separated kind list, trimming blanks. Kinds are
/// free-form strings, so no validation beyond dropping empties.
fn split_kinds(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Minimal `application/x-www-form-urlencoded` decoder: `%XX` escapes
/// plus `+` for space.
///
/// Hand-rolled rather than pulling a URL crate for one call site — the
/// input is a single query-string value from a local MCP client, and
/// `percent-encoding` would be a new dependency in a tree we keep
/// deliberately small. Invalid escapes are passed through verbatim,
/// matching the lenient parsing contract above.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                match (hi, lo) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        i += 3;
                    }
                    _ => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    // A client that sent invalid UTF-8 through percent escapes gets
    // lossy replacement rather than a failed read.
    String::from_utf8_lossy(&out).into_owned()
}

#[async_trait]
impl Resource for Context {
    fn descriptor(&self) -> ResourceDescriptor {
        ResourceDescriptor {
            uri: URI,
            name: "context",
            description: "Auto-assembled context block: pinned procedural rules + \
                          working-session turns + recent episodic events, packed inside \
                          the configured token budget. Append `?q=<text>` to also fold in \
                          semantically-similar long-term memories and rank events by \
                          relevance to it, and `?scope=<name>` (or `?scope=a,b`) to restrict \
                          it to those scopes; pins of the always-on scopes (`global` by \
                          default) are still included. Auto-logged event kinds (`tool_call`, \
                          `tool_call_failed`, `session_start`, `session_end`) and `archived` \
                          events are hidden by default; `?kinds=a,b` includes only those \
                          kinds and `?exclude_kinds=a,b` hides more. Long event payloads are \
                          clipped and marked `truncated`. `?max_tokens=N` / `?max_chars=N` \
                          lower the token budget for this read (never raise it); the layer \
                          shares apply to the lowered budget.",
            mime_type: "application/json",
        }
    }

    async fn read(&self, uri: &str) -> Result<ResourceContent, ResourceError> {
        let req = Self::parse_request(uri);
        let requested = parse_budget(uri);
        let budget = TokenBudget {
            max_tokens: requested.map_or(self.budget.max_tokens, |r| r.min(self.budget.max_tokens)),
        };
        let ctx = self
            .orchestrator
            .build_context_with(&req, budget)
            .await
            .map_err(|e| ResourceError::Internal(format!("build_context: {e}")))?;

        let auto = self.orchestrator.auto_context();
        let shares = LayerShares::from_config(auto);
        let body = json!({
            "procedural": ctx.procedural.iter().map(|p| json!({
                "id": p.id.to_string(),
                "content": p.content,
                "tags": p.tags,
                "scope": p.scope,
                "created_at": p.created_at.to_rfc3339(),
            })).collect::<Vec<_>>(),
            // L1 working-session turns. The assembler has always
            // scored and budgeted these (WORKING_WEIGHT = 0.9); before
            // v1.3 the section was missing from this body, so their
            // tokens were charged against the budget while the content
            // itself never reached the agent.
            "working": ctx.working.iter().map(|t| json!({
                "role": t.role,
                "content": t.content,
                "at": t.at.to_rfc3339(),
            })).collect::<Vec<_>>(),
            "episodic": ctx.episodic.iter().map(|e| json!({
                "id": e.id.to_string(),
                "kind": e.kind,
                "scope": e.scope,
                // Clipped to `[auto_context] event_clip_chars` when
                // `truncated` is true; the budget was charged for
                // exactly this text.
                "payload": e.payload,
                "truncated": ctx.is_truncated(e.id),
                "tags": e.tags,
                // Lets clients (the Hermes hook) honour weighting that
                // agents apply themselves: an agent may down-weight or
                // mark low-signal events, and they should not take
                // startup space. Consolidation never changes the weight.
                "retrieval_weight": e.retrieval_weight,
                "last_accessed": e.last_accessed.to_rfc3339(),
                "created_at": e.created_at.to_rfc3339(),
            })).collect::<Vec<_>>(),
            // L4 semantic hits. Non-empty only when the read carried a
            // `?q=` seed. Field names match the `recall` tool's rows so
            // an agent can treat both surfaces identically.
            "semantic": ctx.semantic.iter().map(|h| {
                let mut row = json!({
                "id": h.item.id.to_string(),
                "content": h.item.content,
                "kind": h.item.kind.as_str(),
                "tags": h.item.tags,
                "scope": h.item.scope,
                "created_at": h.item.created_at.to_rfc3339(),
                // Last content edit; what L4 freshness is measured on.
                "updated_at": h.updated_at.to_rfc3339(),
                "score": h.score,
                "similarity": similarity_from_distance(h.score),
                // Similarity plus keyword evidence.
                "rank": h.rank,
                });
                if let Some(provenance) = h.provenance {
                    row["provenance"] = json!(provenance.as_str());
                }
                if let Some(source) = &h.source {
                    row["source"] = json!(source);
                }
                if let Some(relations) =
                    crate::mcp::tools::links::hit_relations_json(&h.relations, h.superseded_by)
                {
                    row["relations"] = relations;
                }
                row
            }).collect::<Vec<_>>(),
            // Echo what the read was interpreted as, so a caller can
            // tell "no semantic hits" from "no query supplied".
            "request": {
                "query": req.query,
                // The single requested scope, as before 1.6; `null`
                // for none or for several (see `scopes`).
                "scope": match req.scope.as_slice() {
                    [one] => Some(one.as_str()),
                    _ => None,
                },
                "scopes": req.scope,
                // Scopes whose pins are included whatever was asked
                // for. Only consulted when `scopes` is non-empty.
                "pin_scopes": auto.pin_scopes,
                "kinds": req.kinds,
                "exclude_kinds": req.exclude_kinds,
                // What the caller asked for; the budget in force is the
                // top-level `max_tokens`.
                "max_tokens": requested,
                "shares": {
                    "episodic_max": shares.episodic_max,
                    "semantic_min": shares.semantic_min,
                    "semantic_min_items": shares.semantic_min_items,
                    "working_max": shares.working_max,
                },
            },
            "layer_tokens": {
                "procedural": ctx.layer_tokens.procedural,
                "working": ctx.layer_tokens.working,
                "episodic": ctx.layer_tokens.episodic,
                "semantic": ctx.layer_tokens.semantic,
            },
            "total_tokens": ctx.total_tokens,
            "max_tokens": budget.max_tokens,
        });
        let text = serde_json::to_string(&body)
            .map_err(|e| ResourceError::Internal(format!("serialise: {e}")))?;
        Ok(ResourceContent {
            // Echo the URI the client asked for, per MCP — not the
            // canonical fixed form. A client correlating the response
            // to its request needs the parameters back.
            uri: uri.to_owned(),
            mime_type: "application/json",
            text,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embed::Embedder;
    use crate::embed::stub::StubEmbedder;
    use crate::memory::episodic::EpisodicStore;
    use crate::memory::procedural::ProceduralStore;
    use crate::memory::semantic::SemanticStore;
    use crate::orchestrator::TokenBudget;
    use crate::storage::Storage;
    use crate::storage::memory_impl::MemoryStorage;
    use tempfile::TempDir;

    fn fixture() -> (Context, TempDir) {
        let (ctx, tmp, _semantic) = fixture_with_semantic();
        (ctx, tmp)
    }

    /// Same fixture, but hands back the semantic store so a test can
    /// prefill L4 before reading the resource.
    fn fixture_with_semantic() -> (Context, TempDir, Arc<SemanticStore>) {
        let tmp = TempDir::new().unwrap();
        let backing: Arc<dyn Storage> = MemoryStorage::new();
        let embedder: Arc<dyn Embedder> = Arc::new(StubEmbedder::with_dim(4));
        let semantic =
            SemanticStore::open_disabled(tmp.path(), Arc::clone(&backing), embedder).unwrap();
        let procedural = Arc::new(ProceduralStore::open(tmp.path()).unwrap());
        let episodic = Arc::new(EpisodicStore::new(backing));
        let orch = Arc::new(Orchestrator::new(
            Arc::clone(&semantic),
            procedural,
            episodic,
        ));
        let budget = TokenBudget::for_tests(2000);
        (Context::new(orch, budget), tmp, semantic)
    }

    #[tokio::test]
    async fn empty_context_returns_valid_json() {
        let (ctx, _tmp) = fixture();
        let c = ctx.read("mneme://context").await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&c.text).unwrap();
        assert!(v["procedural"].as_array().unwrap().is_empty());
        assert!(v["episodic"].as_array().unwrap().is_empty());
        assert!(v["semantic"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn serialisation_shape_is_correct() {
        let (ctx, _tmp) = fixture();
        let c = ctx.read("mneme://context").await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&c.text).unwrap();
        assert!(v.get("procedural").is_some());
        assert!(v.get("episodic").is_some());
        assert!(v.get("semantic").is_some());
        assert!(v.get("total_tokens").is_some());
        assert!(v.get("max_tokens").is_some());
        assert_eq!(v["max_tokens"], 2000);
        assert_eq!(c.mime_type, "application/json");
        assert_eq!(c.uri, "mneme://context");
        // v1.3: the L1 section is emitted, not silently dropped.
        assert!(v.get("working").is_some(), "missing `working` section");
    }

    // ---------- query-parameter parsing ----------

    #[test]
    fn parse_request_bare_uri_is_default() {
        assert_eq!(
            Context::parse_request("mneme://context"),
            ContextRequest::default()
        );
    }

    #[test]
    fn parse_request_reads_q_scope_and_limit() {
        let req = Context::parse_request("mneme://context?q=deploy&scope=work&limit=5");
        assert_eq!(req.query.as_deref(), Some("deploy"));
        assert_eq!(req.scope, vec!["work".to_owned()]);
        assert_eq!(req.semantic_limit, Some(5));
    }

    #[test]
    fn parse_request_accepts_query_alias_and_percent_escapes() {
        let req = Context::parse_request("mneme://context?query=how%20do%20we%20deploy%3F");
        assert_eq!(req.query.as_deref(), Some("how do we deploy?"));
        // `+` is the form-encoded space.
        let req = Context::parse_request("mneme://context?q=two+words");
        assert_eq!(req.query.as_deref(), Some("two words"));
    }

    /// Auto-context is read unattended; a malformed parameter must
    /// degrade rather than fail the read and strand the session with no
    /// memory at all.
    #[test]
    fn parse_request_is_lenient_about_junk() {
        let req =
            Context::parse_request("mneme://context?limit=abc&unknown=1&bareflag&=&q=real#frag");
        assert_eq!(req.semantic_limit, None, "unparseable limit is ignored");
        assert_eq!(req.query.as_deref(), Some("real"));
        assert!(req.scope.is_empty());
    }

    #[test]
    fn parse_request_reads_kinds_and_exclude_kinds() {
        let req = Context::parse_request(
            "mneme://context?kinds=decision,%20summary,,&exclude_kinds=note%2Cobservation",
        );
        assert_eq!(req.kinds, vec!["decision", "summary"]);
        assert_eq!(req.exclude_kinds, vec!["note", "observation"]);
        let req = Context::parse_request("mneme://context?kinds=&exclude_kinds=,");
        assert!(req.kinds.is_empty());
        assert!(req.exclude_kinds.is_empty());
    }

    #[test]
    fn template_advertises_the_kind_filters_and_budget() {
        assert!(URI_TEMPLATE.contains("kinds"));
        assert!(URI_TEMPLATE.contains("exclude_kinds"));
        assert!(URI_TEMPLATE.contains("max_tokens"));
        assert!(URI_TEMPLATE.contains("max_chars"));
    }

    #[test]
    fn parse_budget_reads_tokens_and_chars_and_takes_the_smaller() {
        assert_eq!(parse_budget("mneme://context"), None);
        assert_eq!(parse_budget("mneme://context?max_tokens=700"), Some(700));
        assert_eq!(parse_budget("mneme://context?max_chars=2000"), Some(500));
        assert_eq!(parse_budget("mneme://context?max_chars=3"), Some(1));
        assert_eq!(
            parse_budget("mneme://context?max_tokens=700&max_chars=2000"),
            Some(500)
        );
        assert_eq!(
            parse_budget("mneme://context?max_chars=8000&max_tokens=300#frag"),
            Some(300)
        );
    }

    #[test]
    fn parse_budget_ignores_junk() {
        for uri in [
            "mneme://context?max_tokens=0",
            "mneme://context?max_tokens=-5",
            "mneme://context?max_tokens=abc",
            "mneme://context?max_chars=&max_tokens",
            "mneme://context?max_chars=99999999999999999999999999",
        ] {
            assert_eq!(parse_budget(uri), None, "{uri}");
        }
        // A junk value does not mask a valid one.
        assert_eq!(
            parse_budget("mneme://context?max_tokens=junk&max_chars=400"),
            Some(100)
        );
    }

    #[tokio::test]
    async fn max_chars_lowers_the_budget_and_layers_share_it() {
        use crate::memory::semantic::MemoryKind;
        let tmp = TempDir::new().unwrap();
        let backing: Arc<dyn Storage> = MemoryStorage::new();
        let embedder: Arc<dyn Embedder> = Arc::new(StubEmbedder::with_dim(4));
        let semantic =
            SemanticStore::open_disabled(tmp.path(), Arc::clone(&backing), embedder).unwrap();
        let procedural = Arc::new(ProceduralStore::open(tmp.path()).unwrap());
        let episodic = Arc::new(EpisodicStore::new(backing));
        for i in 0..8 {
            semantic
                .remember(
                    &format!("budget topic memory number {i}: {}", "detail ".repeat(20)),
                    MemoryKind::Fact,
                    vec![],
                    "global".into(),
                )
                .await
                .unwrap();
            episodic
                .record(
                    "decision",
                    "global",
                    &format!(
                        "{{\"content\":\"budget topic event number {i}: {}\"}}",
                        "detail ".repeat(20)
                    ),
                )
                .await
                .unwrap();
        }
        let orch = Arc::new(Orchestrator::new(semantic, procedural, episodic));
        let ctx = Context::new(orch, TokenBudget::for_tests(2000));

        let v = read_json(&ctx, "mneme://context?q=budget%20topic&max_chars=2000").await;
        assert_eq!(v["max_tokens"], 500);
        assert_eq!(v["request"]["max_tokens"], 500);
        assert!(v["total_tokens"].as_u64().unwrap() <= 500, "{v}");
        assert!(!v["semantic"].as_array().unwrap().is_empty());
        assert!(!v["episodic"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn max_tokens_cannot_raise_the_budget() {
        let (ctx, _tmp) = fixture();
        let v = read_json(&ctx, "mneme://context?max_tokens=999999").await;
        assert_eq!(v["max_tokens"], 2000);
        assert_eq!(v["request"]["max_tokens"], 999_999);
        let v = read_json(&ctx, "mneme://context?max_chars=99999999").await;
        assert_eq!(v["max_tokens"], 2000);
        let v = read_json(&ctx, "mneme://context").await;
        assert_eq!(v["max_tokens"], 2000);
        assert!(v["request"]["max_tokens"].is_null());
    }

    #[test]
    fn parse_request_ignores_blank_values() {
        let req = Context::parse_request("mneme://context?q=&scope=%20");
        assert_eq!(req.query, None);
        assert!(req.scope.is_empty());
    }

    #[test]
    fn percent_decode_passes_through_invalid_escapes() {
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz"), "%zz");
        assert_eq!(percent_decode("a%2Fb"), "a/b");
    }

    // ---------- semantic fold-in ----------

    /// The headline v1.3 fix: before this, `read` passed no query and
    /// emitted a hardcoded `"semantic": []`, so nothing an agent ever
    /// `remember`ed could reach auto-context.
    #[tokio::test]
    async fn query_parameter_folds_in_semantic_hits() {
        use crate::memory::semantic::MemoryKind;
        let (ctx, _tmp, semantic) = fixture_with_semantic();
        let id = semantic
            .remember(
                "we deploy with flyctl, never docker push",
                MemoryKind::Decision,
                vec![],
                "global".into(),
            )
            .await
            .unwrap();

        let c = ctx
            .read("mneme://context?q=how%20do%20we%20deploy")
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&c.text).unwrap();
        let sem = v["semantic"].as_array().unwrap();
        assert_eq!(sem.len(), 1, "semantic section should carry the memory");
        assert_eq!(sem[0]["id"], id.to_string());
        assert_eq!(sem[0]["kind"], "decision");
        assert!(sem[0].get("similarity").is_some());
        // The echoed request lets a caller distinguish "no hits" from
        // "no query supplied".
        assert_eq!(v["request"]["query"], "how do we deploy");
    }

    #[tokio::test]
    async fn episodic_rows_carry_retrieval_weight() {
        let tmp = TempDir::new().unwrap();
        let backing: Arc<dyn Storage> = MemoryStorage::new();
        let embedder: Arc<dyn Embedder> = Arc::new(StubEmbedder::with_dim(4));
        let semantic =
            SemanticStore::open_disabled(tmp.path(), Arc::clone(&backing), embedder).unwrap();
        let procedural = Arc::new(ProceduralStore::open(tmp.path()).unwrap());
        let episodic = Arc::new(EpisodicStore::new(backing));
        episodic
            .record_weighted("decision", "global", "{\"content\":\"x\"}", 0.6)
            .await
            .unwrap();
        let orch = Arc::new(Orchestrator::new(semantic, procedural, episodic));
        let ctx = Context::new(orch, TokenBudget::for_tests(2000));

        let c = ctx.read("mneme://context").await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&c.text).unwrap();
        let rows = v["episodic"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        let w = rows[0]["retrieval_weight"].as_f64().unwrap();
        assert!((w - 0.6).abs() < 1e-6, "weight was {w}");
    }

    #[tokio::test]
    async fn bare_read_leaves_semantic_empty() {
        use crate::memory::semantic::MemoryKind;
        let (ctx, _tmp, semantic) = fixture_with_semantic();
        semantic
            .remember(
                "something memorable",
                MemoryKind::Fact,
                vec![],
                "global".into(),
            )
            .await
            .unwrap();

        let c = ctx.read("mneme://context").await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&c.text).unwrap();
        assert!(
            v["semantic"].as_array().unwrap().is_empty(),
            "a read with no query has nothing to be similar to"
        );
        assert!(v["request"]["query"].is_null());
    }

    #[tokio::test]
    async fn scope_parameter_filters_semantic_hits() {
        use crate::memory::semantic::MemoryKind;
        let (ctx, _tmp, semantic) = fixture_with_semantic();
        semantic
            .remember(
                "shared topic in work",
                MemoryKind::Fact,
                vec![],
                "work".into(),
            )
            .await
            .unwrap();
        semantic
            .remember(
                "shared topic in personal",
                MemoryKind::Fact,
                vec![],
                "personal".into(),
            )
            .await
            .unwrap();

        let c = ctx
            .read("mneme://context?q=shared%20topic&scope=work")
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&c.text).unwrap();
        let sem = v["semantic"].as_array().unwrap();
        assert_eq!(sem.len(), 1);
        assert_eq!(sem[0]["scope"], "work");
    }

    async fn kind_fixture() -> (Context, TempDir) {
        let tmp = TempDir::new().unwrap();
        let backing: Arc<dyn Storage> = MemoryStorage::new();
        let embedder: Arc<dyn Embedder> = Arc::new(StubEmbedder::with_dim(4));
        let semantic =
            SemanticStore::open_disabled(tmp.path(), Arc::clone(&backing), embedder).unwrap();
        let procedural = Arc::new(ProceduralStore::open(tmp.path()).unwrap());
        let episodic = Arc::new(EpisodicStore::new(backing));
        for kind in ["tool_call", "tool_call_failed", "decision", "summary"] {
            episodic
                .record(kind, "work", "{\"content\":\"x\"}")
                .await
                .unwrap();
        }
        let orch = Arc::new(Orchestrator::new(semantic, procedural, episodic));
        (Context::new(orch, TokenBudget::for_tests(2000)), tmp)
    }

    async fn episodic_kinds(ctx: &Context, uri: &str) -> Vec<String> {
        let c = ctx.read(uri).await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&c.text).unwrap();
        let mut kinds: Vec<String> = v["episodic"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["kind"].as_str().unwrap().to_owned())
            .collect();
        kinds.sort();
        kinds
    }

    #[tokio::test]
    async fn default_read_has_no_tool_call_events() {
        let (ctx, _tmp) = kind_fixture().await;
        assert_eq!(
            episodic_kinds(&ctx, "mneme://context").await,
            vec!["decision", "summary"]
        );
    }

    #[tokio::test]
    async fn kinds_parameter_returns_the_requested_kinds() {
        let (ctx, _tmp) = kind_fixture().await;
        assert_eq!(
            episodic_kinds(&ctx, "mneme://context?kinds=tool_call").await,
            vec!["tool_call"]
        );
        // The echoed request shows how the read was interpreted.
        let c = ctx.read("mneme://context?kinds=tool_call").await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&c.text).unwrap();
        assert_eq!(v["request"]["kinds"], serde_json::json!(["tool_call"]));
    }

    #[tokio::test]
    async fn exclude_kinds_parameter_hides_decisions() {
        let (ctx, _tmp) = kind_fixture().await;
        assert_eq!(
            episodic_kinds(&ctx, "mneme://context?exclude_kinds=decision").await,
            vec!["summary"]
        );
    }

    /// MCP correlates a `resources/read` reply to its request by URI,
    /// so the parameterised form must come back, not the canonical one.
    #[tokio::test]
    async fn read_echoes_the_requested_uri() {
        let (ctx, _tmp) = fixture();
        let uri = "mneme://context?q=anything&scope=work";
        let c = ctx.read(uri).await.unwrap();
        assert_eq!(c.uri, uri);
    }

    // ---------- multi-scope, pins, shares (1.6) ----------

    #[test]
    fn parse_request_splits_scope_on_commas() {
        let req = Context::parse_request("mneme://context?scope=a,b");
        assert_eq!(req.scope, vec!["a".to_owned(), "b".to_owned()]);
        // Percent-encoded comma, padding, blanks and repeats.
        let req = Context::parse_request("mneme://context?scope=%20a%20%2C,b%2Ca,");
        assert_eq!(req.scope, vec!["a".to_owned(), "b".to_owned()]);
        // Names are compared verbatim, never sanitised into one scope.
        let req = Context::parse_request("mneme://context?scope=My%20Proj,global");
        assert_eq!(req.scope, vec!["My Proj".to_owned(), "global".to_owned()]);
    }

    struct ScopedFixture {
        ctx: Context,
        _tmp: TempDir,
    }

    /// Pins in `global`, `a`, `b` and `c`; one memory and one event in
    /// each of `a`, `b`, `c`. `pin_scopes` is the config under test.
    async fn scoped_fixture(pin_scopes: Option<Vec<String>>) -> ScopedFixture {
        use crate::memory::semantic::MemoryKind;
        let tmp = TempDir::new().unwrap();
        let backing: Arc<dyn Storage> = MemoryStorage::new();
        let embedder: Arc<dyn Embedder> = Arc::new(StubEmbedder::with_dim(4));
        let semantic =
            SemanticStore::open_disabled(tmp.path(), Arc::clone(&backing), embedder).unwrap();
        let procedural = Arc::new(ProceduralStore::open(tmp.path()).unwrap());
        let episodic = Arc::new(EpisodicStore::new(backing));
        for scope in ["global", "a", "b", "c"] {
            procedural
                .pin(format!("rule for {scope}"), vec![], scope.into())
                .await
                .unwrap();
        }
        for scope in ["a", "b", "c"] {
            semantic
                .remember(
                    &format!("shared topic in {scope}"),
                    MemoryKind::Fact,
                    vec![],
                    scope.into(),
                )
                .await
                .unwrap();
            episodic
                .record(
                    "decision",
                    scope,
                    &format!("{{\"content\":\"{scope} work log\"}}"),
                )
                .await
                .unwrap();
        }
        let mut orch = Orchestrator::new(semantic, procedural, episodic);
        if let Some(pin_scopes) = pin_scopes {
            orch = orch.with_auto_context(crate::config::AutoContextConfig {
                pin_scopes,
                ..Default::default()
            });
        }
        ScopedFixture {
            ctx: Context::new(Arc::new(orch), TokenBudget::for_tests(2000)),
            _tmp: tmp,
        }
    }

    fn scopes_of(v: &serde_json::Value, layer: &str) -> Vec<String> {
        let mut out: Vec<String> = v[layer]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["scope"].as_str().unwrap().to_owned())
            .collect();
        out.sort();
        out
    }

    async fn read_json(ctx: &Context, uri: &str) -> serde_json::Value {
        serde_json::from_str(&ctx.read(uri).await.unwrap().text).unwrap()
    }

    #[tokio::test]
    async fn two_scopes_return_both_plus_global_pins() {
        let f = scoped_fixture(None).await;
        let v = read_json(&f.ctx, "mneme://context?q=shared%20topic&scope=a,b").await;
        assert_eq!(scopes_of(&v, "procedural"), vec!["a", "b", "global"]);
        assert_eq!(scopes_of(&v, "episodic"), vec!["a", "b"]);
        assert_eq!(scopes_of(&v, "semantic"), vec!["a", "b"]);
        assert_eq!(v["request"]["scopes"], serde_json::json!(["a", "b"]));
        assert_eq!(v["request"]["scope"], serde_json::Value::Null);
        assert_eq!(v["request"]["pin_scopes"], serde_json::json!(["global"]));
    }

    /// The documented 1.6 behaviour change: one scope now also brings
    /// the global pins.
    #[tokio::test]
    async fn a_single_scope_also_returns_global_pins() {
        let f = scoped_fixture(None).await;
        let v = read_json(&f.ctx, "mneme://context?scope=a").await;
        assert_eq!(scopes_of(&v, "procedural"), vec!["a", "global"]);
        assert_eq!(scopes_of(&v, "episodic"), vec!["a"]);
        assert_eq!(v["request"]["scope"], "a");
        assert_eq!(v["request"]["scopes"], serde_json::json!(["a"]));
    }

    #[tokio::test]
    async fn empty_pin_scopes_restores_the_old_scoping() {
        let f = scoped_fixture(Some(vec![])).await;
        let v = read_json(&f.ctx, "mneme://context?scope=a").await;
        assert_eq!(scopes_of(&v, "procedural"), vec!["a"]);
    }

    #[tokio::test]
    async fn no_scope_is_unchanged_and_returns_everything() {
        let f = scoped_fixture(None).await;
        let v = read_json(&f.ctx, "mneme://context?q=shared%20topic").await;
        assert_eq!(scopes_of(&v, "procedural"), vec!["a", "b", "c", "global"]);
        assert_eq!(scopes_of(&v, "episodic"), vec!["a", "b", "c"]);
        assert_eq!(scopes_of(&v, "semantic"), vec!["a", "b", "c"]);
        assert_eq!(v["request"]["scopes"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn request_echo_reports_shares_and_layer_tokens() {
        let f = scoped_fixture(None).await;
        let v = read_json(&f.ctx, "mneme://context?q=shared%20topic").await;
        let shares = &v["request"]["shares"];
        assert!((shares["episodic_max"].as_f64().unwrap() - 0.35).abs() < 1e-6);
        assert!((shares["semantic_min"].as_f64().unwrap() - 0.30).abs() < 1e-6);
        assert!((shares["working_max"].as_f64().unwrap() - 0.05).abs() < 1e-6);
        assert_eq!(shares["semantic_min_items"], 5);
        let t = &v["layer_tokens"];
        let sum: u64 = ["procedural", "working", "episodic", "semantic"]
            .iter()
            .map(|k| t[k].as_u64().unwrap())
            .sum();
        assert_eq!(sum, v["total_tokens"].as_u64().unwrap());
        assert!(t["semantic"].as_u64().unwrap() > 0);
    }

    #[tokio::test]
    async fn long_events_are_clipped_and_flagged() {
        let tmp = TempDir::new().unwrap();
        let backing: Arc<dyn Storage> = MemoryStorage::new();
        let embedder: Arc<dyn Embedder> = Arc::new(StubEmbedder::with_dim(4));
        let semantic =
            SemanticStore::open_disabled(tmp.path(), Arc::clone(&backing), embedder).unwrap();
        let procedural = Arc::new(ProceduralStore::open(tmp.path()).unwrap());
        let episodic = Arc::new(EpisodicStore::new(backing));
        let long = serde_json::json!({ "content": "detail ".repeat(200) }).to_string();
        episodic.record("summary", "p", &long).await.unwrap();
        episodic
            .record("decision", "p", "{\"content\":\"short\"}")
            .await
            .unwrap();
        episodic
            .record("archived", "p", "{\"content\":\"old news\"}")
            .await
            .unwrap();
        episodic
            .record_weighted("lesson", "p", "{\"content\":\"low signal\"}", 0.2)
            .await
            .unwrap();
        let orch = Arc::new(Orchestrator::new(semantic, procedural, episodic));
        let ctx = Context::new(orch, TokenBudget::for_tests(2000));

        let v = read_json(&ctx, "mneme://context").await;
        let rows = v["episodic"].as_array().unwrap();
        // `archived` and the weight-0.2 event are dropped server-side.
        assert_eq!(rows.len(), 2);
        for row in rows {
            let payload = row["payload"].as_str().unwrap();
            if row["kind"] == "summary" {
                assert_eq!(row["truncated"], true);
                assert!(payload.chars().count() <= 400);
                // Still parseable by a client that reads `content`.
                let inner: serde_json::Value = serde_json::from_str(payload).unwrap();
                assert!(inner["content"].as_str().unwrap().ends_with('…'));
            } else {
                assert_eq!(row["truncated"], false);
            }
        }
        assert!(v["layer_tokens"]["episodic"].as_u64().unwrap() <= 110);

        // Naming the kind opts back in.
        assert_eq!(
            episodic_kinds(&ctx, "mneme://context?kinds=archived").await,
            vec!["archived"]
        );
    }
}
