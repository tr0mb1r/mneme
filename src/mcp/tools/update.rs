//! `update` — Phase 6. Edits an existing memory in place.
//!
//! Distinct from `forget` + `remember`: it preserves the original
//! `created_at`, keeps the same id, and (when `content` changes)
//! re-embeds via a single `VectorReplace` so search returns the new
//! vector immediately — no transient window where both vectors are
//! live in the HNSW.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use ulid::Ulid;

use super::secret_guard::{self, Guard};
use super::size_tier::{self, DEFAULT_MAX_CHARS, Tier};
use super::{Tool, ToolAnnotations, ToolDescriptor, ToolError, ToolResult, links};
use crate::config::SecretsMode;
use crate::ids::MemoryId;
use crate::memory::episodic::EpisodicStore;
use crate::memory::procedural::{PinPatch, ProceduralStore};
use crate::memory::semantic::{MemoryStatus, SemanticStore, UpdatePatch};

const DESCRIPTION: &str = "Edit an existing memory in place. Provide \
`id` and any subset of `content`, `kind`, `tags`, `scope`, `status` — \
only supplied fields change. Use this when the user revises a fact, narrows \
a preference, or re-classifies a memory; do NOT use this for \
unrelated information (call `remember` for new memories instead). \
Re-embedding happens automatically when `content` changes. Pass \
`supersedes` to mark older memories as replaced by this one (for \
example after `remember` reported a close existing memory): they stay \
readable by id but drop out of `recall` and auto-context. Pass \
`status: archived` for a memory that is no longer current but worth \
keeping: it leaves auto-context and default `recall`, and comes back \
with `recall(include_archived: true)`, `export`, or `status: active`. \
Pass `relations` to say this memory `refines` or `contradicts` an older \
one (which then ranks below it in `recall`, still findable) or what it is \
`evidence_for`; relations are added, never removed, by an update. \
`provenance` and `source` record how the fact is known. \
Also edits a pinned rule (from `pin`) in place: pass its id with \
`content`, `tags` and/or `scope`; the id is kept, and the reply's \
`_meta.previous` holds the old values. Other fields don't apply to pins.";

pub struct Update {
    store: Arc<SemanticStore>,
    /// Hard ceiling on replacement content length; updates above
    /// this are rejected with `memory_too_large` (release-planning
    /// v2.1 §5.4). Mirrors `remember`'s ceiling so the contract is
    /// uniform across writes.
    max_chars: usize,
    /// `[guardrails] secrets`.
    secrets: SecretsMode,
    /// For checking that an `evidence_for` id names a stored event.
    episodic: Option<Arc<EpisodicStore>>,
    /// When set, an id that names a pinned rule (L0) is edited in
    /// place instead of being looked up in the semantic store.
    procedural: Option<Arc<ProceduralStore>>,
}

impl Update {
    pub fn new(store: Arc<SemanticStore>) -> Self {
        Self {
            store,
            max_chars: DEFAULT_MAX_CHARS,
            secrets: SecretsMode::default(),
            episodic: None,
            procedural: None,
        }
    }

    /// Attach the episodic store so `relations` can cite an event.
    pub fn with_episodic(mut self, episodic: Arc<EpisodicStore>) -> Self {
        self.episodic = Some(episodic);
        self
    }

    /// Attach the procedural store so `update` can edit pins.
    pub fn with_procedural(mut self, procedural: Arc<ProceduralStore>) -> Self {
        self.procedural = Some(procedural);
        self
    }

    /// Edit a pinned rule in place. `content`, `tags` and `scope` are
    /// already parsed (and `content` size/secret-checked) by `invoke`.
    async fn update_pin(
        &self,
        proc: &ProceduralStore,
        memory_id: MemoryId,
        args: &Value,
        patch: PinPatch,
        content_tier: Option<(Tier, usize)>,
        secret_advisory: Option<Value>,
    ) -> Result<ToolResult, ToolError> {
        const NOT_FOR_PINS: [&str; 7] = [
            "kind",
            "type",
            "status",
            "supersedes",
            "relations",
            "provenance",
            "source",
        ];
        for field in NOT_FOR_PINS {
            if args.get(field).is_some_and(|v| !v.is_null()) {
                return Err(ToolError::InvalidArguments(format!(
                    "`{field}` does not apply to a pinned rule (L0); a pin takes `content`, `tags` and `scope`"
                )));
            }
        }
        let content_changed = patch.content.is_some();
        let prev = proc
            .edit(memory_id, patch)
            .await
            .map_err(|e| ToolError::Internal(format!("update failed: {e}")))?;
        let Some(prev) = prev else {
            return Ok(secret_guard::attach_meta(
                ToolResult::text(format!("no such memory {memory_id}")),
                secret_advisory,
            ));
        };
        let mut meta = match content_tier
            .filter(|_| content_changed)
            .and_then(|(tier, len)| size_tier::success_meta(tier, len, self.max_chars))
        {
            Some(Value::Object(m)) => m,
            _ => serde_json::Map::new(),
        };
        meta.insert("layer".into(), json!("procedural"));
        meta.insert(
            "previous".into(),
            json!({
                "content": prev.content,
                "tags": prev.tags,
                "scope": prev.scope,
            }),
        );
        let result = ToolResult::text(format!("updated pin {memory_id}"))
            .with_meta(Value::Object(meta))
            .with_id(memory_id);
        Ok(secret_guard::attach(result, secret_advisory, memory_id))
    }

    /// Override the over-limit ceiling. Mirrors `Remember::with_max_chars`.
    pub fn with_max_chars(mut self, max_chars: usize) -> Self {
        self.max_chars = max_chars;
        self
    }

    /// Set `[guardrails] secrets`. Defaults to `reject`, so fixtures
    /// that never call this still get the guard.
    pub fn with_secret_guard(mut self, mode: SecretsMode) -> Self {
        self.secrets = mode;
        self
    }
}

#[async_trait]
impl Tool for Update {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "update",
            title: "Update a memory",
            annotations: ToolAnnotations::destructive(),
            description: DESCRIPTION,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Memory ULID." },
                    "content": { "type": "string", "description": "Replacement text. Triggers re-embedding." },
                    "kind": {
                        "type": "string",
                        "enum": ["fact", "decision", "preference", "conversation"],
                        "description": "Replacement memory kind."
                    },
                    "type": {
                        "type": "string",
                        "enum": ["fact", "decision", "preference", "conversation"],
                        "description": "Alias of `kind` (the older name). Pass one or the other."
                    },
                    "tags": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Replacement tag list. Pass [] to clear."
                    },
                    "scope": { "type": "string", "description": "Replacement scope." },
                    "status": {
                        "type": "string",
                        "enum": ["active", "archived"],
                        "description": "`archived` hides the memory from auto-context and default recall without deleting it; `active` restores it."
                    },
                    "supersedes": {
                        "oneOf": [
                            { "type": "string" },
                            { "type": "array", "items": { "type": "string" } }
                        ],
                        "description": "Id (or ids) of older memories this one replaces."
                    },
                    "relations": links::relations_schema(),
                    "provenance": links::provenance_schema().0,
                    "source": links::provenance_schema().1
                },
                "required": ["id"]
            }),
        }
    }

    async fn invoke(&self, args: Value) -> Result<ToolResult, ToolError> {
        let id_str = args
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidArguments("`id` is required".into()))?;
        let ulid = Ulid::from_string(id_str)
            .map_err(|e| ToolError::InvalidArguments(format!("`id` is not a valid ULID: {e}")))?;
        let memory_id = MemoryId(ulid);

        let content = match args.get("content") {
            None => None,
            Some(Value::String(s)) => {
                if s.trim().is_empty() {
                    return Err(ToolError::InvalidArguments(
                        "`content` must not be empty".into(),
                    ));
                }
                Some(s.clone())
            }
            Some(_) => {
                return Err(ToolError::InvalidArguments(
                    "`content` must be a string".into(),
                ));
            }
        };

        // Size-tier check on replacement content only — metadata-only
        // updates (kind/tags/scope) bypass the check entirely. Done
        // before the storage call so we don't waste a re-embed on
        // content that's about to be rejected (§5.5).
        let content_tier = match &content {
            Some(s) => {
                let len = size_tier::count_chars(s);
                let tier = size_tier::classify(len, self.max_chars);
                if tier == Tier::OverLimit {
                    let (text, meta) = size_tier::rejection(len, self.max_chars);
                    tracing::warn!(
                        tool = "update",
                        content_chars = len,
                        max_chars = self.max_chars,
                        "rejected: content over size limit"
                    );
                    return Ok(ToolResult::text(text).with_error().with_meta(meta));
                }
                Some((tier, len))
            }
            None => None,
        };

        // Secret guard: only when replacement content is present, and
        // after the size gate so oversized content is rejected for its
        // size without being regex-scanned first.
        let secret_advisory = match &content {
            Some(s) => match secret_guard::guard_text(self.secrets, s)? {
                Guard::Reject(r) => return Ok(r),
                g => g.into_advisory(),
            },
            None => None,
        };

        // `kind`, or its alias `type`; both set and different is an error.
        let kind = super::parse_kind_arg(&args)?;

        let tags = match args.get("tags") {
            None => None,
            Some(Value::Array(arr)) => Some(
                arr.iter()
                    .map(|v| {
                        v.as_str().map(|s| s.to_owned()).ok_or_else(|| {
                            ToolError::InvalidArguments("`tags` must be strings".into())
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            ),
            Some(_) => {
                return Err(ToolError::InvalidArguments(
                    "`tags` must be an array of strings".into(),
                ));
            }
        };

        let scope = match args.get("scope") {
            None => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => {
                return Err(ToolError::InvalidArguments(
                    "`scope` must be a string".into(),
                ));
            }
        };

        let status = match args.get("status") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(MemoryStatus::parse(s).ok_or_else(|| {
                ToolError::InvalidArguments("`status` must be \"active\" or \"archived\"".into())
            })?),
            Some(_) => {
                return Err(ToolError::InvalidArguments(
                    "`status` must be a string".into(),
                ));
            }
        };

        if let Some(proc) = &self.procedural
            && proc
                .get(memory_id)
                .map_err(|e| ToolError::Internal(format!("update failed: {e}")))?
                .is_some()
        {
            let scope = match scope {
                Some(s) => {
                    let s = s.trim().to_owned();
                    if s.is_empty() {
                        return Err(ToolError::InvalidArguments(
                            "`scope` must not be empty".into(),
                        ));
                    }
                    Some(s)
                }
                None => None,
            };
            let patch = PinPatch {
                content: content.map(|c| c.trim().to_owned()),
                tags,
                scope,
            };
            return self
                .update_pin(proc, memory_id, &args, patch, content_tier, secret_advisory)
                .await;
        }

        let supersedes = super::parse_supersedes(args.get("supersedes"))?;
        if supersedes.contains(&memory_id) {
            return Err(ToolError::InvalidArguments(
                "`supersedes` must not include the memory being updated".into(),
            ));
        }
        for old in &supersedes {
            let exists = self
                .store
                .get(*old)
                .await
                .map_err(|e| ToolError::Internal(format!("update failed: {e}")))?
                .is_some();
            if !exists {
                return Err(ToolError::InvalidArguments(format!(
                    "`supersedes`: no memory with id {old}"
                )));
            }
        }

        let relations = links::parse_relations(
            args.get("relations"),
            &self.store,
            self.episodic.as_deref(),
            Some(memory_id),
        )
        .await?;
        let provenance = links::parse_provenance(&args)?;

        let patch = UpdatePatch {
            content,
            kind,
            tags,
            scope,
            status,
        };

        let existed = self
            .store
            .update(memory_id, patch)
            .await
            .map_err(|e| ToolError::Internal(format!("update failed: {e}")))?;

        if let Some((Tier::Warning, len)) = content_tier {
            tracing::info!(
                content_len = len,
                limit = self.max_chars,
                memory_id = %memory_id,
                "update: replacement content is large (warning tier)"
            );
        }

        if existed {
            for old in &supersedes {
                self.store
                    .supersede(*old, memory_id)
                    .await
                    .map_err(|e| ToolError::Internal(format!("supersede {old} failed: {e}")))?;
            }
            links::apply(&self.store, memory_id, &relations, provenance.as_ref()).await?;
        }

        let mut text = if existed {
            match status {
                Some(MemoryStatus::Archived) => format!("updated memory {memory_id} (archived)"),
                Some(MemoryStatus::Active) => format!("updated memory {memory_id} (active)"),
                None => format!("updated memory {memory_id}"),
            }
        } else {
            format!("no such memory {memory_id}")
        };
        if existed && !supersedes.is_empty() {
            let ids: Vec<String> = supersedes.iter().map(ToString::to_string).collect();
            text.push_str(&format!(" (supersedes {})", ids.join(", ")));
        }
        if existed && !relations.is_empty() {
            text.push_str(&format!(" ({})", links::summary(&relations)));
        }
        let mut result = ToolResult::text(text);
        // Only attach an advisory/warning if the update actually
        // landed and the content was the field changing — no point
        // in advising on a no-op or a metadata-only patch.
        if existed
            && let Some((tier, len)) = content_tier
            && let Some(meta) = size_tier::success_meta(tier, len, self.max_chars)
        {
            result = result.with_meta(meta);
        }
        // The advisory rides in `_meta` whenever the scan matched, even
        // for an unknown id: the dispatcher keys its `tool_call`
        // content redaction on it, and the flagged text is still in the
        // arguments. The "forget <id>" note only makes sense when
        // something was stored.
        Ok(if existed {
            secret_guard::attach(result.with_id(memory_id), secret_advisory, memory_id)
        } else {
            secret_guard::attach_meta(result, secret_advisory)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embed::Embedder;
    use crate::embed::stub::StubEmbedder;
    use crate::memory::semantic::{MemoryKind, RecallFilters};
    use crate::storage::memory_impl::MemoryStorage;
    use tempfile::TempDir;

    fn store(tmp: &TempDir) -> Arc<SemanticStore> {
        let storage = MemoryStorage::new();
        let embedder: Arc<dyn Embedder> = Arc::new(StubEmbedder::with_dim(4));
        SemanticStore::open_disabled(tmp.path(), storage, embedder).unwrap()
    }

    #[tokio::test]
    async fn missing_id_is_invalid() {
        let tmp = TempDir::new().unwrap();
        let u = Update::new(store(&tmp));
        let err = u.invoke(json!({})).await.unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(_)));
    }

    #[tokio::test]
    async fn invalid_ulid_is_invalid() {
        let tmp = TempDir::new().unwrap();
        let u = Update::new(store(&tmp));
        let err = u
            .invoke(json!({ "id": "not-a-ulid", "content": "x" }))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(_)));
    }

    #[tokio::test]
    async fn unknown_id_returns_no_such_memory() {
        let tmp = TempDir::new().unwrap();
        let u = Update::new(store(&tmp));
        let res = u
            .invoke(json!({ "id": "01H0000000000000000000000Z", "content": "hi" }))
            .await
            .unwrap();
        let text = match &res.content[0] {
            crate::mcp::tools::ContentBlock::Text(t) => t.clone(),
        };
        assert!(text.starts_with("no such memory"));
    }

    #[tokio::test]
    async fn empty_content_rejected() {
        let tmp = TempDir::new().unwrap();
        let s = store(&tmp);
        let id = s
            .remember("hi", MemoryKind::Fact, vec![], "personal".into())
            .await
            .unwrap();
        let u = Update::new(Arc::clone(&s));
        let err = u
            .invoke(json!({ "id": id.to_string(), "content": "   " }))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(_)));
    }

    #[tokio::test]
    async fn unknown_type_rejected() {
        let tmp = TempDir::new().unwrap();
        let s = store(&tmp);
        let id = s
            .remember("hi", MemoryKind::Fact, vec![], "personal".into())
            .await
            .unwrap();
        let u = Update::new(Arc::clone(&s));
        let err = u
            .invoke(json!({ "id": id.to_string(), "type": "weird" }))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(_)));
    }

    #[tokio::test]
    async fn round_trip_content_swap_via_recall() {
        let tmp = TempDir::new().unwrap();
        let s = store(&tmp);
        let id = s
            .remember(
                "stale alpha bravo",
                MemoryKind::Fact,
                vec!["t1".into()],
                "personal".into(),
            )
            .await
            .unwrap();
        let u = Update::new(Arc::clone(&s));
        let res = u
            .invoke(json!({
                "id": id.to_string(),
                "content": "fresh kilo lima",
            }))
            .await
            .unwrap();
        let text = match &res.content[0] {
            crate::mcp::tools::ContentBlock::Text(t) => t.clone(),
        };
        assert!(text.starts_with("updated memory"));

        let hits = s
            .recall("fresh kilo lima", 5, &RecallFilters::default())
            .await
            .unwrap();
        let hit = hits.iter().find(|h| h.item.id == id).expect("post-update");
        assert!(hit.score < 0.001, "self-distance ~0, got {}", hit.score);
        assert_eq!(hit.item.content, "fresh kilo lima");
        // Untouched fields preserved.
        assert_eq!(hit.item.tags, vec!["t1".to_string()]);
        assert_eq!(hit.item.scope, "personal");
    }

    #[tokio::test]
    async fn metadata_only_update_preserves_content() {
        let tmp = TempDir::new().unwrap();
        let s = store(&tmp);
        let id = s
            .remember(
                "important policy",
                MemoryKind::Fact,
                vec![],
                "personal".into(),
            )
            .await
            .unwrap();
        let u = Update::new(Arc::clone(&s));
        u.invoke(json!({
            "id": id.to_string(),
            "type": "decision",
            "tags": ["governance"],
            "scope": "work"
        }))
        .await
        .unwrap();

        let item = s.get(id).await.unwrap().unwrap();
        assert_eq!(item.content, "important policy");
        assert_eq!(item.kind, MemoryKind::Decision);
        assert_eq!(item.tags, vec!["governance".to_string()]);
        assert_eq!(item.scope, "work");
    }

    /// Updating with content over the configured ceiling: rejected
    /// with structured `memory_too_large` meta. The original memory
    /// is unchanged.
    #[tokio::test]
    async fn over_limit_content_rejects_with_memory_too_large() {
        let tmp = TempDir::new().unwrap();
        let s = store(&tmp);
        let id = s
            .remember("original", MemoryKind::Fact, vec![], "personal".into())
            .await
            .unwrap();
        let u = Update::new(Arc::clone(&s));
        let payload = "z".repeat(15_000);
        let res = u
            .invoke(json!({ "id": id.to_string(), "content": &payload }))
            .await
            .unwrap();
        assert!(res.is_error);
        let meta = res.meta.expect("expected error meta");
        assert_eq!(meta["error"]["code"], "memory_too_large");
        assert_eq!(meta["error"]["content_length"], 15_000);
        // Original memory unchanged.
        let item = s.get(id).await.unwrap().unwrap();
        assert_eq!(item.content, "original");
    }

    /// Replacement content in the advisory tier surfaces the meta
    /// annotation; metadata-only updates do not.
    #[tokio::test]
    async fn advisory_tier_content_surfaces_length_advisory() {
        let tmp = TempDir::new().unwrap();
        let s = store(&tmp);
        let id = s
            .remember("hi", MemoryKind::Fact, vec![], "personal".into())
            .await
            .unwrap();
        let u = Update::new(Arc::clone(&s));
        let payload = "a".repeat(700);
        let res = u
            .invoke(json!({ "id": id.to_string(), "content": payload }))
            .await
            .unwrap();
        assert!(!res.is_error);
        let meta = res.meta.expect("expected length_advisory meta");
        assert!(meta.get("length_advisory").is_some());
    }

    #[tokio::test]
    async fn metadata_only_update_has_no_size_meta() {
        let tmp = TempDir::new().unwrap();
        let s = store(&tmp);
        let id = s
            .remember("hi", MemoryKind::Fact, vec![], "personal".into())
            .await
            .unwrap();
        let u = Update::new(Arc::clone(&s));
        let res = u
            .invoke(json!({ "id": id.to_string(), "tags": ["x"] }))
            .await
            .unwrap();
        // Just the id of the memory that changed.
        assert_eq!(res.meta, Some(json!({ "id": id.to_string() })));
    }

    #[tokio::test]
    async fn tags_must_be_strings() {
        let tmp = TempDir::new().unwrap();
        let s = store(&tmp);
        let id = s
            .remember("x", MemoryKind::Fact, vec![], "personal".into())
            .await
            .unwrap();
        let u = Update::new(Arc::clone(&s));
        let err = u
            .invoke(json!({ "id": id.to_string(), "tags": [1, 2] }))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(_)));
    }

    #[tokio::test]
    async fn update_can_supersede_after_the_fact() {
        let tmp = TempDir::new().unwrap();
        let s = store(&tmp);
        let old = s
            .remember("balance is 5200", MemoryKind::Fact, vec![], "p".into())
            .await
            .unwrap();
        let new = s
            .remember("balance is 4800", MemoryKind::Fact, vec![], "p".into())
            .await
            .unwrap();
        let u = Update::new(Arc::clone(&s));
        let res = u
            .invoke(json!({ "id": new.to_string(), "supersedes": old.to_string() }))
            .await
            .unwrap();
        let text = match &res.content[0] {
            crate::mcp::tools::ContentBlock::Text(t) => t.clone(),
        };
        assert_eq!(text, format!("updated memory {new} (supersedes {old})"));
        assert_eq!(s.superseded_by(old).await.unwrap(), Some(new));
        let hits = s
            .recall("balance", 5, &RecallFilters::default())
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[tokio::test]
    async fn update_rejects_superseding_itself_or_a_missing_id() {
        let tmp = TempDir::new().unwrap();
        let s = store(&tmp);
        let id = s
            .remember("x", MemoryKind::Fact, vec![], "p".into())
            .await
            .unwrap();
        let u = Update::new(Arc::clone(&s));
        for bad in [id.to_string(), Ulid::new().to_string()] {
            let err = u
                .invoke(json!({ "id": id.to_string(), "supersedes": bad }))
                .await
                .unwrap_err();
            assert!(matches!(err, ToolError::InvalidArguments(_)));
        }
    }

    /// A credential-shaped string. Assembled at runtime so this file
    /// does not itself trip repository secret scanners.
    fn aws_key() -> String {
        format!("AKIA{}", "IOSFODNN7EXAMPLE")
    }

    async fn seeded(tmp: &TempDir) -> (Arc<SemanticStore>, MemoryId) {
        let s = store(tmp);
        let id = s
            .remember("original note", MemoryKind::Fact, vec![], "personal".into())
            .await
            .unwrap();
        (s, id)
    }

    #[tokio::test]
    async fn secret_in_reject_mode_leaves_the_memory_untouched() {
        let tmp = TempDir::new().unwrap();
        let (s, id) = seeded(&tmp).await;
        let u = Update::new(Arc::clone(&s)).with_secret_guard(SecretsMode::Reject);
        let key = aws_key();
        let res = u
            .invoke(json!({ "id": id.to_string(), "content": format!("key is {key}") }))
            .await
            .unwrap();
        assert!(res.is_error);
        let meta = res.meta.as_ref().expect("error meta");
        assert_eq!(meta["error"]["code"], "secret_detected");
        assert!(!format!("{:?}{}", res.content, meta).contains(&key));
        let item = s.get(id).await.unwrap().unwrap();
        assert_eq!(item.content, "original note");
    }

    #[tokio::test]
    async fn secret_in_warn_mode_is_stored_with_advisory() {
        let tmp = TempDir::new().unwrap();
        let (s, id) = seeded(&tmp).await;
        let u = Update::new(Arc::clone(&s)).with_secret_guard(SecretsMode::Warn);
        let content = format!("key is {}", aws_key());
        let res = u
            .invoke(json!({ "id": id.to_string(), "content": content }))
            .await
            .unwrap();
        assert!(!res.is_error);
        let meta = res.meta.expect("expected a secret advisory");
        assert_eq!(meta["secret_advisory"]["pattern"], "aws_access_key_id");
        let item = s.get(id).await.unwrap().unwrap();
        assert_eq!(item.content, content);
        let crate::mcp::tools::ContentBlock::Text(text) = &res.content[0];
        assert!(
            text.contains(&format!(
                "warning: content matched credential pattern aws_access_key_id at char 7; \
                 forget {id} if this is a real secret"
            )),
            "{text}"
        );
        assert!(!text.contains(&aws_key()));
    }

    /// An update that matched no memory still reports the match in
    /// `_meta` (the dispatcher redacts the automatic `tool_call` event
    /// on it), but names no `forget <id>` since nothing was stored.
    #[tokio::test]
    async fn warn_mode_unknown_id_keeps_advisory_but_no_forget_note() {
        let tmp = TempDir::new().unwrap();
        let s = store(&tmp);
        let u = Update::new(Arc::clone(&s)).with_secret_guard(SecretsMode::Warn);
        let res = u
            .invoke(json!({
                "id": MemoryId::new().to_string(),
                "content": format!("key is {}", aws_key()),
            }))
            .await
            .unwrap();
        assert!(!res.is_error);
        let meta = res.meta.expect("advisory must survive an unknown id");
        assert_eq!(meta["secret_advisory"]["pattern"], "aws_access_key_id");
        let crate::mcp::tools::ContentBlock::Text(text) = &res.content[0];
        assert!(text.starts_with("no such memory "), "{text}");
        assert!(!text.contains("warning:"), "{text}");
        assert!(!text.contains("forget"), "{text}");
    }

    /// Oversized replacement content is refused for its size before the
    /// secret guard scans it.
    #[tokio::test]
    async fn oversized_content_is_rejected_for_size_not_scanned_for_secrets() {
        let tmp = TempDir::new().unwrap();
        let (s, id) = seeded(&tmp).await;
        let u = Update::new(Arc::clone(&s))
            .with_max_chars(100)
            .with_secret_guard(SecretsMode::Reject);
        let res = u
            .invoke(json!({
                "id": id.to_string(),
                "content": format!("{} {}", "x".repeat(200), aws_key()),
            }))
            .await
            .unwrap();
        assert!(res.is_error);
        assert_eq!(res.meta.unwrap()["error"]["code"], "memory_too_large");
    }

    #[tokio::test]
    async fn secret_in_off_mode_is_stored_without_advisory() {
        let tmp = TempDir::new().unwrap();
        let (s, id) = seeded(&tmp).await;
        let u = Update::new(Arc::clone(&s)).with_secret_guard(SecretsMode::Off);
        let content = format!("key is {}", aws_key());
        let res = u
            .invoke(json!({ "id": id.to_string(), "content": content }))
            .await
            .unwrap();
        assert!(!res.is_error);
        let has_adv = res
            .meta
            .as_ref()
            .map(|m| m.get("secret_advisory").is_some())
            .unwrap_or(false);
        assert!(!has_adv, "off mode must not scan: {:?}", res.meta);
        let item = s.get(id).await.unwrap().unwrap();
        assert_eq!(item.content, content);
    }

    /// Metadata-only updates carry no content to scan.
    #[tokio::test]
    async fn metadata_only_update_is_not_scanned() {
        let tmp = TempDir::new().unwrap();
        let (s, id) = seeded(&tmp).await;
        let u = Update::new(Arc::clone(&s)).with_secret_guard(SecretsMode::Reject);
        let res = u
            .invoke(json!({ "id": id.to_string(), "tags": ["x"] }))
            .await
            .unwrap();
        assert!(!res.is_error);
    }

    // ---------- status (1.6) ----------

    async fn recall_ids(s: &SemanticStore, filters: &RecallFilters) -> Vec<MemoryId> {
        s.recall("fresh kilo lima", 5, filters)
            .await
            .unwrap()
            .into_iter()
            .map(|h| h.item.id)
            .collect()
    }

    #[tokio::test]
    async fn status_archived_hides_from_recall_and_active_restores() {
        let tmp = TempDir::new().unwrap();
        let s = store(&tmp);
        let id = s
            .remember("fresh kilo lima", MemoryKind::Fact, vec![], "p".into())
            .await
            .unwrap();
        let u = Update::new(Arc::clone(&s));

        let res = u
            .invoke(json!({ "id": id.to_string(), "status": "archived" }))
            .await
            .unwrap();
        let text = match &res.content[0] {
            crate::mcp::tools::ContentBlock::Text(t) => t.clone(),
        };
        assert!(text.contains("archived"), "{text}");
        assert!(recall_ids(&s, &RecallFilters::default()).await.is_empty());
        let with_archived = RecallFilters {
            include_archived: true,
            ..Default::default()
        };
        assert_eq!(recall_ids(&s, &with_archived).await, vec![id]);
        // Still readable by id, content intact, and not an "edit".
        assert_eq!(s.get(id).await.unwrap().unwrap().content, "fresh kilo lima");
        let item = s.get(id).await.unwrap().unwrap();
        assert_eq!(s.updated_at(id).await.unwrap(), Some(item.created_at));

        u.invoke(json!({ "id": id.to_string(), "status": "active" }))
            .await
            .unwrap();
        assert_eq!(recall_ids(&s, &RecallFilters::default()).await, vec![id]);
    }

    #[tokio::test]
    async fn status_must_be_a_known_value() {
        let tmp = TempDir::new().unwrap();
        let s = store(&tmp);
        let id = s
            .remember("x", MemoryKind::Fact, vec![], "p".into())
            .await
            .unwrap();
        let u = Update::new(s);
        for bad in [json!("deleted"), json!(1), json!(["archived"])] {
            let err = u
                .invoke(json!({ "id": id.to_string(), "status": bad }))
                .await
                .unwrap_err();
            assert!(matches!(err, ToolError::InvalidArguments(_)));
        }
    }

    // ---- pins (L0) ----

    fn text_of(res: &ToolResult) -> String {
        let crate::mcp::tools::ContentBlock::Text(t) = &res.content[0];
        t.clone()
    }

    async fn with_pin(
        tmp: &TempDir,
        mode: SecretsMode,
    ) -> (Update, Arc<ProceduralStore>, MemoryId) {
        let proc = Arc::new(ProceduralStore::open(tmp.path()).unwrap());
        let id = proc
            .pin("old rule".into(), vec!["a".into()], "personal".into())
            .await
            .unwrap();
        let u = Update::new(store(tmp))
            .with_procedural(Arc::clone(&proc))
            .with_secret_guard(mode);
        (u, proc, id)
    }

    #[tokio::test]
    async fn update_edits_a_pin_in_place_and_returns_previous() {
        let tmp = TempDir::new().unwrap();
        let (u, proc, id) = with_pin(&tmp, SecretsMode::Reject).await;
        let created = proc.get(id).unwrap().unwrap().created_at;
        let res = u
            .invoke(json!({
                "id": id.to_string(),
                "content": "  new rule  ",
                "tags": ["b", "c"],
                "scope": " work ",
            }))
            .await
            .unwrap();
        assert!(!res.is_error);
        assert_eq!(text_of(&res), format!("updated pin {id}"));
        let meta = res.meta.expect("meta");
        assert_eq!(meta["layer"], "procedural");
        assert_eq!(meta["id"], id.to_string());
        assert_eq!(meta["previous"]["content"], "old rule");
        assert_eq!(meta["previous"]["tags"], json!(["a"]));
        assert_eq!(meta["previous"]["scope"], "personal");
        let pin = proc.get(id).unwrap().unwrap();
        assert_eq!(pin.content, "new rule");
        assert_eq!(pin.tags, vec!["b".to_string(), "c".to_string()]);
        assert_eq!(pin.scope, "work");
        assert_eq!(pin.created_at, created);
        assert_eq!(proc.list(None).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn update_pin_rejects_l4_only_fields() {
        let tmp = TempDir::new().unwrap();
        let (u, proc, id) = with_pin(&tmp, SecretsMode::Reject).await;
        for (field, value) in [
            ("kind", json!("fact")),
            ("type", json!("fact")),
            ("status", json!("archived")),
            ("supersedes", json!(Ulid::new().to_string())),
            (
                "relations",
                json!([{ "type": "refines", "id": Ulid::new().to_string() }]),
            ),
            ("provenance", json!("user_stated")),
            ("source", json!("chat")),
        ] {
            let err = u
                .invoke(json!({ "id": id.to_string(), "content": "x", field: value }))
                .await
                .unwrap_err();
            let ToolError::InvalidArguments(m) = err else {
                panic!("{field}: wrong error");
            };
            assert!(m.contains(field) && m.contains("pinned rule"), "{m}");
        }
        assert_eq!(proc.get(id).unwrap().unwrap().content, "old rule");
    }

    #[tokio::test]
    async fn update_pin_blank_scope_is_invalid() {
        let tmp = TempDir::new().unwrap();
        let (u, proc, id) = with_pin(&tmp, SecretsMode::Reject).await;
        let err = u
            .invoke(json!({ "id": id.to_string(), "scope": "   " }))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(m) if m.contains("scope")));
        assert_eq!(proc.get(id).unwrap().unwrap().scope, "personal");
    }

    #[tokio::test]
    async fn update_pin_oversized_content_is_rejected_and_pin_unchanged() {
        let tmp = TempDir::new().unwrap();
        let (u, proc, id) = with_pin(&tmp, SecretsMode::Reject).await;
        let u = u.with_max_chars(10);
        let res = u
            .invoke(json!({ "id": id.to_string(), "content": "x".repeat(50) }))
            .await
            .unwrap();
        assert!(res.is_error);
        assert_eq!(proc.get(id).unwrap().unwrap().content, "old rule");
    }

    #[tokio::test]
    async fn update_pin_flagged_secret_follows_guard_mode() {
        let tmp = TempDir::new().unwrap();
        let content = format!("key is {}", aws_key());
        let (u, proc, id) = with_pin(&tmp, SecretsMode::Reject).await;
        let res = u
            .invoke(json!({ "id": id.to_string(), "content": content }))
            .await
            .unwrap();
        assert!(res.is_error);
        assert_eq!(proc.get(id).unwrap().unwrap().content, "old rule");

        let tmp = TempDir::new().unwrap();
        let (u, proc, id) = with_pin(&tmp, SecretsMode::Warn).await;
        let res = u
            .invoke(json!({ "id": id.to_string(), "content": content }))
            .await
            .unwrap();
        assert!(!res.is_error);
        let meta = res.meta.as_ref().expect("meta");
        assert_eq!(meta["secret_advisory"]["pattern"], "aws_access_key_id");
        assert_eq!(meta["previous"]["content"], "old rule");
        assert_eq!(proc.get(id).unwrap().unwrap().content, content);
    }

    #[tokio::test]
    async fn update_without_procedural_store_keeps_old_behaviour() {
        let tmp = TempDir::new().unwrap();
        let proc = ProceduralStore::open(tmp.path()).unwrap();
        let id = proc
            .pin("rule".into(), vec![], "personal".into())
            .await
            .unwrap();
        let u = Update::new(store(&tmp));
        let res = u
            .invoke(json!({ "id": id.to_string(), "content": "edited" }))
            .await
            .unwrap();
        assert!(text_of(&res).starts_with("no such memory"));
        assert_eq!(proc.get(id).unwrap().unwrap().content, "rule");
    }
}
