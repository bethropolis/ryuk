//! The storage boundary: what the profiler persists, in domain terms.
//!
//! Everything here names observations, events, sessions, and time
//! ranges — never tables, transactions, or files. `redb` specifics live
//! in [`crate::redb_store`]; a future backend reimplements this trait
//! and nothing else changes.

pub use crate::error::StorageError;
pub use crate::scheduler_summary::{SchedulerSummary, SchedulerThreadSummary};
pub use crate::session::{EvidenceRangeRecord, SessionEventRecord, SessionMeta, SessionNote};

use std::time::Duration;

use ryuk_core::sample::RawSample;
use ryuk_core::time::MonotonicTimestamp;
use serde::{Deserialize, Serialize};

use crate::chunk::StoredChunk;

/// How much history a store keeps. Every bound is optional; whichever is
/// hit first wins. `None` everywhere keeps everything — valid for a
/// test, unbounded disk for a daemon, so production always sets at
/// least `max_payload_bytes`.
#[derive(Debug, Clone, Copy, Default)]
pub struct RetentionPolicy {
    /// Drop chunks ending older than this (measured on the monotonic
    /// clock, the only clock chunks carry).
    pub max_age: Option<Duration>,
    /// Drop oldest-first while stored payload exceeds this.
    pub max_payload_bytes: Option<u64>,
    /// Refuse writes while free filesystem space is below this.
    /// Enforcement needs a known reading: unknown free space (statvfs
    /// failure) never blocks a write — unknown is not zero (AGENTS.md
    /// §3.5).
    pub min_free_bytes: Option<u64>,
}

impl RetentionPolicy {
    /// What `watch --store` enforces inside the file: a week of age, a
    /// gigabyte of payload, a 256 MiB free-space floor. Compiled v1
    /// defaults, not tunables yet — per-policy knobs arrive with
    /// `report`/`diff`, when there is a reader worth tuning for.
    ///
    /// A week at 1 Hz / 60-per-chunk is ~10k chunks; at ~250 B per
    /// sample the payload bound, not the age bound, usually bites first.
    /// Either way the file cannot grow without bound.
    pub fn production() -> Self {
        Self {
            max_age: Some(Duration::from_secs(7 * 24 * 3_600)),
            max_payload_bytes: Some(1 << 30),
            min_free_bytes: Some(256 << 20),
        }
    }
}

/// What one [`ChunkStore::prune`] pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PruneOutcome {
    /// Chunks deleted.
    pub chunks_removed: u64,
    /// Samples those chunks held.
    pub samples_removed: u64,
    /// Payload bytes those chunks held.
    pub bytes_reclaimed: u64,
}

#[derive(Debug, Clone, Default)]
pub struct WindowRead {
    pub samples: Vec<RawSample>,
    pub corrupt_chunks_skipped: u64,
    pub truncated: bool,
}

/// What one [`ChunkStore::read_range`] pass returned.
#[derive(Debug, Clone, Default)]
pub struct RangeRead {
    /// Observations in `[start, end]`, in capture order, cumulative
    /// counters intact — the same shape analysis derives from live.
    pub samples: Vec<RawSample>,
    /// Chunks skipped as corrupt. Zero is the common case; nonzero is
    /// evidence about the *store file*, reported via tracing at read
    /// time, never an error.
    pub corrupt_chunks_skipped: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineRecord {
    pub name: String,
    pub format_version: u32,
    pub payload: Vec<u8>,
}

/// Versioned baseline payloads persisted beside history.
pub trait BaselineStore {
    fn store_baseline(&self, record: &BaselineRecord) -> Result<(), StorageError>;

    fn load_baseline(&self, name: &str) -> Result<Option<BaselineRecord>, StorageError>;
}

/// Persistent history, in domain terms. All methods take `&self`:
/// backends synchronize internally, so a sink can hold one store across
/// threads without an outer lock.
pub trait ChunkStore {
    /// Persist one sealed chunk. Enforces the policy's free-space floor
    /// first: a store that cannot guarantee the floor refuses loudly
    /// (the sink degrades) instead of writing into a full disk.
    fn store_chunk(
        &self,
        chunk: &StoredChunk,
        policy: &RetentionPolicy,
    ) -> Result<(), StorageError>;

    /// Observations in `[start, end]`, skipping corrupt chunks with a
    /// trace-level note each. Decodes only chunks overlapping the range.
    fn read_range(
        &self,
        start: MonotonicTimestamp,
        end: MonotonicTimestamp,
    ) -> Result<RangeRead, StorageError>;

    fn read_window(
        &self,
        start: MonotonicTimestamp,
        end: MonotonicTimestamp,
        max_samples: usize,
    ) -> Result<WindowRead, StorageError>;

    /// Enforce `max_age` then `max_payload_bytes`, oldest-first. Returns
    /// what left; a no-limits policy removes nothing and reports zeros.
    fn prune(&self, policy: &RetentionPolicy) -> Result<PruneOutcome, StorageError>;

    /// Stored payload bytes (envelope + JSON), maintained
    /// transactionally — O(1), no table scan, always consistent with
    /// what `prune` enforces against.
    fn payload_bytes(&self) -> Result<u64, StorageError>;

    /// Persist a session record; returns its store-assigned id.
    fn store_session(&self, meta: &SessionMeta) -> Result<u64, StorageError>;

    fn update_session(&self, id: u64, meta: &SessionMeta) -> Result<(), StorageError>;

    /// Load one session record; `None` for an unknown id. A corrupt
    /// record errors honestly — session metadata is tiny and
    /// irreplaceable, unlike bulk chunks.
    fn load_session(&self, id: u64) -> Result<Option<SessionMeta>, StorageError>;

    fn list_sessions(&self) -> Result<Vec<SessionMeta>, StorageError>;
}

#[cfg(test)]
mod tests {
    /// A synthetic boot id, so tests do not depend on the running system's.
    fn boot() -> ryuk_core::time::BootId {
        ryuk_core::time::BootId::new("test-boot").expect("non-empty")
    }

    use super::*;
    use ryuk_core::scheduler::WakeupDelay;

    /// Production defaults bound history on every axis: age, payload,
    /// and free-space floor. A `watch --store` run must never grow the
    /// file without bound on any of them.
    #[test]
    fn production_bounds_history_on_all_axes() {
        let policy = RetentionPolicy::production();
        assert_eq!(policy.max_age, Some(Duration::from_secs(7 * 24 * 3_600)));
        assert_eq!(policy.max_payload_bytes, Some(1 << 30));
        assert_eq!(policy.min_free_bytes, Some(256 << 20));
    }

    #[test]
    fn old_session_json_without_monotonic_anchors_still_loads() {
        let session: SessionMeta = serde_json::from_str(
            r#"{"id":1,"pid":2,"process_start_time":3,"wall_start_secs":4,"wall_end_secs":5,"outcome":"finished","samples":1,"dropped_samples":0,"chunk_format_version":1}"#,
        )
        .expect("old session");
        assert_eq!(session.monotonic_start_nanos, None);
        assert_eq!(session.monotonic_end_nanos, None);
        assert!(session.comm.is_empty());
        assert!(session.cmdline.is_empty());
        // Absent, not defaulted to "the current boot": a record that never
        // recorded its boot must not be read as one that did.
        assert_eq!(session.boot_id, None);
        // Same rule for the recording tick rate: absent means unknown, not
        // "whatever this machine happens to use".
        assert_eq!(session.recording_hz(), None);
    }

    #[test]
    fn provisional_metadata_finalizes_without_losing_identity() {
        let mut session =
            SessionMeta::provisional(42, 99, "worker", "worker --serve", Some(boot()), 100, 1);
        assert_eq!(session.outcome, "running");
        assert_eq!(session.wall_end_secs, 0);
        assert_eq!(session.monotonic_end_nanos, None);
        // Provisional identity comes from the process name — process
        // metadata, not a claim the user named it.
        assert_eq!(session.identity.program.value, "worker");
        assert_eq!(
            session.identity.program.source,
            ryuk_core::identity::Source::Process
        );
        assert_eq!(session.label(), "worker");
        session.finalize(160, 61, "target exited", 60, 2);
        assert_eq!(session.pid, 42);
        assert_eq!(session.comm, "worker");
        assert_eq!(session.cmdline, "worker --serve");
        assert_eq!(session.wall_end_secs, 160);
        assert_eq!(session.monotonic_end_nanos, Some(61));
        assert_eq!(session.samples, 60);
        assert_eq!(session.dropped_samples, 2);
    }

    #[test]
    fn old_session_json_without_identity_reads_anonymous() {
        // A record written before identity existed: absent fields mean
        // unknown, and the label falls back to the process — never an
        // invented program name.
        let session: SessionMeta = serde_json::from_str(
            r#"{"id":7,"pid":2,"process_start_time":3,"comm":"worker","wall_start_secs":4,"wall_end_secs":5,"outcome":"finished","samples":1,"dropped_samples":0,"chunk_format_version":1}"#,
        )
        .expect("old session");
        assert!(session.identity.is_anonymous());
        assert_eq!(
            session.identity.program.source,
            ryuk_core::identity::Source::Unknown
        );
        assert_eq!(session.label(), "worker");
    }

    #[test]
    fn old_session_json_without_environment_reads_unknown() {
        // A record written before environment capture: absent context means
        // unknown, never "same machine as this one".
        let session: SessionMeta = serde_json::from_str(
            r#"{"id":7,"pid":2,"process_start_time":3,"comm":"worker","wall_start_secs":4,"wall_end_secs":5,"outcome":"finished","samples":1,"dropped_samples":0,"chunk_format_version":1}"#,
        )
        .expect("old session");
        assert!(session.environment.is_empty());
        assert_eq!(session.environment.short_commit(), None);
    }

    #[test]
    fn environment_survives_a_storage_round_trip() {
        let mut session =
            SessionMeta::provisional(42, 99, "worker", "worker --serve", Some(boot()), 100, 1);
        session.environment = ryuk_core::identity::RunEnvironment {
            kernel_release: Some("6.8.0-52-generic".to_string()),
            git_commit: Some("8c1f2a9b4d3e5f60718293a4b5c6d7e8f90a1b2c".to_string()),
            git_branch: Some("main".to_string()),
            git_clean: Some(false),
            launcher: Some("run".to_string()),
            ryuk_version: Some("0.1.0".to_string()),
            interval_ms: Some(200),
            watchers: Some(vec!["cpu".to_string(), "rss".to_string()]),
        };
        let json = serde_json::to_string(&session).expect("serialize");
        let back: SessionMeta = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(session.environment, back.environment);
        assert_eq!(back.environment.short_commit(), Some("8c1f2a9b4d3e"));
    }

    #[test]
    fn identity_survives_a_storage_round_trip() {
        let mut session =
            SessionMeta::provisional(42, 99, "worker", "worker --serve", Some(boot()), 100, 1);
        session.set_program("my-server");
        session.set_version("v2.3.0");
        session.set_display_name("the good one");
        session.add_tag("Known-Good");
        session.add_tag("release");
        session.identity.experiment =
            Some(ryuk_core::identity::Attributed::user("parser-refactor"));
        let json = serde_json::to_string(&session).expect("serialize");
        let back: SessionMeta = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(session.identity, back.identity);
        assert_eq!(back.label(), "the good one");
        assert_eq!(back.identity.qualified(), "my-server@v2.3.0");
        assert!(back.identity.tags.contains("known-good"));
    }

    #[test]
    fn notes_validate_on_construction() {
        // Empty text annotates nothing; negative offsets and backwards
        // intervals address nowhere.
        assert!(SessionNote::try_new(1.0, None, None, String::new()).is_err());
        assert!(SessionNote::try_new(1.0, None, None, "   ".to_string()).is_err());
        assert!(SessionNote::try_new(-1.0, None, None, "x".to_string()).is_err());
        assert!(SessionNote::try_new(f64::NAN, None, None, "x".to_string()).is_err());
        assert!(SessionNote::try_new(5.0, Some(4.0), None, "x".to_string()).is_err());
        let point = SessionNote::try_new(
            42.3,
            None,
            Some("stall".to_string()),
            "cache off".to_string(),
        )
        .expect("point note");
        assert!(point.is_point());
        assert_eq!(point.label.as_deref(), Some("stall"));
        let span =
            SessionNote::try_new(42.3, Some(42.3), None, "x".to_string()).expect("zero-width span");
        assert!(span.is_point(), "a zero-width span is a point");
        let span =
            SessionNote::try_new(42.3, Some(49.7), None, "x".to_string()).expect("span note");
        assert!(!span.is_point());
    }

    #[test]
    fn old_session_json_without_notes_reads_empty() {
        let session: SessionMeta = serde_json::from_str(
            r#"{"id":7,"pid":2,"process_start_time":3,"comm":"worker","wall_start_secs":4,"wall_end_secs":5,"outcome":"finished","samples":1,"dropped_samples":0,"chunk_format_version":1}"#,
        )
        .expect("old session");
        assert!(session.notes.is_empty());
    }

    #[test]
    fn notes_survive_a_storage_round_trip() {
        let mut session =
            SessionMeta::provisional(42, 99, "worker", "worker --serve", Some(boot()), 100, 1);
        session.notes.push(
            SessionNote::try_new(
                42.3,
                None,
                Some("scheduler stall".to_string()),
                "cache disabled here".to_string(),
            )
            .expect("note"),
        );
        let json = serde_json::to_string(&session).expect("serialize");
        let back: SessionMeta = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(session.notes, back.notes);
    }

    #[test]
    fn display_name_survives_a_program_change() {
        let mut session =
            SessionMeta::provisional(42, 99, "worker", "worker --serve", Some(boot()), 100, 1);
        session.set_display_name("the good one");
        session.set_program("my-server");
        session.set_version("v2");
        assert_eq!(session.label(), "the good one");
    }

    #[test]
    fn tags_remove_cleanly() {
        let mut session =
            SessionMeta::provisional(42, 99, "worker", "worker --serve", Some(boot()), 100, 1);
        assert!(session.add_tag("release"));
        assert!(!session.add_tag("Release"), "normalized duplicate");
        assert!(session.remove_tag("RELEASE"));
        assert!(!session.remove_tag("release"));
    }

    #[test]
    fn scheduler_summary_preserves_loss_and_bounded_histogram() {
        let delays = vec![
            WakeupDelay {
                tid: 1,
                wakeup_at: MonotonicTimestamp::from_nanos(0),
                switch_in_at: MonotonicTimestamp::from_nanos(10_000),
            },
            WakeupDelay {
                tid: 1,
                wakeup_at: MonotonicTimestamp::from_nanos(20_000),
                switch_in_at: MonotonicTimestamp::from_nanos(6_000_000),
            },
        ];
        let summary =
            SchedulerSummary::from_delays(true, 3, &delays, 1, 2, 4).expect("attached summary");
        assert_eq!(summary.wakeups, 3);
        assert_eq!(summary.paired_delays, 2);
        assert_eq!(summary.lost_events, 2);
        assert_eq!(summary.delays_dropped, 4);
        assert_eq!(summary.p50_nanos, Some(10_000));
        assert_eq!(summary.p99_nanos, Some(5_980_000));
        assert_eq!(summary.histogram, [1, 0, 0, 0, 0, 1]);
        assert!(SchedulerSummary::from_delays(false, 0, &[], 0, 0, 0).is_none());
    }

    /// Coverage travels with the summary: a percentile computed over a
    /// partial filter is not the same measurement as one computed over every
    /// thread, so dropping coverage at persist time would launder a partial
    /// filter into a whole one.
    #[test]
    fn scheduler_summary_carries_coverage() {
        use ryuk_core::scheduler::SchedulerCoverage;

        let coverage = SchedulerCoverage {
            discovered: 8,
            registered: 7,
            unregistered: 1,
            ..SchedulerCoverage::default()
        };
        let summary =
            SchedulerSummary::from_delays_with_coverage(true, 3, &[], 1, 0, 0, Some(coverage))
                .expect("attached summary");
        assert_eq!(summary.coverage, Some(coverage));
        assert_eq!(
            summary
                .coverage
                .and_then(|coverage| coverage.limitation())
                .expect("partial coverage must say so"),
            "1 thread(s) not yet in the filter"
        );
        // And the coverage-less constructor stays coverage-less: `None`
        // means unknown, never "complete".
        let bare = SchedulerSummary::from_delays(true, 0, &[], 0, 0, 0).expect("summary");
        assert_eq!(bare.coverage, None);
    }
}
