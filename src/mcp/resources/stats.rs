//! `mneme://stats` — Phase 6. Reports counts across every memory
//! layer plus storage-state diagnostics (schema version, HNSW
//! applied_lsn, cold-tier quarter count).
//!
//! Hosts hit this on startup or troubleshooting to confirm the
//! agent's memory is alive and roughly the size they expect.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use serde_json::{Value, json};

use super::{Resource, ResourceContent, ResourceDescriptor, ResourceError};
use crate::mcp::tools::size_tier;
use crate::mcp::tools::stats::{consolidation_json, hot_summary};
use crate::memory::checkpoint_scheduler::CheckpointScheduler;
use crate::memory::consolidation_scheduler::ConsolidationScheduler;
use crate::memory::episodic::EpisodicStore;
use crate::memory::procedural::ProceduralStore;
use crate::memory::semantic::SemanticStore;
use crate::scope::ScopeState;
use crate::storage::Storage;
use crate::storage::archive::ColdArchive;

pub struct Stats {
    semantic: Arc<SemanticStore>,
    procedural: Arc<ProceduralStore>,
    episodic: Arc<EpisodicStore>,
    cold: ColdArchive,
    /// Captured once at startup. The schema-version sentinel doesn't
    /// change at runtime; we read it in `cli::run` and hand it in
    /// rather than re-reading from disk on every resource fetch.
    schema_version: u32,
    /// `Some(_)` once the L3 scheduler is wired (production); `None`
    /// in fixtures that don't spawn one. The resource emits the
    /// scheduler block iff this is populated.
    consolidation: Option<Arc<ConsolidationScheduler>>,
    /// `Some(_)` once the L1 checkpoint scheduler is wired
    /// (production); `None` in fixtures.
    checkpoints: Option<Arc<CheckpointScheduler>>,
    /// `Some(_)` in production. Surfaces the active default scope
    /// (mutated by the `switch_scope` tool) on the `working` block.
    scope_state: Option<Arc<ScopeState>>,
    /// `(storage, max_remember_chars)` tuple for the L4 size-tier
    /// scan that produces `large_memory_count`. `None` in fixtures
    /// that don't bother with the scan; the field is then `null` in
    /// the resource output. Scoped together because both halves are
    /// needed for the scan — no useful mode where one is set and the
    /// other isn't.
    size_scan: Option<(Arc<dyn Storage>, usize)>,
}

impl Stats {
    pub fn new(
        semantic: Arc<SemanticStore>,
        procedural: Arc<ProceduralStore>,
        episodic: Arc<EpisodicStore>,
        cold: ColdArchive,
        schema_version: u32,
    ) -> Self {
        Self {
            semantic,
            procedural,
            episodic,
            cold,
            schema_version,
            consolidation: None,
            checkpoints: None,
            scope_state: None,
            size_scan: None,
        }
    }

    /// Attach the L3 consolidation scheduler so its observability
    /// counters surface on `mneme://stats`. Builder-style so existing
    /// constructors (and tests) don't need to change.
    pub fn with_consolidation(mut self, sched: Arc<ConsolidationScheduler>) -> Self {
        self.consolidation = Some(sched);
        self
    }

    /// Attach the L1 checkpoint scheduler so the active session's
    /// counters land in the `working` block.
    pub fn with_checkpoints(mut self, sched: Arc<CheckpointScheduler>) -> Self {
        self.checkpoints = Some(sched);
        self
    }

    /// Attach the scope-state cell so the active default scope
    /// surfaces on the `working` block as `current_scope`.
    pub fn with_scope_state(mut self, state: Arc<ScopeState>) -> Self {
        self.scope_state = Some(state);
        self
    }

    /// Wire the L4 size-tier scan: every `read()` walks the `mem:`
    /// prefix and emits the per-tier counts as
    /// `memories.large_memory_count` (release-planning v2.1 §5.5).
    /// Cost is O(N) over the L4 corpus; `mneme://stats` is a
    /// per-session diagnostic resource so this is acceptable
    /// without caching for v1.1 cardinalities.
    pub fn with_size_scan(mut self, storage: Arc<dyn Storage>, max_chars: usize) -> Self {
        self.size_scan = Some((storage, max_chars));
        self
    }
}

#[async_trait]
impl Resource for Stats {
    fn descriptor(&self) -> ResourceDescriptor {
        ResourceDescriptor {
            uri: "mneme://stats",
            name: "stats",
            description: "Memory health metrics: per-layer counts, server version, schema version, snapshot LSN, consolidation status.",
            mime_type: "application/json",
        }
    }

    async fn read(&self, _uri: &str) -> Result<ResourceContent, ResourceError> {
        let semantic_count = self.semantic.len();
        let procedural_count = self
            .procedural
            .list(None)
            .map_err(|e| ResourceError::Internal(format!("procedural list: {e}")))?
            .len();
        let now = Utc::now();
        let hot = hot_summary(&self.episodic, self.consolidation.as_deref(), now)
            .await
            .map_err(|e| ResourceError::Internal(format!("episodic hot_age_summary: {e}")))?;
        let hot_count = hot.count;
        let warm_count = self
            .episodic
            .count_warm()
            .await
            .map_err(|e| ResourceError::Internal(format!("episodic count_warm: {e}")))?;
        let cold_quarters = self
            .cold
            .list_quarters()
            .map_err(|e| ResourceError::Internal(format!("cold list_quarters: {e}")))?
            .len();

        let consolidation = self
            .consolidation
            .as_ref()
            .map(|s| consolidation_json(s, &hot, now));

        let working = self.checkpoints.as_ref().map(|s| {
            let m = s.metrics();
            json!({
                "session_id": m.session_id.to_string(),
                "started_at": m.started_at.to_rfc3339(),
                "last_checkpoint_at": m.last_checkpoint_at
                    .map(|d| d.to_rfc3339()),
                "turns_total": m.turns_total,
                "checkpoints_total": m.checkpoints_total,
                "errors_total": m.errors_total,
                "current_scope": self.scope_state.as_ref().map(|s| s.current()),
            })
        });

        let large_memory_count: Value = match &self.size_scan {
            Some((storage, max_chars)) => size_tier::count_corpus(storage, *max_chars)
                .await
                .map_err(|e| ResourceError::Internal(format!("size scan: {e}")))?
                .to_json(),
            None => Value::Null,
        };

        // How the stored memories are known. `unspecified` is every
        // memory written without a `provenance`, which is all of them
        // before 1.6.
        let mut by_provenance = serde_json::Map::new();
        let mut with_provenance = 0usize;
        for (provenance, count) in self
            .semantic
            .provenance_counts()
            .await
            .map_err(|e| ResourceError::Internal(format!("provenance counts: {e}")))?
        {
            with_provenance += count;
            by_provenance.insert(provenance.as_str().into(), json!(count));
        }
        by_provenance.insert(
            "unspecified".into(),
            json!(semantic_count.saturating_sub(with_provenance)),
        );

        let body = json!({
            "version": env!("CARGO_PKG_VERSION"),
            "schema_version": self.schema_version,
            "memories": {
                "semantic": semantic_count,
                "procedural": procedural_count,
                "episodic": {
                    "hot": hot_count,
                    "warm": warm_count,
                    "cold_quarters": cold_quarters,
                },
                "total_redb": semantic_count + hot_count + warm_count,
                "by_provenance": by_provenance,
                "large_memory_count": large_memory_count,
            },
            "semantic_index": {
                "applied_lsn": self.semantic.applied_lsn(),
                "embed_dim": self.semantic.dim(),
            },
            "consolidation": consolidation,
            "working": working,
        });
        let text = serde_json::to_string(&body)
            .map_err(|e| ResourceError::Internal(format!("serialise stats: {e}")))?;
        Ok(ResourceContent {
            uri: self.descriptor().uri.into(),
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
    use crate::memory::semantic::MemoryKind;
    use crate::storage::Storage;
    use crate::storage::memory_impl::MemoryStorage;
    use tempfile::TempDir;

    async fn fixture() -> (Stats, TempDir) {
        let tmp = TempDir::new().unwrap();
        let backing: Arc<dyn Storage> = MemoryStorage::new();
        let embedder: Arc<dyn Embedder> = Arc::new(StubEmbedder::with_dim(4));
        let semantic =
            SemanticStore::open_disabled(tmp.path(), Arc::clone(&backing), embedder).unwrap();
        let procedural = Arc::new(ProceduralStore::open(tmp.path()).unwrap());
        let episodic = Arc::new(EpisodicStore::new(Arc::clone(&backing)));

        // Pre-populate so the test asserts non-zero counts.
        semantic
            .remember("a", MemoryKind::Fact, vec![], "personal".into())
            .await
            .unwrap();
        semantic
            .remember("b", MemoryKind::Fact, vec![], "personal".into())
            .await
            .unwrap();
        procedural
            .pin("rule".into(), vec![], "personal".into())
            .await
            .unwrap();
        episodic.record("k", "personal", "\"x\"").await.unwrap();

        let cold = ColdArchive::new(tmp.path());
        (Stats::new(semantic, procedural, episodic, cold, 1), tmp)
    }

    #[tokio::test]
    async fn read_returns_real_counts() {
        let (s, _tmp) = fixture().await;
        let c = s.read("mneme://stats").await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&c.text).unwrap();
        assert_eq!(v["schema_version"], 1);
        assert_eq!(v["memories"]["semantic"], 2);
        assert_eq!(v["memories"]["procedural"], 1);
        assert_eq!(v["memories"]["episodic"]["hot"], 1);
        assert_eq!(v["memories"]["episodic"]["warm"], 0);
        assert_eq!(v["memories"]["episodic"]["cold_quarters"], 0);
        assert_eq!(v["memories"]["total_redb"], 3);
        assert_eq!(v["semantic_index"]["embed_dim"], 4);
    }

    /// Without `with_size_scan`, `large_memory_count` is `null` so
    /// fixtures don't pay the O(N) scan cost and clients can
    /// disambiguate "size check disabled" from "all-normal corpus".
    #[tokio::test]
    async fn read_omits_large_memory_count_without_size_scan() {
        let (s, _tmp) = fixture().await;
        let c = s.read("mneme://stats").await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&c.text).unwrap();
        assert!(v["memories"]["large_memory_count"].is_null());
    }

    /// With `with_size_scan` wired, the resource walks `mem:` and
    /// reports per-tier counts (release-planning v2.1 §5.5).
    #[tokio::test]
    async fn read_reports_large_memory_count_when_scan_wired() {
        let tmp = TempDir::new().unwrap();
        let backing: Arc<dyn Storage> = MemoryStorage::new();
        let embedder: Arc<dyn Embedder> = Arc::new(StubEmbedder::with_dim(4));
        let semantic =
            SemanticStore::open_disabled(tmp.path(), Arc::clone(&backing), embedder).unwrap();
        let procedural = Arc::new(ProceduralStore::open(tmp.path()).unwrap());
        let episodic = Arc::new(EpisodicStore::new(Arc::clone(&backing)));

        // Seed: 1 normal, 1 advisory (700 chars), 1 over-limit
        // against a 600-char ceiling.
        semantic
            .remember("short", MemoryKind::Fact, vec![], "s".into())
            .await
            .unwrap();
        semantic
            .remember(&"a".repeat(700), MemoryKind::Fact, vec![], "s".into())
            .await
            .unwrap();
        semantic
            .remember(&"b".repeat(1_500), MemoryKind::Fact, vec![], "s".into())
            .await
            .unwrap();

        let cold = ColdArchive::new(tmp.path());
        let s = Stats::new(semantic, procedural, episodic, cold, 1)
            .with_size_scan(Arc::clone(&backing), 600);

        let c = s.read("mneme://stats").await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&c.text).unwrap();
        let lmc = &v["memories"]["large_memory_count"];
        assert_eq!(lmc["tier_normal"], 1);
        assert_eq!(lmc["tier_advisory"], 0); // ceiling=600 demotes 700/1500 to over_limit
        assert_eq!(lmc["tier_warning"], 0);
        assert_eq!(lmc["tier_over_limit"], 2);
        assert_eq!(lmc["over_limit_ids"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn empty_stores_report_zero() {
        let tmp = TempDir::new().unwrap();
        let backing: Arc<dyn Storage> = MemoryStorage::new();
        let embedder: Arc<dyn Embedder> = Arc::new(StubEmbedder::with_dim(4));
        let semantic =
            SemanticStore::open_disabled(tmp.path(), Arc::clone(&backing), embedder).unwrap();
        let procedural = Arc::new(ProceduralStore::open(tmp.path()).unwrap());
        let episodic = Arc::new(EpisodicStore::new(backing));
        let cold = ColdArchive::new(tmp.path());

        let s = Stats::new(semantic, procedural, episodic, cold, 1);
        let c = s.read("mneme://stats").await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&c.text).unwrap();
        assert_eq!(v["memories"]["semantic"], 0);
        assert_eq!(v["memories"]["procedural"], 0);
        assert_eq!(v["memories"]["episodic"]["hot"], 0);
    }

    /// Without a scheduler attached, the resource emits
    /// `consolidation: null` so clients can disambiguate "not wired"
    /// from "wired but never run".
    #[tokio::test]
    async fn consolidation_field_is_null_without_scheduler() {
        let (s, _tmp) = fixture().await;
        let c = s.read("mneme://stats").await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&c.text).unwrap();
        assert!(v.get("consolidation").is_some());
        assert!(v["consolidation"].is_null());
    }

    /// Without a checkpoint scheduler attached, the resource emits
    /// `working: null`. Same pattern as the consolidation null test.
    #[tokio::test]
    async fn working_field_is_null_without_scheduler() {
        let (s, _tmp) = fixture().await;
        let c = s.read("mneme://stats").await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&c.text).unwrap();
        assert!(v.get("working").is_some());
        assert!(v["working"].is_null());
    }

    /// With a checkpoint scheduler attached, the resource emits the
    /// working block with session_id, started_at, and zero
    /// checkpoint counters until the first flush.
    #[tokio::test]
    async fn working_block_surfaces_when_scheduler_attached() {
        use crate::memory::checkpoint_scheduler::{CheckpointScheduler, CheckpointSchedulerConfig};
        use crate::memory::working::ActiveSession;

        let (s, _tmp) = fixture().await;
        let active = ActiveSession::open(_tmp.path().to_path_buf()).unwrap();
        let sched =
            CheckpointScheduler::start(Arc::clone(&active), CheckpointSchedulerConfig::disabled());
        let s = s.with_checkpoints(Arc::clone(&sched));

        let c = s.read("mneme://stats").await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&c.text).unwrap();
        let w = &v["working"];
        assert!(w.is_object(), "working should be an object: {w}");
        assert!(w["session_id"].is_string());
        assert!(w["started_at"].is_string());
        assert!(w["last_checkpoint_at"].is_null());
        assert_eq!(w["turns_total"], 0);
        assert_eq!(w["checkpoints_total"], 0);
        assert_eq!(w["errors_total"], 0);

        sched.shutdown().await.unwrap();
    }

    /// With a scheduler attached but no pass yet, the resource emits
    /// the metrics block with `last_consolidation_at = null` and
    /// zero counters — proves the wiring without forcing a timed
    /// pass.
    #[tokio::test]
    async fn consolidation_block_surfaces_when_scheduler_attached() {
        use crate::memory::consolidation::ConsolidationParams;
        use crate::memory::consolidation_scheduler::{ConsolidationScheduler, SchedulerConfig};

        let (s, _tmp) = fixture().await;
        // Build a disabled scheduler — no timing flakiness.
        let backing: Arc<dyn Storage> = MemoryStorage::new();
        let cold = ColdArchive::new(_tmp.path());
        let sched = ConsolidationScheduler::start(
            backing,
            cold,
            ConsolidationParams {
                hot_to_warm_days: 28,
                warm_to_cold_days: 180,
                cold_exempt_kinds: Vec::new(),
                auto_kinds_ttl_days: 0,
            },
            SchedulerConfig::disabled(),
            vec![],
        );
        let s = s.with_consolidation(Arc::clone(&sched));

        let c = s.read("mneme://stats").await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&c.text).unwrap();
        let cons = &v["consolidation"];
        assert!(
            cons.is_object(),
            "consolidation should be an object: {cons}"
        );
        assert!(cons["last_consolidation_at"].is_null());
        assert_eq!(cons["runs_total"], 0);
        assert_eq!(cons["errors_total"], 0);
        assert_eq!(cons["last_promoted_to_warm"], 0);
        assert_eq!(cons["last_archived_to_cold"], 0);
        assert_eq!(cons["last_expired_auto_events"], 0);

        sched.shutdown().await;
    }

    /// The resource and the tool share one builder; check the resource
    /// emits the new fields and the version.
    #[tokio::test]
    async fn consolidation_block_carries_thresholds_ages_and_version() {
        use crate::memory::consolidation::{_record_backdated_for_tests, ConsolidationParams};
        use crate::memory::consolidation_scheduler::{ConsolidationScheduler, SchedulerConfig};

        let tmp = TempDir::new().unwrap();
        let backing: Arc<dyn Storage> = MemoryStorage::new();
        let embedder: Arc<dyn Embedder> = Arc::new(StubEmbedder::with_dim(4));
        let semantic =
            SemanticStore::open_disabled(tmp.path(), Arc::clone(&backing), embedder).unwrap();
        let procedural = Arc::new(ProceduralStore::open(tmp.path()).unwrap());
        let episodic = Arc::new(EpisodicStore::new(Arc::clone(&backing)));
        _record_backdated_for_tests(
            &backing,
            "k",
            "p",
            "\"old\"",
            Utc::now() - chrono::Duration::days(5),
        )
        .await
        .unwrap();
        let sched = ConsolidationScheduler::start(
            Arc::clone(&backing),
            ColdArchive::new(tmp.path()),
            ConsolidationParams {
                hot_to_warm_days: 28,
                warm_to_cold_days: 180,
                cold_exempt_kinds: Vec::new(),
                auto_kinds_ttl_days: 0,
            },
            SchedulerConfig::disabled(),
            vec![],
        );
        let s = Stats::new(
            semantic,
            procedural,
            episodic,
            ColdArchive::new(tmp.path()),
            1,
        )
        .with_consolidation(sched);

        let c = s.read("mneme://stats").await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&c.text).unwrap();
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
        let cons = &v["consolidation"];
        assert_eq!(cons["thresholds"]["hot_to_warm_days"], 28);
        assert_eq!(cons["thresholds"]["warm_to_cold_days"], 180);
        assert_eq!(cons["hot_eligible_for_warm"], 0);
        let age = cons["hot_oldest_age_days"].as_f64().unwrap();
        assert!((age - 5.0).abs() < 0.1, "age {age}");
        let next = cons["next_promotion_in_days"].as_f64().unwrap();
        assert!((next - 23.0).abs() < 0.1, "next {next}");
        assert_eq!(v["memories"]["episodic"]["hot"], 1);
    }

    #[tokio::test]
    async fn fresh_hot_tier_counts_down_from_full_threshold() {
        use crate::memory::consolidation::ConsolidationParams;
        use crate::memory::consolidation_scheduler::{ConsolidationScheduler, SchedulerConfig};

        let (s, tmp) = fixture().await;
        let backing: Arc<dyn Storage> = MemoryStorage::new();
        let sched = ConsolidationScheduler::start(
            backing,
            ColdArchive::new(tmp.path()),
            ConsolidationParams {
                hot_to_warm_days: 28,
                warm_to_cold_days: 180,
                cold_exempt_kinds: Vec::new(),
                auto_kinds_ttl_days: 0,
            },
            SchedulerConfig::disabled(),
            vec![],
        );
        // The fixture records one fresh event, so hot is non-empty but
        // nothing is eligible; fresh age rounds to ~0.
        let s = s.with_consolidation(sched);
        let c = s.read("mneme://stats").await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&c.text).unwrap();
        let cons = &v["consolidation"];
        assert_eq!(cons["hot_eligible_for_warm"], 0);
        assert!(cons["hot_oldest_age_days"].as_f64().unwrap() < 0.1);
        let next = cons["next_promotion_in_days"].as_f64().unwrap();
        assert!((next - 28.0).abs() < 0.1, "next {next}");
    }
}
