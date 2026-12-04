//! Phase 4 §3 — consolidation between memory tiers.
//!
//! Migrates aged events through the hot → warm → cold pipeline:
//!
//! ```text
//!  hot  (redb, prefix `epi:`)
//!    │  age ≥ hot_to_warm_days
//!    ▼
//!  warm (redb, prefix `wepi:`)
//!    │  age ≥ warm_to_cold_days, kind not in cold_exempt_kinds
//!    ▼
//!  cold (zstd quarterly bundles in <root>/cold/)
//! ```
//!
//! Events whose kind is in `[consolidation] cold_exempt_kinds`
//! (decisions, lessons, summaries, … by default) stop at warm. The cold
//! archive is outside redb and outside the keyword index, so an event
//! that goes there can no longer be found by `recall`; the kinds worth
//! finding years later are kept where search reaches them.
//!
//! `run` is the single entry point. It's idempotent: re-running it
//! against an already-consolidated state is a no-op. Crash-safe at
//! every step:
//!
//! * The hot→warm move writes the new key first, then deletes the
//!   old; `kill -9` mid-move leaves both rows on disk, and the next
//!   `run` cleans up the duplicate by overwriting the warm row with
//!   the same content (postcard payload is byte-identical) and
//!   re-deleting the hot row.
//!
//! * The warm→cold move rewrites the destination quarterly bundle
//!   (atomic temp+rename) before deleting the warm rows. A crash
//!   between leaves rows in both warm and cold; the next `run` sees
//!   the cold copy as authoritative, drops the warm rows it already
//!   migrated, and continues.
//!
//! Spec §13 doesn't dictate a consolidation latency budget — the
//! task is meant to be background-paced. We serialise the work via
//! `EpisodicStore::promote_to_warm` (which itself is async + fast)
//! and `ColdArchive::append` (which compresses). On a 100-event
//! consolidation pass, the whole `run` completes in ~tens of ms.

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};

use crate::Result;
use crate::config::ConsolidationConfig;
use crate::memory::episodic::{AUTO_LOGGED_KINDS, EpisodicEvent, EpisodicStore};
use crate::storage::Storage;
use crate::storage::archive::ColdArchive;

/// Tunables for [`run`]. Constructed from
/// [`crate::config::ConsolidationConfig`] in production, hand-built
/// in tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsolidationParams {
    pub hot_to_warm_days: u32,
    pub warm_to_cold_days: u32,
    /// Kinds that are never archived to cold, however old. Empty: every
    /// kind ages into cold (the pre-1.6 behaviour).
    pub cold_exempt_kinds: Vec<String>,
    /// Delete hot/warm rows of [`AUTO_LOGGED_KINDS`] older than this many
    /// days. `0` disables.
    pub auto_kinds_ttl_days: u32,
}

impl ConsolidationParams {
    pub fn from_config(c: &ConsolidationConfig) -> Self {
        Self {
            hot_to_warm_days: c.hot_to_warm_days,
            warm_to_cold_days: c.warm_to_cold_days,
            cold_exempt_kinds: c.cold_exempt_kinds.clone(),
            auto_kinds_ttl_days: c.auto_kinds_ttl_days,
        }
    }
}

/// Counts surfaced after a `run` for diagnostics + the
/// `mneme://stats` resource.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConsolidationReport {
    pub promoted_to_warm: usize,
    pub archived_to_cold: usize,
    /// Auto-logged rows (hot + warm) deleted by `auto_kinds_ttl_days`.
    pub expired_auto_events: usize,
}

/// Move aged events through the tier pipeline once, through a private
/// [`EpisodicStore`] over `storage`.
///
/// Prefer [`run_with_store`] wherever the process has a shared store:
/// rows this variant archives to cold stay in the shared store's
/// keyword index until a search trips over them and drops them.
pub async fn run(
    storage: Arc<dyn Storage>,
    archive: &ColdArchive,
    params: ConsolidationParams,
) -> Result<ConsolidationReport> {
    run_with_store(&EpisodicStore::new(storage), archive, &params).await
}

/// `now - days`, or `None` when that instant is not representable (a
/// huge TTL: nothing can be old enough, so the caller skips its step).
fn cutoff_before(now: DateTime<Utc>, days: u32) -> Option<DateTime<Utc>> {
    now.checked_sub_signed(Duration::try_days(i64::from(days))?)
}

/// Move aged events through the tier pipeline once.
///
/// `store` should be the `EpisodicStore` the rest of the process reads
/// through, so its keyword index sees the rows that leave for cold. The
/// `archive` is the cold-tier destination; one `archive.append(...)`
/// call collapses all migrated events into the right quarterly bundles.
pub async fn run_with_store(
    store: &EpisodicStore,
    archive: &ColdArchive,
    params: &ConsolidationParams,
) -> Result<ConsolidationReport> {
    let now = Utc::now();

    // ---- Step 0: expire auto-logged rows ---------------------------
    // Runs first so they are gone before they can age into the cold
    // archive, where `forget` cannot redact them.
    let mut expired = 0usize;
    if params.auto_kinds_ttl_days > 0 {
        // A TTL too large to represent means nothing can be old enough.
        if let Some(ttl_cutoff) = cutoff_before(now, params.auto_kinds_ttl_days) {
            let is_expired = |e: &EpisodicEvent| {
                AUTO_LOGGED_KINDS.contains(&e.kind.as_str()) && e.created_at <= ttl_cutoff
            };
            for ev in store.list_all().await?.into_iter().filter(is_expired) {
                store.delete(ev.id).await?;
                expired += 1;
            }
            for ev in store.list_warm().await?.into_iter().filter(is_expired) {
                store.delete_warm(ev.id).await?;
                expired += 1;
            }
        }
    }

    // ---- Step 1: hot → warm ----------------------------------------
    let hot_cutoff = cutoff_before(now, params.hot_to_warm_days);
    let mut promoted = 0usize;
    if let Some(hot_cutoff) = hot_cutoff {
        for ev in store.list_all().await? {
            if ev.last_accessed <= hot_cutoff && store.promote_to_warm(ev.id).await? {
                promoted += 1;
            }
        }
    }

    // ---- Step 2: warm → cold ---------------------------------------
    let warm = match cutoff_before(now, params.warm_to_cold_days) {
        Some(_) => store.list_warm().await?,
        None => Vec::new(),
    };
    let warm_cutoff = cutoff_before(now, params.warm_to_cold_days);
    let to_archive: Vec<EpisodicEvent> = warm
        .into_iter()
        .filter(|e| warm_cutoff.is_some_and(|c| e.last_accessed <= c))
        .filter(|e| !params.cold_exempt_kinds.contains(&e.kind))
        .collect();
    let archived = to_archive.len();
    if !to_archive.is_empty() {
        archive.append(&to_archive)?;
        // Cold write is durable (atomic rename + fsync), so it's
        // safe to drop the warm rows.
        for ev in &to_archive {
            store.delete_warm(ev.id).await?;
        }
    }

    Ok(ConsolidationReport {
        promoted_to_warm: promoted,
        archived_to_cold: archived,
        expired_auto_events: expired,
    })
}

/// Backdate-then-record helper used by tests + future `mneme inspect`
/// fixtures. Writes a row directly under the hot prefix with a
/// caller-supplied timestamp so the consolidation pass has something
/// to migrate without waiting wall-clock days.
#[doc(hidden)]
pub async fn _record_backdated_for_tests(
    storage: &Arc<dyn Storage>,
    kind: &str,
    scope: &str,
    payload: &str,
    created_at: DateTime<Utc>,
) -> Result<crate::ids::EventId> {
    use crate::ids::EventId;
    use crate::memory::episodic::DEFAULT_RETRIEVAL_WEIGHT;
    let event = EpisodicEvent {
        id: EventId::new(),
        kind: kind.to_owned(),
        scope: scope.to_owned(),
        payload: payload.to_owned(),
        tags: vec![],
        retrieval_weight: DEFAULT_RETRIEVAL_WEIGHT,
        last_accessed: created_at,
        created_at,
    };
    let mut key = Vec::with_capacity(crate::memory::episodic::EPI_KEY_PREFIX.len() + 16);
    key.extend_from_slice(crate::memory::episodic::EPI_KEY_PREFIX);
    key.extend_from_slice(&event.id.0.to_bytes());
    let value = postcard::to_allocvec(&event)
        .map_err(|e| crate::MnemeError::Storage(format!("encode EpisodicEvent: {e}")))?;
    storage.put(&key, &value).await?;
    Ok(event.id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::EventId;
    use crate::storage::memory_impl::MemoryStorage;
    use chrono::TimeZone;
    use tempfile::TempDir;

    fn cfg(hot: u32, warm: u32) -> ConsolidationParams {
        ConsolidationParams {
            hot_to_warm_days: hot,
            warm_to_cold_days: warm,
            cold_exempt_kinds: Vec::new(),
            auto_kinds_ttl_days: 0,
        }
    }

    /// Phase 4 exit gate: 100 backdated memories migrate correctly
    /// across tiers; queries find them.
    #[tokio::test]
    async fn hundred_backdated_events_distribute_across_three_tiers() {
        let storage: Arc<dyn Storage> = MemoryStorage::new();
        let tmp = TempDir::new().unwrap();
        let archive = ColdArchive::new(tmp.path());
        let now = Utc::now();

        // 30 events: fresh (1 day old) — stay hot.
        // 30 events: 60 days old — move hot → warm.
        // 40 events: 365 days old — move warm → cold.
        let mut fresh_ids = Vec::new();
        let mut middle_ids = Vec::new();
        let mut aged_ids = Vec::new();
        for _ in 0..30 {
            let id = _record_backdated_for_tests(
                &storage,
                "k",
                "p",
                "\"fresh\"",
                now - Duration::days(1),
            )
            .await
            .unwrap();
            fresh_ids.push(id);
        }
        for _ in 0..30 {
            let id = _record_backdated_for_tests(
                &storage,
                "k",
                "p",
                "\"middle\"",
                now - Duration::days(60),
            )
            .await
            .unwrap();
            middle_ids.push(id);
        }
        for _ in 0..40 {
            let id = _record_backdated_for_tests(
                &storage,
                "k",
                "p",
                "\"aged\"",
                now - Duration::days(365),
            )
            .await
            .unwrap();
            aged_ids.push(id);
        }

        let report = run(Arc::clone(&storage), &archive, cfg(28, 180))
            .await
            .unwrap();
        // 30 middle + 40 aged = 70 promoted to warm; the aged 40
        // are then promoted to cold in the same run.
        assert_eq!(report.promoted_to_warm, 70);
        assert_eq!(report.archived_to_cold, 40);

        let store = EpisodicStore::new(Arc::clone(&storage));

        // Hot tier: only the 30 fresh events.
        let hot = store.list_all().await.unwrap();
        assert_eq!(hot.len(), 30);
        for id in &fresh_ids {
            assert!(hot.iter().any(|e| e.id == *id));
        }

        // Warm tier: the 30 middle events.
        let warm = store.list_warm().await.unwrap();
        assert_eq!(warm.len(), 30);
        for id in &middle_ids {
            assert!(warm.iter().any(|e| e.id == *id));
        }

        // Cold tier: the 40 aged events. find_anywhere has to walk
        // every bundle since we don't pass the timestamp.
        for id in &aged_ids {
            let got = archive.find_anywhere(*id).unwrap();
            assert!(got.is_some(), "aged event {id} missing from cold");
        }

        // The exit gate also requires "queries find them" — confirm
        // every id is reachable via the appropriate tier API.
        for id in &fresh_ids {
            assert!(store.get(*id).await.unwrap().is_some());
        }
        for id in &middle_ids {
            // get() looks at hot only; find_warm_or_hot covers warm.
            assert!(store.get(*id).await.unwrap().is_none());
            assert!(store.find_warm_or_hot(*id).await.unwrap().is_some());
        }
    }

    #[tokio::test]
    async fn run_is_idempotent() {
        let storage: Arc<dyn Storage> = MemoryStorage::new();
        let tmp = TempDir::new().unwrap();
        let archive = ColdArchive::new(tmp.path());
        let now = Utc::now();

        for _ in 0..10 {
            _record_backdated_for_tests(&storage, "k", "p", "\"x\"", now - Duration::days(200))
                .await
                .unwrap();
        }

        let r1 = run(Arc::clone(&storage), &archive, cfg(28, 180))
            .await
            .unwrap();
        // First pass: hot→warm 10, then warm→cold 10.
        assert_eq!(r1.promoted_to_warm, 10);
        assert_eq!(r1.archived_to_cold, 10);

        let r2 = run(Arc::clone(&storage), &archive, cfg(28, 180))
            .await
            .unwrap();
        // Nothing left to move.
        assert_eq!(r2.promoted_to_warm, 0);
        assert_eq!(r2.archived_to_cold, 0);
    }

    #[tokio::test]
    async fn no_migration_when_everything_is_fresh() {
        let storage: Arc<dyn Storage> = MemoryStorage::new();
        let tmp = TempDir::new().unwrap();
        let archive = ColdArchive::new(tmp.path());
        let now = Utc::now();
        for _ in 0..5 {
            _record_backdated_for_tests(&storage, "k", "p", "\"x\"", now - Duration::hours(1))
                .await
                .unwrap();
        }
        let report = run(Arc::clone(&storage), &archive, cfg(28, 180))
            .await
            .unwrap();
        assert_eq!(report.promoted_to_warm, 0);
        assert_eq!(report.archived_to_cold, 0);
        assert_eq!(
            EpisodicStore::new(storage).list_all().await.unwrap().len(),
            5
        );
    }

    #[tokio::test]
    async fn cold_archive_groups_by_quarter_after_consolidation() {
        let storage: Arc<dyn Storage> = MemoryStorage::new();
        let tmp = TempDir::new().unwrap();
        let archive = ColdArchive::new(tmp.path());

        // Two events backdated to different quarters of 2025.
        let q1 = Utc.with_ymd_and_hms(2025, 2, 14, 12, 0, 0).unwrap();
        let q3 = Utc.with_ymd_and_hms(2025, 8, 14, 12, 0, 0).unwrap();
        let _id_q1 = _record_backdated_for_tests(&storage, "k", "p", "\"q1\"", q1)
            .await
            .unwrap();
        let _id_q3 = _record_backdated_for_tests(&storage, "k", "p", "\"q3\"", q3)
            .await
            .unwrap();
        let _ = run(Arc::clone(&storage), &archive, cfg(28, 180))
            .await
            .unwrap();

        let qs = archive.list_quarters().unwrap();
        assert_eq!(qs.len(), 2);
        assert!(qs.iter().any(|q| q.year == 2025 && q.quarter == 1));
        assert!(qs.iter().any(|q| q.year == 2025 && q.quarter == 3));
    }

    /// `cold_exempt_kinds`: a decision 365 days old stops at warm, a
    /// same-age observation goes to cold.
    #[tokio::test]
    async fn cold_exempt_kinds_never_leave_warm() {
        let storage: Arc<dyn Storage> = MemoryStorage::new();
        let tmp = TempDir::new().unwrap();
        let archive = ColdArchive::new(tmp.path());
        let old = Utc::now() - Duration::days(365);
        let decision = _record_backdated_for_tests(&storage, "decision", "p", "\"keep\"", old)
            .await
            .unwrap();
        let summary = _record_backdated_for_tests(&storage, "summary", "p", "\"keep\"", old)
            .await
            .unwrap();
        let observation = _record_backdated_for_tests(&storage, "observation", "p", "\"go\"", old)
            .await
            .unwrap();

        let params = ConsolidationParams {
            hot_to_warm_days: 28,
            warm_to_cold_days: 180,
            cold_exempt_kinds: vec!["decision".into(), "summary".into()],
            auto_kinds_ttl_days: 0,
        };
        let store = EpisodicStore::new(Arc::clone(&storage));
        // Several passes: an exempt row must not go on a later one.
        for pass in 0..3 {
            let report = run_with_store(&store, &archive, &params).await.unwrap();
            if pass == 0 {
                assert_eq!(report.promoted_to_warm, 3);
                assert_eq!(report.archived_to_cold, 1);
            } else {
                assert_eq!(report, ConsolidationReport::default());
            }
        }

        let warm: Vec<EventId> = store
            .list_warm()
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert!(warm.contains(&decision) && warm.contains(&summary));
        assert_eq!(warm.len(), 2);
        assert!(archive.find_anywhere(decision).unwrap().is_none());
        assert!(archive.find_anywhere(summary).unwrap().is_none());
        assert!(archive.find_anywhere(observation).unwrap().is_some());

        // No exemptions: the pre-1.6 behaviour, everything old goes.
        let all = ConsolidationParams {
            cold_exempt_kinds: Vec::new(),
            auto_kinds_ttl_days: 0,
            ..params
        };
        let report = run_with_store(&store, &archive, &all).await.unwrap();
        assert_eq!(report.archived_to_cold, 2);
        assert_eq!(store.count_warm().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn huge_ttl_skips_expiry_without_panicking() {
        let storage: Arc<dyn Storage> = MemoryStorage::new();
        let tmp = TempDir::new().unwrap();
        let archive = ColdArchive::new(tmp.path());
        let old = Utc::now() - Duration::days(400);
        let id = _record_backdated_for_tests(&storage, "session_start", "p", "\"x\"", old)
            .await
            .unwrap();
        let params = ConsolidationParams {
            auto_kinds_ttl_days: u32::MAX,
            ..cfg(u32::MAX, u32::MAX)
        };
        let store = EpisodicStore::new(Arc::clone(&storage));
        let report = run_with_store(&store, &archive, &params).await.unwrap();
        assert_eq!(report, ConsolidationReport::default());
        assert!(store.get(id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn huge_hot_to_warm_days_promotes_nothing() {
        let storage: Arc<dyn Storage> = MemoryStorage::new();
        let tmp = TempDir::new().unwrap();
        let archive = ColdArchive::new(tmp.path());
        let old = Utc::now() - Duration::days(4000);
        _record_backdated_for_tests(&storage, "k", "p", "\"x\"", old)
            .await
            .unwrap();
        let store = EpisodicStore::new(Arc::clone(&storage));
        let report = run_with_store(&store, &archive, &cfg(u32::MAX, 180))
            .await
            .unwrap();
        assert_eq!(report.promoted_to_warm, 0);
        assert_eq!(store.list_all().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn huge_warm_to_cold_days_archives_nothing() {
        let storage: Arc<dyn Storage> = MemoryStorage::new();
        let tmp = TempDir::new().unwrap();
        let archive = ColdArchive::new(tmp.path());
        let old = Utc::now() - Duration::days(4000);
        _record_backdated_for_tests(&storage, "k", "p", "\"x\"", old)
            .await
            .unwrap();
        let store = EpisodicStore::new(Arc::clone(&storage));
        let report = run_with_store(&store, &archive, &cfg(28, u32::MAX))
            .await
            .unwrap();
        assert_eq!(report.promoted_to_warm, 1);
        assert_eq!(report.archived_to_cold, 0);
        assert_eq!(store.list_warm().await.unwrap().len(), 1);
    }

    #[test]
    fn params_take_cold_exempt_kinds_from_config() {
        let config = crate::config::ConsolidationConfig::default();
        let params = ConsolidationParams::from_config(&config);
        assert_eq!(params.cold_exempt_kinds, config.cold_exempt_kinds);
        assert!(params.cold_exempt_kinds.iter().any(|k| k == "decision"));
    }

    /// A pass run through the shared store keeps its keyword index in
    /// step: what stays in warm stays searchable, what goes to cold
    /// stops matching.
    #[tokio::test]
    async fn run_with_store_keeps_the_keyword_index_in_step() {
        use crate::memory::episodic::RecentFilters;
        let storage: Arc<dyn Storage> = MemoryStorage::new();
        let tmp = TempDir::new().unwrap();
        let archive = ColdArchive::new(tmp.path());
        let old = Utc::now() - Duration::days(365);
        let kept = _record_backdated_for_tests(
            &storage,
            "decision",
            "p",
            r#"{"content":"freeze the schema before launch"}"#,
            old,
        )
        .await
        .unwrap();
        let archived = _record_backdated_for_tests(
            &storage,
            "observation",
            "p",
            r#"{"content":"the schema diff was noisy"}"#,
            old,
        )
        .await
        .unwrap();

        let store = EpisodicStore::new(Arc::clone(&storage));
        let ids = |hits: Vec<(EpisodicEvent, f32)>| {
            let mut v: Vec<EventId> = hits.into_iter().map(|(e, _)| e.id).collect();
            v.sort();
            v
        };
        let mut both = vec![kept, archived];
        both.sort();
        let filters = RecentFilters::default();
        assert_eq!(
            ids(store.search("schema", 10, &filters).await.unwrap()),
            both
        );

        let params = ConsolidationParams {
            hot_to_warm_days: 28,
            warm_to_cold_days: 180,
            cold_exempt_kinds: vec!["decision".into()],
            auto_kinds_ttl_days: 0,
        };
        run_with_store(&store, &archive, &params).await.unwrap();

        assert_eq!(store.indexed_len(), Some(1));
        assert_eq!(
            ids(store.search("schema", 10, &filters).await.unwrap()),
            vec![kept]
        );
    }

    #[tokio::test]
    async fn find_warm_or_hot_returns_none_for_unknown_id() {
        let storage: Arc<dyn Storage> = MemoryStorage::new();
        let store = EpisodicStore::new(storage);
        assert!(
            store
                .find_warm_or_hot(EventId::new())
                .await
                .unwrap()
                .is_none()
        );
    }

    fn ttl(days: u32) -> ConsolidationParams {
        ConsolidationParams {
            auto_kinds_ttl_days: days,
            ..cfg(28, 100_000)
        }
    }

    #[tokio::test]
    async fn auto_kinds_ttl_zero_deletes_nothing() {
        let storage: Arc<dyn Storage> = MemoryStorage::new();
        let tmp = TempDir::new().unwrap();
        let archive = ColdArchive::new(tmp.path());
        let old = Utc::now() - Duration::days(400);
        _record_backdated_for_tests(&storage, "tool_call", "p", "\"x\"", old)
            .await
            .unwrap();
        let store = EpisodicStore::new(Arc::clone(&storage));
        let r = run_with_store(&store, &archive, &ttl(0)).await.unwrap();
        assert_eq!(r.expired_auto_events, 0);
        assert_eq!(
            store.list_all().await.unwrap().len() + store.list_warm().await.unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn auto_kinds_older_than_ttl_are_deleted_in_hot_and_warm() {
        let storage: Arc<dyn Storage> = MemoryStorage::new();
        let tmp = TempDir::new().unwrap();
        let archive = ColdArchive::new(tmp.path());
        let now = Utc::now();
        let old = now - Duration::days(40);
        let young = now - Duration::days(2);
        _record_backdated_for_tests(&storage, "tool_call", "p", "\"a\"", old)
            .await
            .unwrap();
        _record_backdated_for_tests(&storage, "decision", "p", "\"d\"", old)
            .await
            .unwrap();
        _record_backdated_for_tests(&storage, "session_start", "p", "\"s\"", young)
            .await
            .unwrap();
        let store = EpisodicStore::new(Arc::clone(&storage));
        let warm_id = _record_backdated_for_tests(&storage, "tool_call_failed", "p", "\"w\"", old)
            .await
            .unwrap();
        assert!(store.promote_to_warm(warm_id).await.unwrap());

        let r = run_with_store(&store, &archive, &ttl(30)).await.unwrap();
        assert_eq!(r.expired_auto_events, 2);
        let mut left = store.list_all().await.unwrap();
        left.extend(store.list_warm().await.unwrap());
        let mut kinds: Vec<&str> = left.iter().map(|e| e.kind.as_str()).collect();
        kinds.sort_unstable();
        assert_eq!(kinds, ["decision", "session_start"]);
    }

    #[tokio::test]
    async fn ttl_runs_before_cold_so_expired_rows_never_reach_cold() {
        let storage: Arc<dyn Storage> = MemoryStorage::new();
        let tmp = TempDir::new().unwrap();
        let archive = ColdArchive::new(tmp.path());
        let ancient = Utc::now() - Duration::days(400);
        _record_backdated_for_tests(&storage, "tool_call", "p", "\"a\"", ancient)
            .await
            .unwrap();
        let store = EpisodicStore::new(Arc::clone(&storage));
        let r = run_with_store(&store, &archive, &ttl(30)).await.unwrap();
        assert_eq!(r.expired_auto_events, 1);
        assert_eq!(r.archived_to_cold, 0);
        assert_eq!(r.promoted_to_warm, 0);
    }

    #[tokio::test]
    async fn report_counts_expired() {
        let storage: Arc<dyn Storage> = MemoryStorage::new();
        let tmp = TempDir::new().unwrap();
        let archive = ColdArchive::new(tmp.path());
        let old = Utc::now() - Duration::days(60);
        for k in AUTO_LOGGED_KINDS {
            _record_backdated_for_tests(&storage, k, "p", "\"x\"", old)
                .await
                .unwrap();
        }
        let store = EpisodicStore::new(Arc::clone(&storage));
        let r = run_with_store(&store, &archive, &ttl(30)).await.unwrap();
        assert_eq!(r.expired_auto_events, AUTO_LOGGED_KINDS.len());
    }
}
