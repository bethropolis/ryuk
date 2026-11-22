//! Session records: the index entry a stored run is joined against.

use serde::{Deserialize, Serialize};

use ryuk_core::identity::{RunEnvironment, RunIdentity};
use ryuk_core::time::MonotonicTimestamp;

use crate::scheduler_summary::SchedulerSummary;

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
