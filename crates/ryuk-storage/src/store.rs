//! The storage boundary: what the profiler persists, in domain terms.
//!
//! Everything here names observations, events, sessions, and time
//! ranges — never tables, transactions, or files. `redb` specifics live
//! in [`crate::redb_store`]; a future backend reimplements this trait
//! and nothing else changes.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use ryuk_core::identity::{RunEnvironment, RunIdentity};
use ryuk_core::sample::RawSample;
use ryuk_core::scheduler::WakeupDelay;
use ryuk_core::time::MonotonicTimestamp;

use crate::chunk::StoredChunk;

/// What persistence can report going wrong. Corrupt *chunks* are
/// deliberately absent: a bad chunk is skipped by the reader, not an
/// error (see [`RangeRead`]).
#[derive(Debug, Error)]
pub enum StorageError {
    /// The store file cannot be opened or created (bad path, permission,
    /// a directory where the file should be).
    #[error("cannot open store at {path}: {reason}")]
    Open {
        /// The path that failed.
        path: String,
        /// Backend-reported cause.
        reason: String,
    },
    /// Another process holds the database open for writing.
    ///
    /// A *normal* state, not damage: it means an observer is recording into
    /// this file right now. redb takes an exclusive whole-file lock for a
    /// writable database, so a reader genuinely cannot look inside — which
    /// is why live data travels over a socket instead of through the store.
    /// Reporting this separately keeps "an observer is running" from reading
    /// as "this history is corrupt".
    #[error("store at {path} is being written by another process: {reason}")]
    Locked {
        /// The path that is locked.
        path: String,
        /// Backend-reported cause.
        reason: String,
    },
    /// A read transaction failed (I/O error under the database, not a
    /// corrupt chunk — those skip cleanly).
    #[error("storage read failed: {0}")]
    Read(String),
    /// A write transaction failed (I/O error, torn commit).
    #[error("storage write failed: {0}")]
    Write(String),
    /// A chunk key already exists: two chunks sharing an exact start
    /// timestamp. Practically impossible with real clocks (a chunk spans
    /// dozens of samples), so it fails the write loudly — and therefore
    /// countably — instead of silently overwriting history.
    #[error("chunk starting at {0} ns already stored")]
    DuplicateChunk(u64),
    /// The filesystem has less free space than the policy floor:
    /// persistence pauses, observation continues (AGENTS.md §26).
    #[error("disk low: {available} bytes free, policy floor is {floor}")]
    LowSpace {
        /// Bytes free for unprivileged writers.
        available: u64,
        /// The retention floor that refused the write.
        floor: u64,
    },
}

/// One thread's evidence within a run. Deliberately *paired* delays only:
/// unpaired wakeups cannot claim a latency, and inventing one would turn
/// "we do not know yet" into a number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SchedulerThreadSummary {
    /// Thread id.
    pub tid: i32,
    /// Paired wakeup→switch-in delays, in nanoseconds.
    pub delays_nanos: Vec<u64>,
    /// Paired delays contributing to this thread (same count as the
    /// vector above, but cheap for sorting/ordering before the vector is
    /// rebuilt on read).
    pub paired_delays: u64,
    /// Greatest single delay in nanoseconds, if any.
    pub max_nanos: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SchedulerSummary {
    /// Per-thread evidence, sorted by max delay descending then tid.
    #[serde(default)]
    pub threads: Vec<SchedulerThreadSummary>,
    pub source_attached: bool,
    /// How much of the target's thread group the source actually covered.
    ///
    /// `None` for a source with no thread filter (the synthetic one) and
    /// for records written before coverage was tracked, which is why it is
    /// optional rather than defaulted to "complete". `source_attached`
    /// alone cannot distinguish "watching every thread" from "watching most
    /// of them".
    #[serde(default)]
    pub coverage: Option<ryuk_core::scheduler::SchedulerCoverage>,
    pub wakeups: u64,
    pub paired_delays: u64,
    pub unpaired: u64,
    pub lost_events: u64,
    pub delays_dropped: u64,
    pub p50_nanos: Option<u64>,
    pub p99_nanos: Option<u64>,
    pub histogram: [u64; 6],
}

impl SchedulerSummary {
    pub fn from_delays(
        source_attached: bool,
        wakeups: u64,
        delays: &[WakeupDelay],
        unpaired: u64,
        lost_events: u64,
        delays_dropped: u64,
    ) -> Option<Self> {
        Self::from_delays_with_coverage(
            source_attached,
            wakeups,
            delays,
            unpaired,
            lost_events,
            delays_dropped,
            None,
        )
    }

    /// As [`Self::from_delays`], plus how much of the target's thread group
    /// the source actually covered.
    ///
    /// Coverage travels with the summary because a percentile computed over
    /// a partial filter is not the same measurement as one computed over
    /// every thread, and a reader cannot tell them apart without it.
    #[allow(clippy::too_many_arguments)]
    pub fn from_delays_with_coverage(
        source_attached: bool,
        wakeups: u64,
        delays: &[WakeupDelay],
        unpaired: u64,
        lost_events: u64,
        delays_dropped: u64,
        coverage: Option<ryuk_core::scheduler::SchedulerCoverage>,
    ) -> Option<Self> {
        if !source_attached {
            return None;
        }
        let mut sorted = delays
            .iter()
            .map(|delay| delay.delay().as_nanos().min(u64::MAX as u128) as u64)
            .collect::<Vec<_>>();
        sorted.sort_unstable();
        let mut histogram = [0u64; 6];
        for nanos in &sorted {
            // One classifier for stored, live, and viewer histograms.
            histogram[ryuk_core::scheduler::delay_bucket(*nanos)] += 1;
        }
        // Per-thread evidence: only paired delays can honestly claim a
        // delay. Grouped by tid so the UI can name a responsible thread
        // rather than averaging all of them into one meaningless number.
        let mut thread_map: std::collections::BTreeMap<i32, Vec<u64>> = Default::default();
        for delay in delays {
            thread_map
                .entry(delay.tid)
                .or_default()
                .push(delay.delay().as_nanos().min(u64::MAX as u128) as u64);
        }
        let mut threads: Vec<SchedulerThreadSummary> = thread_map
            .into_iter()
            .map(|(tid, mut delays)| {
                delays.sort_unstable();
                SchedulerThreadSummary {
                    tid,
                    paired_delays: delays.len() as u64,
                    max_nanos: delays.last().copied(),
                    delays_nanos: delays,
                }
            })
            .collect();
        threads.sort_by(|left, right| {
            right
                .max_nanos
                .cmp(&left.max_nanos)
                .then(left.tid.cmp(&right.tid))
        });
        Some(Self {
            source_attached,
            threads,
            coverage,
            wakeups,
            paired_delays: sorted.len() as u64,
            unpaired,
            lost_events,
            delays_dropped,
            p50_nanos: ryuk_core::stats::percentile_sorted(&sorted, 50.0),
            p99_nanos: ryuk_core::stats::percentile_sorted(&sorted, 99.0),
            histogram,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEventRecord {
    pub kind: String,
    pub tick: u64,
    pub description: String,
}

/// A named interval of a run whose surrounding evidence is preserved.
///
/// The bounds are absolute monotonic nanoseconds on the run's own clock —
/// the only clock that means the same thing inside one session. Offsets
/// from the run's start are stored alongside for display, so a report
/// never has to reconstruct them from a tick map.
///
/// This is metadata, not a second copy of the samples. Retention consults
/// these ranges and keeps whole chunks that overlap them (AGENTS.md §13,
/// §25: rare evidence outlives repetitive samples).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvidenceRangeRecord {
    /// Short stable name, e.g. `anomaly-cpu` at a given tick.
    pub name: String,
    /// Why this interval was kept — the observed excursion.
    pub reason: String,
    /// Start on the run's monotonic clock.
    pub start_nanos: u64,
    /// End on the run's monotonic clock.
    pub end_nanos: u64,
    /// Seconds from the run's start to `start_nanos`.
    pub start_offset_secs: f64,
    /// Seconds from the run's start to `end_nanos`.
    pub end_offset_secs: f64,
}

/// A human note pinned to a point or interval of a run.
///
/// Notes are interpretation layered over evidence: they live in the
/// session record beside identity, never inside the sample chunks, so
/// editing them cannot rewrite measurements. Addressing is by offset
/// from the run's start in seconds — stable across reloads and readable
/// without a tick map.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionNote {
    /// Seconds from the run's start. Always finite and non-negative.
    pub start_offset_secs: f64,
    /// End of an interval note. `None` is a point note; `Some` is always
    /// at or after the start.
    #[serde(default)]
    pub end_offset_secs: Option<f64>,
    /// Short marker, e.g. `startup`, `scheduler stall`, `regression`.
    #[serde(default)]
    pub label: Option<String>,
    /// What was learned. Never empty — an empty note annotates nothing.
    pub text: String,
}

impl SessionNote {
    /// Build a note, refusing what must not be stored: empty text, negative
    /// offsets, NaN, and backwards intervals. The error names the refusal
    /// because annotation input comes from humans and scripts alike.
    pub fn try_new(
        start_offset_secs: f64,
        end_offset_secs: Option<f64>,
        label: Option<String>,
        text: String,
    ) -> Result<Self, String> {
        if text.trim().is_empty() {
            return Err("note text must not be empty".to_string());
        }
        if !start_offset_secs.is_finite() || start_offset_secs < 0.0 {
            return Err("note offset must be a finite, non-negative number of seconds".to_string());
        }
        if let Some(end) = end_offset_secs
            && (!end.is_finite() || end < start_offset_secs)
        {
            return Err("note end must be finite and at or after its start".to_string());
        }
        let label = label
            .map(|label| label.trim().to_string())
            .filter(|label| !label.is_empty());
        Ok(Self {
            start_offset_secs,
            end_offset_secs,
            label,
            text: text.trim().to_string(),
        })
    }

    /// Whether the note covers one instant rather than a span.
    pub fn is_point(&self) -> bool {
        self.end_offset_secs
            .is_none_or(|end| end <= self.start_offset_secs)
    }
}

/// One finished profiling session, retained longest of all (AGENTS.md
/// §25): it is the index entry a future `report`/`diff` command joins
/// history against. Wall times are plain seconds since the Unix epoch —
/// display data captured by the caller, never a clock read hidden inside
/// storage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionMeta {
    /// Store-assigned id, from [`ChunkStore::store_session`]. Zero means
    /// unassigned (a freshly built record, not yet stored).
    pub id: u64,
    /// Watched PID.
    pub pid: i32,
    /// Kernel `(pid, start_time)` identity of the target.
    pub process_start_time: u64,
    /// Target process name captured at attach time.
    #[serde(default)]
    pub comm: String,
    /// Target command line captured at attach time.
    #[serde(default)]
    pub cmdline: String,
    /// Which boot this session was recorded on.
    ///
    /// Monotonic readings restart at zero on reboot, so a session's
    /// timestamps are only interpretable against the boot that produced
    /// them. Stored rather than re-derived so a reader never has to guess:
    /// `None` means the record predates boot identity, which selects the
    /// pre-namespacing chunk layout instead of being treated as "the
    /// current boot".
    #[serde(default)]
    pub boot_id: Option<ryuk_core::time::BootId>,
    /// `CLK_TCK` on the machine that recorded this run.
    ///
    /// CPU percentages are derived from cumulative tick counters, so the
    /// producer's tick rate is part of the evidence. `None` means the record
    /// predates this field: CPU% must be reported as unavailable, never
    /// recomputed with the reader's tick rate (REVIEW §5.5).
    #[serde(default)]
    pub clock_ticks_per_second: Option<u64>,
    /// Session start, Unix seconds.
    pub wall_start_secs: u64,
    /// Monotonic reading captured at session start, in nanoseconds.
    #[serde(default)]
    pub monotonic_start_nanos: Option<u64>,
    /// Session end, Unix seconds.
    pub wall_end_secs: u64,
    /// Monotonic reading captured at session end, in nanoseconds.
    #[serde(default)]
    pub monotonic_end_nanos: Option<u64>,
    /// How the run ended, in the session's own words.
    pub outcome: String,
    /// Observations the sink received.
    pub samples: u64,
    /// Pipeline drops during the run.
    pub dropped_samples: u64,
    #[serde(default)]
    pub scheduler: Option<SchedulerSummary>,
    #[serde(default)]
    pub events: Vec<SessionEventRecord>,
    #[serde(default)]
    pub events_dropped: u64,
    /// Named intervals whose samples retention must keep.
    #[serde(default)]
    pub evidence_ranges: Vec<EvidenceRangeRecord>,
    /// Chunk envelope version the samples were written with.
    pub chunk_format_version: u32,
    /// Run identity: program, version, display name, tags, experiment.
    ///
    /// Defaults to anonymous for records written before identity existed —
    /// absent means unknown, never a program the user named. Raw evidence
    /// and this metadata are stored in the same session record but edited
    /// independently: annotating a run never rewrites its samples.
    #[serde(default)]
    pub identity: RunIdentity,
    /// The context the run was measured under (kernel, git state, launcher).
    /// Absent on pre-environment records — and absent renders as unknown,
    /// never as "same machine".
    #[serde(default)]
    pub environment: RunEnvironment,
    /// Human notes pinned to points or intervals. Interpretation layered
    /// over evidence: editable without touching a single sample chunk,
    /// absent (not empty-meaningful) on records that predate notes.
    #[serde(default)]
    pub notes: Vec<SessionNote>,
}

impl SessionMeta {
    #[allow(clippy::too_many_arguments)]
    pub fn provisional(
        pid: i32,
        process_start_time: u64,
        comm: impl Into<String>,
        cmdline: impl Into<String>,
        boot_id: Option<ryuk_core::time::BootId>,
        wall_start_secs: u64,
        monotonic_start_nanos: u64,
    ) -> Self {
        let comm: String = comm.into();
        Self {
            id: 0,
            pid,
            process_start_time,
            comm: comm.clone(),
            cmdline: cmdline.into(),
            boot_id,
            // Provisional records have not captured any ticks yet.
            clock_ticks_per_second: None,
            wall_start_secs,
            monotonic_start_nanos: Some(monotonic_start_nanos),
            wall_end_secs: 0,
            monotonic_end_nanos: None,
            outcome: "running".to_string(),
            samples: 0,
            dropped_samples: 0,
            scheduler: None,
            events: Vec::new(),
            events_dropped: 0,
            evidence_ranges: Vec::new(),
            chunk_format_version: crate::chunk::CHUNK_FORMAT_VERSION,
            // Generated from the process name, attributed as generated —
            // the last step of the precedence chain, never an overwrite of
            // something the user said.
            identity: RunIdentity::from_comm(&comm),
            notes: Vec::new(),
            // Provisional: no capture has happened yet, so no context to
            // record. The finalized record carries the real environment.
            environment: RunEnvironment::default(),
        }
    }

    /// The producer's tick rate, when the record carries it. Zero is not a
    /// usable divisor and does not count as a recorded rate.
    pub fn recording_hz(&self) -> Option<u64> {
        self.clock_ticks_per_second.filter(|hz| *hz > 0)
    }

    /// The monotonic range this session recorded, when both anchors exist.
    ///
    /// One accessor so every reader (report, diff, trend, TUI) refuses a
    /// half-anchored record the same way instead of each casting the two
    /// fields separately.
    pub fn recorded_range(&self) -> Option<(MonotonicTimestamp, MonotonicTimestamp)> {
        let start = self.monotonic_start_nanos?;
        let end = self.monotonic_end_nanos?;
        Some((
            MonotonicTimestamp::from_nanos(start),
            MonotonicTimestamp::from_nanos(end),
        ))
    }

    /// What a human calls this run: the identity label when it says
    /// anything, otherwise the process name it was recorded under.
    pub fn label(&self) -> String {
        if !self.identity.is_anonymous() {
            return self.identity.label();
        }
        if self.comm.trim().is_empty() {
            return format!("pid {}", self.pid);
        }
        self.comm.clone()
    }

    /// Set the program name explicitly, attributed to the user.
    pub fn set_program(&mut self, program: impl Into<String>) {
        self.identity.program = ryuk_core::identity::Attributed::user(program.into());
    }

    /// Set the version label explicitly, attributed to the user.
    pub fn set_version(&mut self, version: impl Into<String>) {
        self.identity.program_version = Some(ryuk_core::identity::Attributed::user(version.into()));
    }

    /// Set a user-chosen display name. Never overwritten by anything else.
    pub fn set_display_name(&mut self, name: impl Into<String>) {
        self.identity.display_name = Some(ryuk_core::identity::Attributed::user(name.into()));
    }

    /// Set experiment/group membership. A reference by name, not a copy:
    /// run data is never duplicated into the group.
    pub fn set_experiment(&mut self, experiment: impl Into<String>) {
        self.identity.experiment = Some(ryuk_core::identity::Attributed::user(experiment.into()));
    }

    /// Remove experiment/group membership.
    pub fn clear_experiment(&mut self) {
        self.identity.experiment = None;
    }

    /// Add a tag. Returns whether it was new.
    pub fn add_tag(&mut self, tag: &str) -> bool {
        self.identity.tags.insert(tag)
    }

    /// Remove a tag. Returns whether one was removed.
    pub fn remove_tag(&mut self, tag: &str) -> bool {
        self.identity.tags.remove(tag)
    }
}

/// A stored session as a resolution candidate.
///
/// The store file is the candidate list: every session in it answers the
/// same questions the catalog would ask, so `--store file.redb` resolves
/// references without touching the catalog at all.
impl ryuk_core::runref::Candidate for SessionMeta {
    fn session_id(&self) -> u64 {
        self.id
    }
    fn pid(&self) -> i32 {
        self.pid
    }
    fn program(&self) -> &str {
        self.identity.program.value.as_str()
    }
    fn program_version(&self) -> Option<&str> {
        self.identity
            .program_version
            .as_ref()
            .map(|version| version.value.as_str())
    }
    fn display_name(&self) -> Option<&str> {
        self.identity
            .display_name
            .as_ref()
            .map(|name| name.value.as_str())
    }
    fn tags(&self) -> &ryuk_core::identity::Tags {
        &self.identity.tags
    }
    fn experiment(&self) -> Option<&str> {
        self.identity
            .experiment
            .as_ref()
            .map(|experiment| experiment.value.as_str())
    }
    fn wall_start_secs(&self) -> u64 {
        self.wall_start_secs
    }
    fn is_live(&self) -> bool {
        // Stored sessions are finalized by definition; liveness lives in
        // the trackers, which Stage F wires into resolution.
        false
    }
    fn describe(&self) -> String {
        format!("{}  {}", self.id, self.label())
    }
}

impl SessionMeta {
    pub fn finalize(
        &mut self,
        wall_end_secs: u64,
        monotonic_end_nanos: u64,
        outcome: impl Into<String>,
        samples: u64,
        dropped_samples: u64,
    ) {
        self.wall_end_secs = wall_end_secs;
        self.monotonic_end_nanos = Some(monotonic_end_nanos);
        self.outcome = outcome.into();
        self.samples = samples;
        self.dropped_samples = dropped_samples;
    }
}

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
