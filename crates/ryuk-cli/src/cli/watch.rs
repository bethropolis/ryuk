//! `ryuk watch` — the core sampler loop (PROJECT_GUIDE §1, Runtime Flow).
//!
//! Every timing decision is anchored on `Instant` deadlines derived from
//! the previous *absolute* deadline. A loop that sleeps for `interval`
//! each iteration accumulates drift; over hours that becomes bucket
//! boundaries that lie by minutes.

use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(feature = "ebpf")]
use ryuk_collect::EbpfSchedulerSource;
use ryuk_collect::{
    CollectError, ProcessDetails, SchedulerSource, clock_ticks_per_second, monotonic_nanos,
    process_details,
};
use ryuk_core::live::{FinalReport, LiveHeader, StoreProgress};
use ryuk_core::plan::{
    ObservationPlan, WATCHER_CONTEXT_SWITCHES, WATCHER_CPU, WATCHER_IO, WATCHER_MEMORY,
    WATCHER_SCHEDULER,
};
use ryuk_core::sample::RawSample;
use ryuk_core::scheduler::{SchedulerCoverage, WakeupDelay};
use ryuk_runtime::{
    CancellationToken, LiveBroadcaster, SamplingGap, Session, SessionEvent, SessionObserver,
    SessionOutcome, TelemetryLoss, broadcaster::DEFAULT_MAX_CLIENTS,
};
use ryuk_storage::{
    CHUNK_FORMAT_VERSION, ChunkStore, DEFAULT_CHUNK_CAPACITY, RedbStore, RetentionPolicy,
    SchedulerSummary, SessionEventRecord, SessionMeta, SinkSummary, StoragePaths, StorageSink,
    live_socket,
};
use usage::{Args, RunWith};

use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_USAGE};
use crate::settings::Settings;
use crate::ui;
use ryuk_core::time::fmt_latency;

/// Bytes in a kibibyte, for IEC byte formatting in the report.
const MAX_PERSISTED_EVENTS: usize = 256;
/// Percent conversion factor for CPU ratios.
const PERCENT: f64 = 100.0;
/// The watcher names this phase knows. Validated so a typo in
/// `watchers` fails loudly instead of silently reporting nothing.
const KNOWN_WATCHERS: [&str; 5] = [
    WATCHER_CPU,
    WATCHER_MEMORY,
    WATCHER_CONTEXT_SWITCHES,
    WATCHER_IO,
    WATCHER_SCHEDULER,
];

/// A process to watch, given on the command line as a numeric PID.
///
/// Later phases accept other target forms (spawning a command); Phase 1
/// watches a process that already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetSpec {
    /// The numeric process id.
    pub pid: i32,
}

/// Why a command-line word could not be read as a target process.
#[derive(Debug)]
pub struct TargetSpecError(String);

impl std::fmt::Display for TargetSpecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TargetSpecError {}

impl std::str::FromStr for TargetSpec {
    type Err = TargetSpecError;

    fn from_str(word: &str) -> Result<Self, Self::Err> {
        match word.parse::<i32>() {
            Ok(pid) if pid > 0 => Ok(TargetSpec { pid }),
            _ => Err(TargetSpecError(format!(
                "'{word}' is not a process id (a numeric PID is required)"
            ))),
        }
    }
}

/// Watch one process and print a plain-text report when the run ends.
#[derive(Args, Debug)]
pub struct Watch {
    /// PID of the process to watch.
    pub target: TargetSpec,

    /// How long to watch, e.g. "10s", "5m", "1h30m". Overrides
    /// `duration` from settings; one of the two is required.
    #[usage(long)]
    pub duration: Option<String>,

    /// Milliseconds between samples, overriding `interval_ms` from
    /// settings for this run.
    #[usage(long, setting = "interval_ms")]
    pub interval_ms: Option<u64>,

    /// Persist chunked history to this redb file, overriding `store`
    /// from settings for this run. Unset (flag and setting both absent):
    /// observe and report without writing history.
    #[usage(long, setting = "store")]
    pub store: Option<String>,

    /// Publish observations to a local socket while the run proceeds, so
    /// `ryuk tui` can watch it live. Overrides `live` from settings.
    #[usage(long, setting = "live")]
    pub live: Option<bool>,

    /// Capture profile: light, balanced, scheduler, evidence, forensic.
    /// Resolves to cadence + watcher set; explicit flags still win. Defaults
    /// to the configured profile or balanced when none is set.
    #[usage(long)]
    pub profile: Option<String>,

    /// Logical workload name, e.g. `my-server`. Recorded as user-supplied;
    /// without it the program name falls back to the process name.
    #[usage(long)]
    pub program: Option<String>,

    /// Version label, e.g. `v2.3.0`. Opaque and unparsed — any string.
    #[usage(long)]
    pub version: Option<String>,

    /// Free-form tags, e.g. `--tag release --tag cache-on`. Normalized to
    /// lowercase; duplicates collapse.
    #[usage(long)]
    pub tag: Vec<String>,

    /// User-chosen display name. Never overwritten by metadata changes.
    #[usage(long)]
    pub name: Option<String>,

    /// Experiment/group membership, by name. A reference, not a copy.
    #[usage(long)]
    pub experiment: Option<String>,
}

/// Identity flags shared by every command that creates a run.
///
/// One struct, one application rule: explicit flags fill the identity first,
/// discovery fills what is left, and whatever remains falls back to the
/// process name. Discovery hooks slot between the two without touching the
/// call sites — which is why the launch context they need travels here too.
#[derive(Debug, Clone, Default)]
pub(crate) struct IdentityArgs {
    pub program: Option<String>,
    pub version: Option<String>,
    pub tag: Vec<String>,
    pub name: Option<String>,
    pub experiment: Option<String>,
    /// Which command created the run: `run`, `watch`, `attach`, `daemon`.
    /// Record provenance for the environment section, not a metric.
    pub launcher: &'static str,
    /// `argv[0]` of a launched child (`run` only): the program-name
    /// discovery source when no explicit `--program` was given.
    pub argv0: Option<String>,
}

impl IdentityArgs {
    /// Apply explicit values onto a provisional identity. Empty strings are
    /// refused rather than stored: an empty program name is not a name, and
    /// storing one would make the run anonymous-by-accident.
    pub fn apply(&self, identity: &mut ryuk_core::identity::RunIdentity) {
        use ryuk_core::identity::Attributed;

        if let Some(program) = self
            .program
            .as_ref()
            .map(|name| name.trim())
            .filter(|name| !name.is_empty())
        {
            identity.program = Attributed::user(program.to_string());
        }
        if let Some(version) = self
            .version
            .as_ref()
            .map(|version| version.trim())
            .filter(|version| !version.is_empty())
        {
            identity.program_version = Some(Attributed::user(version.to_string()));
        }
        if let Some(name) = self
            .name
            .as_ref()
            .map(|name| name.trim())
            .filter(|name| !name.is_empty())
        {
            identity.display_name = Some(Attributed::user(name.to_string()));
        }
        if let Some(experiment) = self
            .experiment
            .as_ref()
            .map(|experiment| experiment.trim())
            .filter(|experiment| !experiment.is_empty())
        {
            identity.experiment = Some(Attributed::user(experiment.to_string()));
        }
        for tag in &self.tag {
            identity.tags.insert(tag);
        }
    }
}

impl<'a> RunWith<&'a Settings> for Watch {
    type Output = ExitCode;

    fn run_with(self, settings: &'a Settings) -> Self::Output {
        run(self, settings)
    }
}

/// How a run ended — printed as the closing line of the report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunOutcome {
    /// The requested duration elapsed with the target still alive.
    DurationElapsed,
    /// The target exited mid-run, after the given sample index.
    TargetExited { tick: u64 },
    /// The PID came back as a different process (kernel PID reuse).
    IdentityChanged { tick: u64 },
    /// The observer was cancelled by the caller.
    Cancelled { tick: u64 },
}

impl From<SessionOutcome> for RunOutcome {
    /// Bridge the session lifecycle into the report's closing line.
    /// `samples` counts observations; the user-visible line keeps the
    /// historical `tick` wording.
    fn from(outcome: SessionOutcome) -> Self {
        match outcome {
            SessionOutcome::DurationElapsed => RunOutcome::DurationElapsed,
            SessionOutcome::TargetExited { samples } => RunOutcome::TargetExited { tick: samples },
            SessionOutcome::IdentityChanged { samples } => {
                RunOutcome::IdentityChanged { tick: samples }
            }
            SessionOutcome::Cancelled { samples } => RunOutcome::Cancelled { tick: samples },
        }
    }
}

impl RunOutcome {
    fn describe(self) -> String {
        match self {
            RunOutcome::DurationElapsed => "target still running at duration end".to_string(),
            RunOutcome::TargetExited { tick } => format!("target exited after tick {tick}"),
            RunOutcome::IdentityChanged { tick } => {
                format!("pid reused by a new process after tick {tick} (not the original target)")
            }
            RunOutcome::Cancelled { tick } => format!("observer cancelled after tick {tick}"),
        }
    }
}

/// Run one watch: resolve the duration, attach, sample on absolute
/// deadlines, then print the plain report (theming is Phase 5).
#[allow(clippy::needless_borrow)]
fn run(args: Watch, settings: &Settings) -> ExitCode {
    // Apply the profile before reading settings: a profile replaces the
    // cadence and watcher set, so the rest of this function reads those.
    // Validate only after that replacement — a bad value from the config
    // file is irrelevant when a profile overrides it, and validating here
    // used to reject every `--profile` because the placeholder names were
    // not real watchers.
    let mut settings = (*settings).clone();
    if let Some(profile) = args.profile.as_deref()
        && let Err(message) = apply_profile(&mut settings, profile, args.interval_ms)
    {
        eprintln!("ryuk: {message}");
        return ExitCode::from(EXIT_USAGE);
    }
    // The flag wins over the resolved setting for this run (the CLI layer
    // is part of the same resolution, but the flag is per-invocation).
    let interval_ms = args.interval_ms.unwrap_or(settings.interval_ms);
    if interval_ms == 0 {
        eprintln!("ryuk: `interval_ms` must be at least 1");
        return ExitCode::from(EXIT_USAGE);
    }
    let interval = Duration::from_millis(interval_ms);

    let duration_text = args.duration.as_deref().or(settings.duration.as_deref());
    let Some(duration_text) = duration_text else {
        eprintln!(
            "ryuk: no duration given — pass --duration (e.g. --duration 10s) \
             or set `duration` in ryuk.toml"
        );
        return ExitCode::from(EXIT_USAGE);
    };
    let duration = match parse_duration(duration_text) {
        Ok(duration) => duration,
        Err(message) => {
            eprintln!("ryuk: {message}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    if let Err(message) = validate_watchers(&settings) {
        eprintln!("ryuk: {message}");
        return ExitCode::from(EXIT_USAGE);
    }

    let pid = args.target.pid;
    let plan = ObservationPlan::from_watchers(
        &settings.watchers,
        settings.pss_every_n_ticks,
        settings.io_every_n_ticks,
    );
    let wall_start_secs = unix_secs_now();
    let monotonic_start_nanos = monotonic_nanos();
    let session = match Session::attach(pid, plan, interval, duration) {
        Ok(session) => session,
        // Target missing *at start* is a usage error (exit 1): the
        // command line named something that is not there.
        Err(CollectError::NoSuchProcess(_)) => {
            eprintln!("ryuk: no process with pid {pid}");
            return ExitCode::from(EXIT_USAGE);
        }
        Err(error) => {
            eprintln!("ryuk: cannot attach to pid {pid}: {error}");
            return ExitCode::from(EXIT_RUN_FAILED);
        }
    };
    tracing::info!(pid, start_time = session.start_time(), "watching process");

    // Scheduler telemetry arms here when the plan wants it: an
    // attached source streams events through the per-tick drain, and
    // `None` (feature off, or the load refused) degrades to the
    // report's "unavailable" line. The plan is the cost switch either
    // way — nothing attaches unless the watcher is on.
    let mut session = session;
    if plan.scheduler
        && let Some(source) = maybe_scheduler_source(pid)
    {
        session = session.with_scheduler_source(source);
    }

    // The flag wins over the resolved setting for this run (the CLI layer
    // is part of the same resolution, but the flag is per-invocation).
    let store_path = args.store.as_deref().or(settings.store.as_deref());
    let live_enabled = args.live.unwrap_or(settings.live);
    if let Some(path) = store_path {
        // `comm`/`cmdline` are not needed for a stored session — the store
        // gets them from `process_details` in `run_attached`'s path — but a
        // live viewer's header does carry them, so read them here.
        let details = process_details(pid).unwrap_or(ProcessDetails {
            comm: String::new(),
            cmdline: String::new(),
            start_time: session.start_time(),
        });
        let start = SessionStart {
            wall_secs: wall_start_secs,
            monotonic_nanos: monotonic_start_nanos,
            comm: details.comm.clone(),
            cmdline: details.cmdline.clone(),
            identity: IdentityArgs {
                program: args.program,
                version: args.version,
                tag: args.tag,
                name: args.name,
                experiment: args.experiment,
                launcher: "watch",
                argv0: None,
            },
        };
        let cancellation = attach_live(
            pid,
            &details,
            &start,
            live_enabled,
            interval,
            path,
            Cancellation::none(),
        );
        return run_with_store(
            session,
            plan,
            interval,
            path,
            start,
            &settings,
            cancellation,
        );
    }

    // The session owns the attach → sample → finalize lifecycle
    // (absolute deadlines, death/reuse handling); this command owns
    // parsing, the plan, and the final report.
    let run = match session.run() {
        Ok(run) => run,
        Err(error) => {
            eprintln!("ryuk: sampling failed: {error}");
            return ExitCode::from(EXIT_RUN_FAILED);
        }
    };
    let outcome = RunOutcome::from(run.outcome);
    tracing::info!(samples = run.samples.len(), outcome = %outcome.describe(), "run finalized");

    Report {
        pid,
        start_time: run.start_time,
        interval,
        elapsed_secs: run.elapsed.as_secs_f64(),
        samples: &run.samples,
        gaps: &run.gaps,
        events: &run.events,
        loss: run.loss,
        outcome,
        hz: clock_ticks_per_second(),
        settings: &settings,
        scheduler: SchedulerReport {
            wanted: plan.scheduler,
            attached: run.scheduler_source_attached,
            coverage: run.scheduler_coverage,
            wakeups: run.scheduler_wakeups,
            delays: &run.scheduler_delays,
            delays_dropped: run.scheduler_delays_dropped,
            unpaired: run.scheduler_unpaired,
            lost_events: run.loss.lost_scheduler_events,
        },
        storage: None,
    }
    .print();

    ExitCode::from(EXIT_OK)
}

/// Attach the eBPF scheduler source for `pid`.
///
/// `None` degrades to sourceless profiling with exactly one warning on
/// stderr — basic profiling continues either way (PLAN.md §8.3). The
/// warning names the cause for the configuration at hand (build
/// without the feature, or a refused load), so the report's
/// "unavailable" line never leaves the operator guessing.
#[cfg(feature = "ebpf")]
fn maybe_scheduler_source(pid: i32) -> Option<Box<dyn SchedulerSource>> {
    match EbpfSchedulerSource::attach(pid) {
        Ok(source) => Some(Box::new(source)),
        Err(error) => {
            eprintln!(
                "ryuk: scheduler tracing unavailable ({error}); continuing without wakeup telemetry"
            );
            None
        }
    }
}

/// Without the `ebpf` build there is no loader to attempt: same
/// degrade-and-warn contract, with the build named as the cause.
#[cfg(not(feature = "ebpf"))]
fn maybe_scheduler_source(_pid: i32) -> Option<Box<dyn SchedulerSource>> {
    eprintln!(
        "ryuk: scheduler tracing unavailable (binary built without the `ebpf` feature); continuing without wakeup telemetry"
    );
    None
}

/// Wall-clock seconds since the Unix epoch, for session records.
/// Display metadata captured by the caller — never a clock read hidden
/// inside storage. Falls back to zero on a pre-epoch clock, which cannot
/// happen on a running Linux system; the record stays well-formed either
/// way.
fn unix_secs_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

struct SessionStart {
    wall_secs: u64,
    monotonic_nanos: u64,
    comm: String,
    cmdline: String,
    /// What the user named this run, if anything, plus the launch context
    /// discovery needs. Explicit flags fill the stored identity first,
    /// discovery fills what is left, the process name is the fallback.
    identity: IdentityArgs,
}

/// How a run may be stopped, and who else gets to know about it.
///
/// The two cancellation halves travel together because they are two ends of
/// The token and the observer travel together because both answer "who else
/// is connected to this run": whoever may stop it, and whoever may watch it.
/// A caller that wires up one and forgets the other gets a session that
/// cannot be stopped from outside, or one nobody can see.
pub(crate) struct Cancellation {
    /// Requested in-process, and read by the engine's degraded path. A
    /// signal handler calls the same method, which is why one mechanism
    /// covers both: setting the flag and waking the kernel wait are one
    /// call.
    token: Option<CancellationToken>,
    /// Where progress is published, and the socket it is published to,
    /// when live streaming is enabled.
    observer: Option<Arc<dyn SessionObserver>>,
    live: Option<LiveSession>,
}

impl Cancellation {
    /// No external cancellation: the session still mints its own endpoint,
    /// so `Ctrl-C` on a foreground `watch` ends the run at the next tick.
    pub(crate) fn none() -> Self {
        Self {
            token: None,
            observer: None,
            live: None,
        }
    }

    /// Stoppable from outside, for a daemon that installs signal handlers.
    pub(crate) fn with_token(token: CancellationToken) -> Self {
        Self {
            token: Some(token),
            observer: None,
            live: None,
        }
    }

    /// Publish progress to `observer`, for a live session.
    pub(crate) fn with_observer(
        mut self,
        observer: Arc<dyn SessionObserver>,
        live: LiveSession,
    ) -> Self {
        self.observer = Some(observer);
        self.live = Some(live);
        self
    }

    /// The live session, once a run has wired one up.
    fn live(&self) -> Option<&LiveSession> {
        self.live.as_ref()
    }

    /// Apply this run's wiring to `session`.
    fn apply(self, session: Session) -> Session {
        let session = match self.token {
            Some(token) => session.with_cancellation(token),
            None => session,
        };
        match self.observer {
            Some(observer) => session.with_observer(observer),
            None => session,
        }
    }
}

pub(crate) fn run_attached(
    pid: i32,
    duration: Option<Duration>,
    store_path: &str,
    settings: &Settings,
    cancellation: Cancellation,
    live_enabled: bool,
    identity: IdentityArgs,
) -> ExitCode {
    if settings.interval_ms == 0 {
        eprintln!("ryuk: `interval_ms` must be at least 1");
        return ExitCode::from(EXIT_USAGE);
    }
    if let Err(message) = validate_watchers(settings) {
        eprintln!("ryuk: {message}");
        return ExitCode::from(EXIT_USAGE);
    }
    let interval = Duration::from_millis(settings.interval_ms);
    let plan = ObservationPlan::from_watchers(
        &settings.watchers,
        settings.pss_every_n_ticks,
        settings.io_every_n_ticks,
    );
    let details = match process_details(pid) {
        Ok(details) => details,
        Err(error) => {
            eprintln!("ryuk: cannot inspect pid {pid}: {error}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let start = SessionStart {
        wall_secs: unix_secs_now(),
        monotonic_nanos: monotonic_nanos(),
        comm: details.comm.clone(),
        cmdline: details.cmdline.clone(),
        identity,
    };
    // The live socket is bound before sampling starts, so a viewer that
    // connects in the first moments finds a listener rather than concluding
    // the session does not publish.
    let cancellation = attach_live(
        pid,
        &details,
        &start,
        live_enabled,
        interval,
        store_path,
        cancellation,
    );
    let session = match duration {
        Some(duration) => Session::attach(pid, plan, interval, duration),
        None => Session::attach_indefinite(pid, plan, interval),
    };
    let mut session = match session {
        Ok(session) => session,
        Err(CollectError::NoSuchProcess(_)) => {
            eprintln!("ryuk: no process with pid {pid}");
            return ExitCode::from(EXIT_USAGE);
        }
        Err(error) => {
            eprintln!("ryuk: cannot attach to pid {pid}: {error}");
            return ExitCode::from(EXIT_RUN_FAILED);
        }
    };
    if plan.scheduler
        && let Some(source) = maybe_scheduler_source(pid)
    {
        session = session.with_scheduler_source(source);
    }
    if settings.adaptive || settings.anomaly_detection {
        // The producer's CLK_TCK, not the viewer's: a viewer on another
        // machine must not reinterpret the target's CPU counters.
        session = session.with_detector(
            ryuk_analysis::AnomalyPolicy::balanced(),
            clock_ticks_per_second(),
        );
    }
    if settings.adaptive {
        session = session.with_adaptive(ryuk_analysis::AdaptivePolicy::balanced());
    }
    run_with_store(
        session,
        plan,
        interval,
        store_path,
        start,
        settings,
        cancellation,
    )
}

/// The live socket a run published to, kept past the run so the report can
/// name it and the socket can be cleaned up if the process died before its
/// `Drop`.
#[derive(Debug, Clone)]
pub(crate) struct LiveSession {
    socket: std::path::PathBuf,
    broadcaster: Arc<LiveBroadcaster>,
}

impl LiveSession {
    /// Remove a socket left behind by an abnormal exit.
    ///
    /// A clean exit unlinks it in the broadcaster's `Drop`; this is the
    /// belt-and-braces path for a panic or a `SIGKILL`, so a recycled PID
    /// does not inherit a dead session's socket.
    fn cleanup(&self) {
        if self.socket.exists() {
            tracing::debug!(socket = %self.socket.display(), "removing a stale live socket");
            let _ = std::fs::remove_file(&self.socket);
        }
    }
}

/// Bind this session's live socket and hand the observer to `cancellation`.
///
/// Shared by `watch` and `attach`, because a foreground run and a background
/// observer are the same observation with a different lifetime, and a viewer
/// should not have to care which one it is watching.
fn attach_live(
    pid: i32,
    details: &ProcessDetails,
    start: &SessionStart,
    live_enabled: bool,
    interval: Duration,
    store_path: &str,
    cancellation: Cancellation,
) -> Cancellation {
    match bind_live_broker(pid, details, start, live_enabled, interval, store_path) {
        Ok(Some(broadcaster)) => {
            let socket = broadcaster.socket_path().to_path_buf();
            // Shared, not moved: the session publishes through it while the
            // run proceeds, and the report asks it afterwards how many
            // viewers it served and how many frames it lost. An `Arc` clone
            // is the whole cost, and it keeps the observer seam free of
            // downcasting.
            let broadcaster = Arc::new(broadcaster);
            cancellation.with_observer(
                Arc::clone(&broadcaster) as Arc<dyn SessionObserver>,
                LiveSession {
                    socket,
                    broadcaster,
                },
            )
        }
        // Off by configuration: a decision, not a failure.
        Ok(None) => cancellation,
        // Publishing is a convenience layered on recording. A socket that
        // cannot be bound must not cost the operator their session.
        Err(error) => {
            tracing::warn!(%error, "live streaming unavailable; recording without it");
            cancellation
        }
    }
}

/// Bind a live socket for this session, when live streaming is enabled.
///
/// Returns `Ok(None)` when the operator turned live streaming off — that is
/// a configuration decision, not a failure, and it is the switch that makes
/// the feature cost nothing when unused (AGENTS.md §3.3).
fn bind_live_broker(
    pid: i32,
    details: &ProcessDetails,
    start: &SessionStart,
    live_enabled: bool,
    interval: Duration,
    store_path: &str,
) -> std::io::Result<Option<LiveBroadcaster>> {
    if !live_enabled {
        return Ok(None);
    }
    let paths = StoragePaths::from_environment();
    let header = LiveHeader {
        pid,
        process_start_time: details.start_time,
        comm: details.comm.clone(),
        cmdline: details.cmdline.clone(),
        monotonic_start_nanos: start.monotonic_nanos,
        wall_start_secs: start.wall_secs,
        // Only the producer knows the kernel's CLK_TCK, and a viewer cannot
        // turn `cpu_ticks` into a percentage without it.
        clock_ticks_per_second: clock_ticks_per_second(),
        interval_nanos: interval.as_nanos().min(u64::MAX as u128) as u64,
        store_path: Some(store_path.to_string()),
    };
    let socket = live_socket(&paths, pid);
    LiveBroadcaster::bind(&socket, header, DEFAULT_MAX_CLIENTS).map(Some)
}

/// Run one watch with persistence: stream observations through a
/// [`StorageSink`] into a [`RedbStore`], write the session record, then
/// report from the persisted history read back.
///
/// The report derives from what the store returns, not from a shadow
/// in-memory copy: the numbers on screen are the numbers on disk. When
/// persistence degraded mid-run, the storage section says exactly how
/// much history is missing, and the derived figures cover persisted
/// samples only.
#[allow(clippy::needless_borrow)]
fn run_with_store(
    session: Session,
    plan: ObservationPlan,
    interval: Duration,
    store_path: &str,
    start: SessionStart,
    settings: &Settings,
    cancellation: Cancellation,
) -> ExitCode {
    let live = cancellation.live().cloned();
    let session = cancellation.apply(session);
    let pid = session.pid();
    let backend = match RedbStore::open(store_path) {
        Ok(backend) => backend,
        // A store that cannot open is bad config (bad path, permission,
        // a directory where the file should be) — exit 1, like any other
        // operator-typed-wrong error, before observing anything.
        Err(error) => {
            eprintln!("ryuk: cannot open store: {error}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let start_time = session.start_time();
    let mut sink = StorageSink::new(
        backend,
        DEFAULT_CHUNK_CAPACITY,
        RetentionPolicy::production(),
    );
    let summary = match session.run_with_sink(&mut sink) {
        Ok(summary) => summary,
        Err(error) => {
            eprintln!("ryuk: sampling failed: {error}");
            return ExitCode::from(EXIT_RUN_FAILED);
        }
    };
    let wall_end_secs = unix_secs_now();
    let monotonic_end_nanos = monotonic_nanos();
    let outcome = RunOutcome::from(summary.outcome);
    tracing::info!(samples = summary.sample_count, outcome = %outcome.describe(), "run finalized");
    let (backend, store_summary) = sink.finish();

    // The session record is the index entry a future `report`/`diff`
    // joins history against. Writing it is housekeeping: a failure is
    // reported in the storage section, never fatal to a complete run.
    //
    // Identity resolves in precedence order: the process name is the base
    // (never a claim the user named it), discovery fills what it can
    // without touching explicit values, and explicit flags win outright.
    let mut record_identity = ryuk_core::identity::RunIdentity::from_comm(&start.comm);
    record_identity.apply_discovery(&ryuk_collect::discover_identity(
        start.identity.argv0.as_deref(),
    ));
    start.identity.apply(&mut record_identity);
    // Capture context once, at finalize: kernel, repository state, and
    // which command created the run. Anything undiscoverable stays
    // absent rather than guessed.
    let mut environment = ryuk_collect::discover_environment(start.identity.launcher);
    // The collection profile is decided here, not discovered: the
    // resolved cadence and the watcher set that produced these numbers.
    environment.interval_ms = Some(interval.as_millis().min(u128::from(u64::MAX)) as u64);
    let mut watchers = settings.watchers.clone();
    watchers.sort();
    watchers.dedup();
    environment.watchers = Some(watchers);
    let record = SessionMeta {
        id: 0,
        pid,
        process_start_time: start_time,
        comm: start.comm,
        cmdline: start.cmdline,
        // Stamped from the store that actually wrote the chunks, so the
        // record and the chunk namespace cannot disagree.
        boot_id: backend.boot(),
        // CPU% in this record is derived with this tick rate. A reader on
        // another machine must use this value, not its own CLK_TCK.
        clock_ticks_per_second: Some(clock_ticks_per_second()),
        wall_start_secs: start.wall_secs,
        monotonic_start_nanos: Some(start.monotonic_nanos),
        wall_end_secs,
        monotonic_end_nanos: Some(monotonic_end_nanos),
        outcome: outcome.describe(),
        samples: summary.sample_count,
        dropped_samples: summary.loss.dropped_samples,
        scheduler: SchedulerSummary::from_delays_with_coverage(
            summary.scheduler_source_attached,
            summary.scheduler_wakeups,
            &summary.scheduler_delays,
            summary.scheduler_unpaired,
            summary.loss.lost_scheduler_events,
            summary.scheduler_delays_dropped,
            // Coverage travels with the summary: a percentile over a partial
            // filter is not the same measurement as one over every thread.
            summary.scheduler_coverage,
        ),
        events: {
            let (events, _) = persisted_events(&summary.events);
            events
        },
        events_dropped: u64::try_from(summary.events.len().saturating_sub(MAX_PERSISTED_EVENTS))
            .unwrap_or(u64::MAX),
        evidence_ranges: evidence_ranges_from_events(&summary.events, start.monotonic_nanos),
        chunk_format_version: CHUNK_FORMAT_VERSION,
        identity: record_identity,
        notes: Vec::new(),
        environment,
    };
    // The finalize report is the last thing a live viewer hears, so it
    // carries both what became durable and what the stream itself lost.
    if let Some(live) = live.as_ref() {
        live.cleanup();
    }
    if let Some(live) = live.as_ref() {
        live.broadcaster.on_finalize(&FinalReport {
            outcome: outcome.describe(),
            samples: summary.sample_count,
            monotonic_end_nanos,
            wall_end_secs,
            store: Some(StoreProgress {
                chunks_written: store_summary.chunks_written,
                samples_persisted: store_summary.samples_persisted,
                unpersisted_samples: store_summary.unpersisted_samples,
                failed_chunk_writes: store_summary.failed_chunk_writes,
                pending_samples: store_summary.pending_samples,
                dropped_samples: summary.loss.dropped_samples,
            }),
        });
    }
    let live_loss = live
        .as_ref()
        .map_or(0, |live| live.broadcaster.dropped_total());
    let live_clients = live
        .as_ref()
        .map_or(0, |live| live.broadcaster.client_count());
    let live_socket = live.as_ref().map(|live| live.socket.clone());

    let (session_id, session_error) = match backend.store_session(&record) {
        Ok(id) => (Some(id), None),
        Err(error) => {
            tracing::warn!(%error, "session record not written");
            (None, Some(error.to_string()))
        }
    };

    // Report from the persisted history: the committed span the sink
    // tracked, read back through the same range path any reader uses.
    // A read failure here is a failed run (exit 2) — the observation
    // succeeded, but there is no reportable evidence.
    let (persisted, corrupt_chunks_skipped) =
        match (store_summary.first_sample, store_summary.last_sample) {
            (Some(first), Some(last)) => match backend.read_range(first, last) {
                Ok(read) => (read.samples, read.corrupt_chunks_skipped),
                Err(error) => {
                    eprintln!("ryuk: cannot read back persisted history: {error}");
                    return ExitCode::from(EXIT_RUN_FAILED);
                }
            },
            (None, None) => (Vec::new(), 0),
            // The sink sets both or neither; a split is a bug, and the
            // honest response is to fail loudly rather than guess a range.
            _ => {
                eprintln!("ryuk: internal error: partial committed span in storage summary");
                return ExitCode::from(EXIT_RUN_FAILED);
            }
        };

    Report {
        pid,
        start_time,
        interval,
        elapsed_secs: summary.elapsed.as_secs_f64(),
        samples: &persisted,
        gaps: &summary.gaps,
        events: &summary.events,
        loss: summary.loss,
        outcome,
        hz: clock_ticks_per_second(),
        settings,
        scheduler: SchedulerReport {
            wanted: plan.scheduler,
            attached: summary.scheduler_source_attached,
            coverage: summary.scheduler_coverage,
            wakeups: summary.scheduler_wakeups,
            delays: &summary.scheduler_delays,
            delays_dropped: summary.scheduler_delays_dropped,
            unpaired: summary.scheduler_unpaired,
            lost_events: summary.loss.lost_scheduler_events,
        },
        storage: Some(StorageSection {
            path: store_path.to_string(),
            session_id,
            session_error,
            summary: store_summary,
            corrupt_chunks_skipped,
            live_socket,
            live_clients,
            live_dropped: live_loss,
        }),
    }
    .print();

    ExitCode::from(EXIT_OK)
}

/// Turn detected excursions into named evidence ranges for the session
/// record. Only ranges with a real interval are kept; a detector that
/// emitted no markers leaves the list empty rather than claiming that
/// nothing happened.
fn evidence_ranges_from_events(
    events: &[SessionEvent],
    run_start_nanos: u64,
) -> Vec<ryuk_storage::EvidenceRangeRecord> {
    events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::AnomalyDetected {
                tick,
                metric,
                description,
                start,
                end,
            } => {
                let start_nanos = start.as_nanos();
                let end_nanos = end.as_nanos();
                if end_nanos <= start_nanos {
                    return None;
                }
                Some(ryuk_storage::EvidenceRangeRecord {
                    name: format!("anomaly-{metric}-{tick}"),
                    reason: description.clone(),
                    start_nanos,
                    end_nanos,
                    start_offset_secs: start_nanos.saturating_sub(run_start_nanos) as f64
                        / 1_000_000_000.0,
                    end_offset_secs: end_nanos.saturating_sub(run_start_nanos) as f64
                        / 1_000_000_000.0,
                })
            }
            _ => None,
        })
        .collect()
}

fn persisted_events(events: &[SessionEvent]) -> (Vec<SessionEventRecord>, u64) {
    let kept = events.len().min(MAX_PERSISTED_EVENTS);
    let records = events
        .iter()
        .take(kept)
        .map(|event| {
            let (kind, tick) = match event {
                SessionEvent::CommChanged { tick, .. } => ("comm", *tick),
                SessionEvent::SuspendSuspected { tick, .. } => ("suspend", *tick),
                SessionEvent::AnomalyDetected { tick, .. } => ("anomaly", *tick),
                SessionEvent::CaptureModeChanged { tick, .. } => ("capture", *tick),
            };
            SessionEventRecord {
                kind: kind.to_string(),
                tick,
                description: event.describe(),
            }
        })
        .collect();
    (
        records,
        u64::try_from(events.len().saturating_sub(kept)).unwrap_or(u64::MAX),
    )
}

/// What the report's storage section renders: where history went, what
/// the session record says, and exactly what did not persist.
#[derive(Clone)]
struct StorageSection {
    /// The store file, as given on the flag or in settings.
    path: String,
    /// Store-assigned session id. `None` when the record write failed —
    /// then `session_error` names the cause.
    session_id: Option<u64>,
    /// Why the session record is missing, when it is.
    session_error: Option<String>,
    /// Chunk/persistence accounting from the sink.
    summary: SinkSummary,
    /// Stored chunks skipped as corrupt during the read-back. Zero is
    /// the common case; nonzero is evidence about the *store file*.
    corrupt_chunks_skipped: u64,
    /// The live socket this run published to, when it published at all.
    live_socket: Option<std::path::PathBuf>,
    /// Viewers connected at the end of the run.
    live_clients: usize,
    /// Live frames a viewer was too slow to accept.
    live_dropped: u64,
}

impl StorageSection {
    /// Print the storage section: where history went and what did not
    /// persist. Every nonzero loss is named — a silent gap between
    /// "observed" and "stored" would be fabricated completeness.
    fn print(&self, dropped_samples: u64) {
        // This block is a "what persisted" ledger, so every line here is
        // about durability. A loss or a refusal is the one place in a
        // session report that earns red.
        println!("\n{}", ui::section("Persistence"));
        let path = std::path::Path::new(&self.path);
        println!(
            "{}{}",
            ui::row("Store", 8),
            ui::paint(
                ui::Style::Muted,
                &format!(
                    "{}{}",
                    ui::home_relative(path),
                    self.session_id
                        .map_or_else(String::new, |id| format!("  (session #{id})"))
                )
            )
        );
        println!(
            "{}{} chunk(s), {} sample(s) persisted",
            ui::row("Written", 8),
            ui::paint(
                ui::Style::Identity,
                &self.summary.chunks_written.to_string()
            ),
            ui::paint(
                ui::Style::Identity,
                &self.summary.samples_persisted.to_string()
            )
        );
        if let Some(bytes) = self.summary.payload_bytes_written {
            println!(
                "{}{} of payload",
                ui::row("Payload", 8),
                ui::paint(ui::Style::Identity, &ui::fmt_bytes(bytes))
            );
        }
        if let Some(error) = &self.session_error {
            println!(
                "{}{}",
                ui::row("Record", 8),
                ui::paint(ui::Style::Loss, &format!("not written: {error}"))
            );
        }
        // Live streaming is reported whether or not anyone watched: a
        // session that published to nobody is a fact, and a viewer that
        // fell behind is a loss the operator should know about even though
        // nothing durable is missing.
        if let Some(socket) = &self.live_socket {
            println!(
                "{}{}  {} viewer(s) at end",
                ui::row("Live", 8),
                ui::paint(
                    ui::Style::Muted,
                    &ui::home_relative(std::path::Path::new(socket))
                ),
                ui::paint(
                    if self.live_clients > 0 {
                        ui::Style::Good
                    } else {
                        ui::Style::Muted
                    },
                    &self.live_clients.to_string()
                )
            );
            if self.live_dropped > 0 {
                println!(
                    "{}{} live frame(s) dropped by a slow viewer (storage unaffected)",
                    ui::row("Live loss", 8),
                    ui::paint(ui::Style::Caveat, &self.live_dropped.to_string())
                );
            }
        }
        let pruned = &self.summary.pruned;
        if pruned.chunks_removed > 0 {
            println!(
                "{}{} chunk(s) and {} sample(s) pruned, reclaiming {}",
                ui::row("Retention", 8),
                pruned.chunks_removed,
                pruned.samples_removed,
                ui::paint(ui::Style::Identity, &ui::fmt_bytes(pruned.bytes_reclaimed))
            );
        }
        if self.summary.failed_chunk_writes > 0 {
            // A refused write is not a loss: the chunk is held and retried,
            // so the two numbers are reported separately rather than being
            // folded into one misleading "N unpersisted".
            println!(
                "{}{} chunk write(s) refused and retried",
                ui::row("Write fail", 8),
                ui::paint(
                    ui::Style::Caveat,
                    &self.summary.failed_chunk_writes.to_string()
                )
            );
        }
        if self.summary.pending_samples > 0 {
            println!(
                "{}{} sample(s) still held for retry at exit (never written)",
                ui::row("Pending", 8),
                ui::paint(ui::Style::Loss, &self.summary.pending_samples.to_string())
            );
        }
        if self.summary.unpersisted_samples > 0 {
            println!(
                "{}{} sample(s) given up on (refused with no room to wait)",
                ui::row("Unpersisted", 8),
                ui::paint(
                    ui::Style::Loss,
                    &self.summary.unpersisted_samples.to_string()
                )
            );
        }
        if self.corrupt_chunks_skipped > 0 {
            println!(
                "{}{} stored chunk(s) skipped as corrupt at read-back (store-file evidence, not target behavior)",
                ui::row("Corrupt", 8),
                ui::paint(ui::Style::Loss, &self.corrupt_chunks_skipped.to_string())
            );
        }
        if self.summary.unpersisted_samples > 0 || dropped_samples > 0 {
            println!(
                "  {}",
                ui::paint(
                    ui::Style::Muted,
                    &format!(
                        "figures above derive from persisted samples only: {} given up on, {} dropped under backpressure",
                        self.summary.unpersisted_samples, dropped_samples
                    )
                )
            );
        }
    }
}

/// Everything the plain report needs, computed once at finalize.
#[derive(Clone)]
struct Report<'a> {
    pid: i32,
    start_time: u64,
    /// The configured sampling interval. Display-only context for the
    /// header line: every rate divides cumulative deltas by per-pair
    /// monotonic elapsed time, never by this value.
    interval: Duration,
    /// Wall-clock time the run lasted. Display-only, like `interval`.
    elapsed_secs: f64,
    samples: &'a [RawSample],
    gaps: &'a [SamplingGap],
    events: &'a [SessionEvent],
    loss: TelemetryLoss,
    outcome: RunOutcome,
    hz: u64,
    settings: &'a Settings,
    /// Scheduler telemetry for the report section: what was wanted,
    /// what was attached, what arrived.
    scheduler: SchedulerReport<'a>,
    /// Persistence accounting, present only for `watch --store` runs.
    /// `None` means history was never written — not that writing failed.
    storage: Option<StorageSection>,
}

/// Scheduler telemetry for the report's scheduler section.
#[derive(Clone)]
struct SchedulerReport<'a> {
    /// The plan enabled the scheduler watcher.
    wanted: bool,
    /// An event source was attached for the run.
    attached: bool,
    /// How much of the target's thread group the source covered. `None`
    /// means the source has no filter or coverage is unknown — never
    /// "complete".
    coverage: Option<SchedulerCoverage>,
    /// Wakeup events observed (paired, coalesced, and unpaired alike).
    wakeups: u64,
    /// Paired wakeup delays, in completion order.
    delays: &'a [WakeupDelay],
    delays_dropped: u64,
    /// Wakeups still unanswered at finalize.
    unpaired: u64,
    /// Events the source observed but could not deliver.
    lost_events: u64,
}

impl SchedulerReport<'_> {
    /// No scheduler telemetry wanted: the section stays silent.
    /// Test-only constructor — production always builds the full value
    /// from the run summary.
    #[cfg(test)]
    fn empty() -> Self {
        Self {
            wanted: false,
            attached: false,
            coverage: None,
            wakeups: 0,
            delays: &[],
            delays_dropped: 0,
            unpaired: 0,
            lost_events: 0,
        }
    }
}

impl Report<'_> {
    /// Print the report.
    ///
    /// Shares the formatters and palette in [`crate::ui`] with every other
    /// human-facing surface, so a `watch` run and a later `report` of the
    /// same session read as the same instrument. Content stays exactly as
    /// flavorless as before: this is evidence, and the styling is there to
    /// make the evidence legible, not to editorialise it.
    fn print(&self) {
        let n = self.samples.len();
        println!(
            "{}",
            ui::paint(ui::Style::Emphasis, "RYUK WATCH — Live Session Report")
        );
        println!("{}", ui::rule(78));
        println!(
            "{}",
            ui::field(
                "Target",
                8,
                &format!(
                    "{}  •  kernel start tick {}",
                    ui::paint(ui::Style::Identity, &self.pid.to_string()),
                    self.start_time
                ),
                ui::Style::Identity
            )
        );
        println!(
            "{}",
            ui::field(
                "Run",
                8,
                &format!(
                    "{n} sample(s) over {} at a {} interval",
                    ui::fmt_duration(Duration::from_secs_f64(self.elapsed_secs)),
                    ui::fmt_duration(self.interval)
                ),
                ui::Style::Emphasis
            )
        );
        println!(
            "{}",
            ui::field("Outcome", 8, &self.outcome.describe(), ui::Style::Emphasis)
        );

        if watcher_enabled(self.settings, "cpu") {
            println!("\n{}", ui::section("CPU Utilization"));
            println!(
                "{}{}",
                ui::row("Mean", 4),
                ui::paint(ui::Style::Identity, &format!("{:.2}%", self.mean_cpu_pct()))
            );
            println!(
                "{}{}",
                ui::row("Peak", 4),
                ui::paint(ui::Style::Identity, &format!("{:.2}%", self.peak_cpu_pct()))
            );
        }
        if watcher_enabled(self.settings, "memory") {
            println!("\n{}", ui::section("Memory"));
            let rss: Vec<f64> = self
                .samples
                .iter()
                .filter_map(|s| s.rss_bytes)
                .map(|b| b as f64)
                .collect();
            if rss.is_empty() {
                println!(
                    "  {}  {}",
                    ui::row("RSS", 4),
                    ui::unavailable("not collected")
                );
            } else {
                println!(
                    "{}mean {}   peak {}",
                    ui::row("RSS", 4),
                    ui::paint(ui::Style::Memory, &ui::fmt_bytes_f64(mean(&rss))),
                    ui::paint(ui::Style::Memory, &ui::fmt_bytes_f64(peak(&rss)))
                );
            }
            let pss: Vec<f64> = self
                .samples
                .iter()
                .filter_map(|s| s.pss_bytes)
                .map(|bytes| bytes as f64)
                .collect();
            if pss.is_empty() {
                println!(
                    "  {}  {}",
                    ui::row("PSS", 4),
                    ui::unavailable("smaps_rollup not readable here")
                );
            } else {
                println!(
                    "{}mean {}   peak {}",
                    ui::row("PSS", 4),
                    ui::paint(ui::Style::Memory, &ui::fmt_bytes_f64(mean(&pss))),
                    ui::paint(ui::Style::Memory, &ui::fmt_bytes_f64(peak(&pss)))
                );
            }
        }
        if watcher_enabled(self.settings, "context-switches") {
            println!("\n{}", ui::section("Context Switches"));
            println!(
                "{}{}   peak {} in one interval",
                ui::row("Mean", 4),
                ui::paint(
                    ui::Style::Identity,
                    &format!("{:.1}/s", self.mean_ctxsw_per_sec())
                ),
                self.peak_ctxsw()
            );
            println!(
                "{}",
                ui::paint(
                    ui::Style::Muted,
                    "  context-switch proxy; not wakeups (see `ryuk report` for the eBPF source)"
                )
            );
        }
        if watcher_enabled(self.settings, "io") {
            println!("\n{}", ui::section("I/O"));
            let (read, written, rchar, wchar, secs) = self.io_totals();
            if secs <= 0.0 {
                println!(
                    "{}{}",
                    ui::row("Read", 8),
                    ui::unavailable("no collected intervals")
                );
            } else {
                // Syscall traffic (rchar/wchar) is the responsive signal —
                // it counts pipes, sockets, and pagecache too. Storage bytes
                // are the disk-pressure truth, and can lag behind buffered
                // bursts.
                println!(
                    "{}{}   written {}",
                    ui::row("Read", 8),
                    ui::fmt_bytes(rchar),
                    ui::fmt_bytes(wchar)
                );
                println!(
                    "{}{}   written {}",
                    ui::row("Storage", 8),
                    ui::paint(ui::Style::Identity, &ui::fmt_bytes(read)),
                    ui::paint(ui::Style::Identity, &ui::fmt_bytes(written))
                );
                println!(
                    "{}read {}   written {}",
                    ui::row("Rate", 8),
                    ui::fmt_bytes_per_second(rchar as f64 / secs),
                    ui::fmt_bytes_per_second(wchar as f64 / secs)
                );
            }
        }
        self.print_scheduler();
        if !self.gaps.is_empty() {
            let worst = self
                .gaps
                .iter()
                .map(|gap| gap.actual)
                .max()
                .unwrap_or(Duration::ZERO);
            println!("\n{}", ui::section("Sampling Gaps"));
            println!(
                "  {} stretched interval(s), worst {} against a {} expectation",
                ui::paint(ui::Style::Caveat, &self.gaps.len().to_string()),
                ui::fmt_duration(worst),
                ui::fmt_duration(self.interval)
            );
            println!(
                "  {}",
                ui::paint(
                    ui::Style::Muted,
                    "no samples were fabricated for the missing time"
                )
            );
        }
        if !self.events.is_empty() {
            println!("\n{}", ui::section("Events"));
            for event in self.events {
                println!(
                    "  {}  {}",
                    ui::paint(ui::Style::Identity, "•"),
                    event.describe()
                );
            }
        }
        if self.loss.dropped_samples > 0 {
            println!("\n{}", ui::section("Telemetry Integrity"));
            println!(
                "{}{}",
                ui::row("Pipeline", 8),
                ui::paint(
                    ui::Style::Caveat,
                    &format!(
                        "{} sample(s) dropped under backpressure (slow sink; oldest first)",
                        self.loss.dropped_samples
                    )
                )
            );
            println!(
                "  {}",
                ui::paint(
                    ui::Style::Muted,
                    "profiler loss, not target behavior — recent history is preserved first"
                )
            );
        }
        if let Some(storage) = &self.storage {
            storage.print(self.loss.dropped_samples);
        }
    }

    /// Per-interval CPU percentages: each consecutive pair's tick delta
    /// over its own monotonic elapsed time. A delayed sample widens its
    /// own window instead of pretending the configured interval held.
    fn cpu_pcts(&self) -> Vec<f64> {
        self.samples
            .windows(2)
            .filter_map(|pair| {
                let ticks = pair[1].cpu_ticks_since(&pair[0])?;
                let secs = pair[1].elapsed_since(&pair[0]).as_secs_f64();
                if secs <= 0.0 {
                    return None;
                }
                Some((ticks as f64 / self.hz as f64) / secs * PERCENT)
            })
            .collect()
    }

    /// Mean CPU across the run: the sum of tick deltas over the sum of
    /// monotonic elapsed time.
    fn mean_cpu_pct(&self) -> f64 {
        let mut ticks: u64 = 0;
        let mut secs = 0.0;
        for pair in self.samples.windows(2) {
            let Some(delta) = pair[1].cpu_ticks_since(&pair[0]) else {
                continue;
            };
            ticks += delta;
            secs += pair[1].elapsed_since(&pair[0]).as_secs_f64();
        }
        if secs <= 0.0 {
            return 0.0;
        }
        (ticks as f64 / self.hz as f64) / secs * PERCENT
    }

    /// Worst single-interval CPU — a spike hides inside a mean.
    fn peak_cpu_pct(&self) -> f64 {
        peak(&self.cpu_pcts())
    }

    /// Average context switches per second: the sum of counter deltas
    /// over the sum of monotonic elapsed time. A proxy, reported under
    /// its honest name (PLAN.md section 4, task 0.3).
    fn mean_ctxsw_per_sec(&self) -> f64 {
        let (total, secs) = self.ctxsw_totals();
        if secs <= 0.0 {
            return 0.0;
        }
        total as f64 / secs
    }

    /// Largest single-interval context-switch delta.
    fn peak_ctxsw(&self) -> u64 {
        self.samples
            .windows(2)
            .filter_map(|pair| pair[1].ctxsw_since(&pair[0]))
            .max()
            .unwrap_or(0)
    }

    /// Sum of context-switch deltas plus the monotonic seconds they
    /// span. One shared walk so mean and peak cannot disagree on what
    /// "an interval" means.
    fn ctxsw_totals(&self) -> (u64, f64) {
        let mut total: u64 = 0;
        let mut secs = 0.0;
        for pair in self.samples.windows(2) {
            let Some(delta) = pair[1].ctxsw_since(&pair[0]) else {
                continue;
            };
            total += delta;
            secs += pair[1].elapsed_since(&pair[0]).as_secs_f64();
        }
        (total, secs)
    }

    /// Storage-layer bytes read and written over the run, plus the
    /// syscall-traffic bytes (rchar/wchar), plus the monotonic seconds
    /// the collected intervals span. Uncollected intervals (I/O disabled
    /// or off-cadence) contribute nothing — unknown is skipped, never
    /// zeroed.
    fn io_totals(&self) -> (u64, u64, u64, u64, f64) {
        let mut read: u64 = 0;
        let mut written: u64 = 0;
        let mut rchar: u64 = 0;
        let mut wchar: u64 = 0;
        let mut secs = 0.0;
        for pair in self.samples.windows(2) {
            let (Some(delta_r), Some(delta_w), Some(delta_rc), Some(delta_wc)) = (
                pair[1].io_read_since(&pair[0]),
                pair[1].io_write_since(&pair[0]),
                pair[1].io_rchar_since(&pair[0]),
                pair[1].io_wchar_since(&pair[0]),
            ) else {
                continue;
            };
            read += delta_r;
            written += delta_w;
            rchar += delta_rc;
            wchar += delta_wc;
            secs += pair[1].elapsed_since(&pair[0]).as_secs_f64();
        }
        (read, written, rchar, wchar, secs)
    }

    /// Print the scheduler section: wakeup rate, paired-delay
    /// percentiles, and loss — or honest absence.
    ///
    /// Silent when the watcher is off. "Unavailable" means no source
    /// was attached; "0 wakeups" with a source attached means the
    /// target never woke — data, not absence.
    fn print_scheduler(&self) {
        let sched = &self.scheduler;
        if !sched.wanted {
            return;
        }
        if !sched.attached {
            println!(
                "  scheduler   unavailable (no event source attached — needs the `ebpf` build plus privileges to load it)"
            );
            return;
        }
        if sched.wakeups == 0 && sched.lost_events == 0 {
            println!(
                "  scheduler   0 wakeup(s) — target never woke while observed (source attached)"
            );
            return;
        }
        let paired = sched.delays.len() as u64;
        if self.elapsed_secs > 0.0 {
            println!(
                "  scheduler   {} wakeup(s) ({:.1}/s) — {paired} paired, {} unpaired",
                sched.wakeups,
                sched.wakeups as f64 / self.elapsed_secs,
                sched.unpaired
            );
        } else {
            println!(
                "  scheduler   {} wakeup(s) — {paired} paired, {} unpaired",
                sched.wakeups, sched.unpaired
            );
        }
        if !sched.delays.is_empty() {
            let mut sorted: Vec<Duration> = sched.delays.iter().map(WakeupDelay::delay).collect();
            sorted.sort();
            // Computed once and clamped once: `Duration::as_nanos` is u128
            // and the wire format is u64, and the clamp the storage layer
            // already applies is the one to apply here — a bare cast would
            // silently truncate. Formatted through the shared
            // `fmt_latency` so this reads the same as `ryuk report` and the
            // TUI; it used to print `{:?}` on the `Duration`, which meant
            // std chose the scale and precision instead of us.
            let nanos = |pct: f64| -> u64 {
                percentile(&sorted, pct).as_nanos().min(u64::MAX as u128) as u64
            };
            let (p50, p99) = (fmt_latency(nanos(50.0)), fmt_latency(nanos(99.0)));
            if sched.delays_dropped == 0 {
                println!("              wakeup delay  p50 {p50}  p99 {p99}");
            } else {
                println!(
                    "              wakeup delay  p50 {p50}  p99 {p99} ({} retained, {} older discarded)",
                    sched.delays.len(),
                    sched.delays_dropped
                );
            }
        }
        if sched.lost_events > 0 {
            println!(
                "              {} scheduler event(s) lost (at least {} wakeup(s) total — exact count unknown after loss)",
                sched.lost_events,
                sched.wakeups.saturating_add(sched.lost_events)
            );
        }
        // A partial filter changes what every percentile above means, so it
        // is stated where the percentiles are, not buried.
        if let Some(reason) = sched
            .coverage
            .as_ref()
            .and_then(SchedulerCoverage::limitation)
        {
            println!(
                "              coverage    incomplete ({reason}) — percentiles cover only filtered threads"
            );
        }
        println!(
            "              (tracepoint wakeups; context-switch counters are reported separately as ctxsw)"
        );
    }
}

/// Nearest-rank percentile over ascending `sorted`; `Duration::ZERO`
/// when empty (a report must never index an empty slice).
fn percentile(sorted: &[Duration], pct: f64) -> Duration {
    // The rank formula lives in `ryuk-core`; this only adapts Duration to
    // the shared u64 definition. The old local formula happened to match,
    // but a second copy is how the broadcaster's drift began.
    let nanos: Vec<u64> = sorted
        .iter()
        .map(|value| value.as_nanos().min(u64::MAX as u128) as u64)
        .collect();
    ryuk_core::stats::percentile_sorted(&nanos, pct)
        .map(Duration::from_nanos)
        .unwrap_or(Duration::ZERO)
}

/// Mean of a slice; `0.0` when empty (a report must never divide by zero).
fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.iter().sum::<f64>() / values.len() as f64
}

/// Largest value in a slice; `0.0` when empty.
fn peak(values: &[f64]) -> f64 {
    values.iter().copied().fold(0.0, f64::max)
}

/// Parse a duration like `"10s"`, `"5m"`, `"1h30m"`, `"250ms"`.
///
/// A bare number means seconds. Units are `ms`, `s`, `m`, `h`,
/// case-sensitive, and parts accumulate. Zero is rejected: a run with no
/// duration has nothing to report.
pub(crate) fn parse_duration(text: &str) -> Result<Duration, String> {
    let mut rest = text.trim();
    if rest.is_empty() {
        return Err("empty duration (try \"10s\")".to_string());
    }

    let mut total_ms: u64 = 0;
    while !rest.is_empty() {
        let digits_end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if digits_end == 0 {
            return Err(format!(
                "'{text}' is not a duration (expected a number, e.g. \"10s\")"
            ));
        }
        let value: u64 = rest[..digits_end]
            .parse()
            .map_err(|_| format!("'{text}' is not a duration (number too large)"))?;
        rest = &rest[digits_end..];

        let unit_ms: u64 = if let Some(tail) = rest.strip_prefix("ms") {
            rest = tail;
            1
        } else if let Some(tail) = rest.strip_prefix('s') {
            rest = tail;
            1_000
        } else if let Some(tail) = rest.strip_prefix('m') {
            rest = tail;
            60_000
        } else if let Some(tail) = rest.strip_prefix('h') {
            rest = tail;
            3_600_000
        } else if rest.is_empty() {
            // A bare number counts as seconds: `--duration 30`.
            1_000
        } else {
            return Err(format!(
                "'{text}' has an unknown unit in {rest:?} (use ms, s, m, or h)"
            ));
        };
        total_ms = total_ms.saturating_add(value.saturating_mul(unit_ms));
    }

    if total_ms == 0 {
        return Err(format!("duration '{text}' must be greater than zero"));
    }
    Ok(Duration::from_millis(total_ms))
}

/// Reject watcher names this phase does not know, so a typo is a loud
/// config error rather than a silently empty report.
fn validate_watchers(settings: &Settings) -> Result<(), String> {
    for name in &settings.watchers {
        if !KNOWN_WATCHERS.contains(&name.as_str()) {
            return Err(format!(
                "unknown watcher '{name}' in `watchers` (known: {})",
                KNOWN_WATCHERS.join(", ")
            ));
        }
    }
    Ok(())
}

/// Whether a watcher is enabled in the resolved settings.
fn watcher_enabled(settings: &Settings, name: &str) -> bool {
    settings.watchers.iter().any(|watcher| watcher == name)
}

/// A capture profile, resolved to values the collector actually reads.
///
/// Every field here maps to a real switch in `ObservationPlan`: watcher
/// names are the ones `validate_watchers` accepts, and the cadences gate
/// the expensive `smaps_rollup` / `/proc/<pid>/io` reads. A profile is not
/// a display preset — it changes work (AGENTS.md §3.3, guide §21).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProfileSpec {
    pub interval_ms: u64,
    /// Valid watcher names; see `KNOWN_WATCHERS`.
    pub watchers: &'static [&'static str],
    /// 0 disables PSS entirely, which is what a cheap profile wants.
    pub pss_every_n_ticks: u64,
    /// 0 disables the I/O read; otherwise every Nth tick.
    pub io_every_n_ticks: u64,
    /// Whether this profile runs the streaming anomaly detector.
    pub detect_anomalies: bool,
    /// Whether this profile escalates cadence around anomalies.
    pub adaptive: bool,
}

/// Resolve a profile name to its spec.
///
/// Pure so the mapping can be tested without touching settings. Unknown
/// names are a loud error rather than a silent fall back to the defaults.
pub(crate) fn profile_spec(name: &str) -> Result<ProfileSpec, String> {
    const CPU: &str = ryuk_core::plan::WATCHER_CPU;
    const MEMORY: &str = ryuk_core::plan::WATCHER_MEMORY;
    const CTXSW: &str = ryuk_core::plan::WATCHER_CONTEXT_SWITCHES;
    const IO: &str = ryuk_core::plan::WATCHER_IO;
    const SCHEDULER: &str = ryuk_core::plan::WATCHER_SCHEDULER;

    let spec = match name {
        "light" => ProfileSpec {
            interval_ms: 1_000,
            watchers: &[CPU, MEMORY],
            pss_every_n_ticks: 0,
            io_every_n_ticks: 0,
            detect_anomalies: false,
            adaptive: false,
        },
        "balanced" => ProfileSpec {
            interval_ms: 250,
            watchers: &[CPU, MEMORY, CTXSW, IO],
            pss_every_n_ticks: 10,
            io_every_n_ticks: 5,
            detect_anomalies: false,
            adaptive: false,
        },
        "scheduler" => ProfileSpec {
            interval_ms: 250,
            watchers: &[CPU, MEMORY, CTXSW, IO, SCHEDULER],
            pss_every_n_ticks: 10,
            io_every_n_ticks: 5,
            detect_anomalies: false,
            adaptive: false,
        },
        "evidence" => ProfileSpec {
            interval_ms: 100,
            watchers: &[CPU, MEMORY, CTXSW, IO, SCHEDULER],
            pss_every_n_ticks: 10,
            io_every_n_ticks: 2,
            detect_anomalies: true,
            adaptive: true,
        },
        "forensic" => ProfileSpec {
            interval_ms: 50,
            watchers: &[CPU, MEMORY, CTXSW, IO, SCHEDULER],
            pss_every_n_ticks: 1,
            io_every_n_ticks: 1,
            detect_anomalies: true,
            adaptive: true,
        },
        other => return Err(format!("unknown capture profile `{other}`")),
    };
    Ok(spec)
}

/// Apply a profile to settings, leaving an explicitly requested interval
/// in place.
///
/// `explicit_interval_ms` is the per-invocation `--interval-ms` flag. The
/// settings registry has already folded it into `settings.interval_ms`,
/// but applying the profile overwrites that value — so it is restored
/// here. There is no watcher flag, so a profile owns the watcher set and
/// the PSS/I/O cadences outright (guide §21: explicit config wins over a
/// profile for the knobs it names).
pub(crate) fn apply_profile(
    settings: &mut crate::settings::Settings,
    profile: &str,
    explicit_interval_ms: Option<u64>,
) -> Result<(), String> {
    let spec = profile_spec(profile)?;
    settings.interval_ms = explicit_interval_ms.unwrap_or(spec.interval_ms);
    settings.watchers = spec
        .watchers
        .iter()
        .map(|name| (*name).to_string())
        .collect();
    settings.pss_every_n_ticks = spec.pss_every_n_ticks;
    settings.io_every_n_ticks = spec.io_every_n_ticks;
    // A profile can turn detection on; it never turns off an explicit
    // request. There is no "no anomaly detection" flag because a profile
    // that wants evidence needs it and the other profiles do no detection
    // work at all.
    settings.anomaly_detection |= spec.detect_anomalies;
    settings.adaptive |= spec.adaptive;
    Ok(())
}

mod tests {
    use super::*;

    /// `.unwrap()`/`expect()` are fine in tests (AGENT.md rule 2).
    #[allow(dead_code)]
    fn settings_with(watchers: &[&str]) -> Settings {
        Settings {
            interval_ms: 1_000,
            duration: None,
            watchers: watchers.iter().map(|w| w.to_string()).collect(),
            pss_every_n_ticks: 10,
            io_every_n_ticks: 5,
            live: true,
            store: None,
            anomaly_detection: false,
            adaptive: false,
        }
    }

    /// Duration parsing accepts the documented forms.
    #[test]
    fn parse_duration_accepts_documented_forms() {
        assert_eq!(parse_duration("10s").unwrap(), Duration::from_secs(10));
        assert_eq!(parse_duration("5m").unwrap(), Duration::from_secs(300));
        assert_eq!(parse_duration("1h").unwrap(), Duration::from_secs(3_600));
        assert_eq!(parse_duration("250ms").unwrap(), Duration::from_millis(250));
        assert_eq!(parse_duration("1h30m").unwrap(), Duration::from_secs(5_400));
        // A bare number means seconds.
        assert_eq!(parse_duration("30").unwrap(), Duration::from_secs(30));
    }

    /// Duration parsing rejects nonsense instead of guessing.
    #[test]
    fn parse_duration_rejects_nonsense() {
        for bad in ["", "   ", "abc", "10x", "s", "h", "0s", "0", "-5s", "10 s"] {
            assert!(parse_duration(bad).is_err(), "{bad:?} should not parse");
        }
    }

    /// Targets are numeric PIDs in this phase.
    #[test]
    fn target_spec_parses_numeric_pids_only() {
        assert_eq!("1234".parse::<TargetSpec>().unwrap().pid, 1234);
        for bad in ["0", "-1", "abc", "12.5", "", " 12"] {
            assert!(
                bad.parse::<TargetSpec>().is_err(),
                "{bad:?} should not parse"
            );
        }
    }

    /// Byte formatting: below a KiB stays bytes, above switches units.
    #[test]
    fn fmt_bytes_uses_iec_units() {
        assert_eq!(ui::fmt_bytes_f64(512.0), "512 B");
        assert_eq!(ui::fmt_bytes_f64(1024.0), "1.0 KiB");
        assert_eq!(ui::fmt_bytes_f64(1536.0), "1.5 KiB");
        assert_eq!(ui::fmt_bytes_f64(20.0 * 1024.0 * 1024.0), "20.0 MiB");
    }

    /// Empty slices are total, never a divide-by-zero.
    #[test]
    fn mean_and_peak_are_total_on_empty_slices() {
        assert_eq!(mean(&[]), 0.0);
        assert_eq!(peak(&[]), 0.0);
    }

    /// Nearest-rank percentiles: p50 of 1..=100 is 50, p99 is 99, and
    /// an empty slice is zero rather than an index panic.
    #[test]
    fn percentile_is_nearest_rank() {
        let sorted: Vec<Duration> = (1..=100).map(Duration::from_millis).collect();
        assert_eq!(percentile(&sorted, 50.0), Duration::from_millis(50));
        assert_eq!(percentile(&sorted, 99.0), Duration::from_millis(99));
        assert_eq!(percentile(&sorted, 100.0), Duration::from_millis(100));
        assert_eq!(percentile(&[], 99.0), Duration::ZERO);
    }

    /// An unknown watcher name is a config error, not a silent no-op.
    #[test]
    fn unknown_watcher_is_rejected() {
        assert!(validate_watchers(&settings_with(&["cpu", "cpui"])).is_err());
    }

    /// The default watcher set is exactly what this phase knows.
    #[test]
    fn known_watchers_validate_and_are_enabled() {
        let settings = settings_with(&KNOWN_WATCHERS);
        assert!(validate_watchers(&settings).is_ok());
        for name in KNOWN_WATCHERS {
            assert!(watcher_enabled(&settings, name), "{name} should be enabled");
        }
        assert!(!watcher_enabled(&settings, "idle-cost"));
    }

    /// CPU math derives from cumulative pairs: 50 ticks over a 1s
    /// monotonic window at `CLK_TCK` 100 is 50%. A single sample (or an
    /// empty run) has no pair to derive from and reports 0, never a
    /// divide-by-zero.
    #[test]
    fn cpu_percentages_derive_from_cumulative_pairs() {
        use ryuk_core::time::MonotonicTimestamp;

        let earlier = RawSample {
            timestamp: MonotonicTimestamp::from_nanos(0),
            tick: 0,
            cpu_ticks: Some(1_000),
            rss_bytes: Some(1_024),
            pss_bytes: Some(512),
            voluntary_ctxsw: Some(4),
            nonvoluntary_ctxsw: Some(1),
            io_read_bytes: Some(10_000),
            io_write_bytes: Some(4_000),
            io_rchar_bytes: Some(50_000),
            io_wchar_bytes: Some(20_000),
        };
        let later = RawSample {
            timestamp: MonotonicTimestamp::from_nanos(1_000_000_000),
            tick: 1,
            cpu_ticks: Some(1_050),
            rss_bytes: Some(1_024),
            pss_bytes: Some(512),
            voluntary_ctxsw: Some(8),
            nonvoluntary_ctxsw: Some(3),
            io_read_bytes: Some(14_000),
            io_write_bytes: Some(5_000),
            io_rchar_bytes: Some(58_000),
            io_wchar_bytes: Some(23_000),
        };
        let samples = [earlier, later];
        let settings = settings_with(&KNOWN_WATCHERS);
        let report = Report {
            pid: 1,
            start_time: 1,
            interval: Duration::from_secs(1),
            elapsed_secs: 1.0,
            samples: &samples,
            gaps: &[],
            events: &[],
            loss: TelemetryLoss {
                dropped_samples: 0,
                lost_scheduler_events: 0,
            },
            outcome: RunOutcome::DurationElapsed,
            hz: 100,
            settings: &settings,
            scheduler: SchedulerReport::empty(),
            storage: None,
        };
        // 50 ticks of 100 per second over a real 1s window = 50%.
        assert!((report.mean_cpu_pct() - 50.0).abs() < 1e-9);
        assert!((report.peak_cpu_pct() - 50.0).abs() < 1e-9);
        // 4 + 2 switches over 1s: mean 6/s, peak 6 in the one interval.
        assert!((report.mean_ctxsw_per_sec() - 6.0).abs() < 1e-9);
        assert_eq!(report.peak_ctxsw(), 6);
        assert_eq!(later.ctxsw_since(&earlier), Some(6));
        // 4 KiB storage-read + 1 KiB storage-written over that same 1s,
        // alongside 8 KiB / 3 KiB of syscall traffic.
        let (read, written, rchar, wchar, secs) = report.io_totals();
        assert_eq!((read, written), (4_000, 1_000));
        assert_eq!((rchar, wchar), (8_000, 3_000));
        assert!((secs - 1.0).abs() < 1e-9);

        let single = Report {
            samples: &samples[..1],
            ..report.clone()
        };
        assert_eq!(single.mean_cpu_pct(), 0.0);
        assert_eq!(single.peak_cpu_pct(), 0.0);
        assert_eq!(single.mean_ctxsw_per_sec(), 0.0);
        assert_eq!(single.peak_ctxsw(), 0);

        let empty = Report {
            elapsed_secs: 0.0,
            samples: &[],
            ..report.clone()
        };
        assert_eq!(empty.mean_cpu_pct(), 0.0);
        assert_eq!(empty.peak_cpu_pct(), 0.0);
        assert_eq!(empty.mean_ctxsw_per_sec(), 0.0);
        assert_eq!(empty.peak_ctxsw(), 0);
    }

    /// Unknown (uncollected) intervals are skipped, not zeroed: a run
    /// with CPU disabled reports 0% from no evidence, never from
    /// fabricated zeros.
    #[test]
    fn uncollected_intervals_are_skipped_not_zeroed() {
        use ryuk_core::time::MonotonicTimestamp;

        let mk = |nanos: u64| RawSample {
            timestamp: MonotonicTimestamp::from_nanos(nanos),
            tick: nanos,
            cpu_ticks: None,
            rss_bytes: None,
            pss_bytes: None,
            voluntary_ctxsw: None,
            nonvoluntary_ctxsw: None,
            io_read_bytes: None,
            io_write_bytes: None,
            io_rchar_bytes: None,
            io_wchar_bytes: None,
        };
        let samples = [mk(0), mk(1_000_000_000)];
        let settings = settings_with(&KNOWN_WATCHERS);
        let report = Report {
            pid: 1,
            start_time: 1,
            interval: Duration::from_secs(1),
            elapsed_secs: 1.0,
            samples: &samples,
            gaps: &[],
            events: &[],
            loss: TelemetryLoss {
                dropped_samples: 0,
                lost_scheduler_events: 0,
            },
            outcome: RunOutcome::DurationElapsed,
            hz: 100,
            settings: &settings,
            scheduler: SchedulerReport::empty(),
            storage: None,
        };
        assert_eq!(report.mean_cpu_pct(), 0.0);
        assert_eq!(report.peak_cpu_pct(), 0.0);
        assert_eq!(report.mean_ctxsw_per_sec(), 0.0);
        assert_eq!(report.peak_ctxsw(), 0);
        assert_eq!(report.io_totals(), (0, 0, 0, 0, 0.0));
    }

    /// A delayed sample widens its own window: the timestamps, not the
    /// configured interval, set the rate denominator.
    #[test]
    fn delayed_sample_widens_its_own_window() {
        use ryuk_core::time::MonotonicTimestamp;

        let mk = |nanos: u64, ticks: u64| RawSample {
            timestamp: MonotonicTimestamp::from_nanos(nanos),
            tick: nanos,
            cpu_ticks: Some(ticks),
            rss_bytes: Some(1),
            pss_bytes: None,
            voluntary_ctxsw: Some(0),
            nonvoluntary_ctxsw: Some(0),
            io_read_bytes: Some(0),
            io_write_bytes: Some(0),
            io_rchar_bytes: Some(0),
            io_wchar_bytes: Some(0),
        };
        // 100 ticks over a 2s gap is 50%, even though the configured
        // interval claims 1s — the gap is recorded, not hidden.
        let samples = [mk(0, 0), mk(2_000_000_000, 100)];
        let settings = settings_with(&KNOWN_WATCHERS);
        let report = Report {
            pid: 1,
            start_time: 1,
            interval: Duration::from_secs(1),
            elapsed_secs: 2.0,
            samples: &samples,
            gaps: &[],
            events: &[],
            loss: TelemetryLoss {
                dropped_samples: 0,
                lost_scheduler_events: 0,
            },
            outcome: RunOutcome::DurationElapsed,
            hz: 100,
            settings: &settings,
            scheduler: SchedulerReport::empty(),
            storage: None,
        };
        assert!((report.mean_cpu_pct() - 50.0).abs() < 1e-9);
    }

    /// Outcomes describe themselves in the report's closing line.
    #[test]
    fn outcomes_describe_themselves() {
        assert_eq!(
            RunOutcome::DurationElapsed.describe(),
            "target still running at duration end"
        );
        assert_eq!(
            RunOutcome::TargetExited { tick: 7 }.describe(),
            "target exited after tick 7"
        );
        assert!(
            RunOutcome::IdentityChanged { tick: 3 }
                .describe()
                .contains("reused")
        );
    }

    /// Session-record wall clocks are plausible Unix seconds, never
    /// zero on a running system and never in the future-plus-slack.
    #[test]
    fn unix_clock_reads_plausible_session_times() {
        let now = unix_secs_now();
        assert!(now > 1_700_000_000, "wall clock should be past 2023: {now}");
    }

    /// Every profile must name watchers the CLI actually accepts. The
    /// placeholder names `rss`/`pss` used here used to make `--profile`
    /// exit 1 on `watch` and silently disable memory elsewhere.
    #[test]
    fn every_profile_resolves_to_known_watchers() {
        for name in ["light", "balanced", "scheduler", "evidence", "forensic"] {
            let spec = profile_spec(name).expect("known profile");
            for watcher in spec.watchers {
                assert!(
                    KNOWN_WATCHERS.contains(watcher),
                    "profile {name} names unknown watcher {watcher}"
                );
            }
            let mut settings = settings_with(&[]);
            apply_profile(&mut settings, name, None).expect("apply");
            assert!(validate_watchers(&settings).is_ok(), "profile {name}");
        }
    }

    /// Profiles are cost switches, not display presets: each resolves to
    /// a distinct plan, and the expensive reads are gated differently.
    #[test]
    fn profiles_change_real_collection_work() {
        let plan_for = |name: &str| {
            let spec = profile_spec(name).expect("known profile");
            let names: Vec<String> = spec.watchers.iter().map(|w| (*w).to_string()).collect();
            ObservationPlan::from_watchers(&names, spec.pss_every_n_ticks, spec.io_every_n_ticks)
        };
        let plans: Vec<_> = ["light", "balanced", "scheduler", "evidence", "forensic"]
            .into_iter()
            .map(|name| (name, plan_for(name)))
            .collect();
        for (i, (_, a)) in plans.iter().enumerate() {
            for (_, b) in plans.iter().skip(i + 1) {
                assert_ne!(a, b, "profiles must resolve to distinct plans");
            }
        }

        let light = plan_for("light");
        assert!(light.memory, "light still collects cheap RSS from stat");
        assert!(!light.wants_pss(0), "light must not pay for smaps_rollup");
        assert!(!light.wants_io(0), "light must not read /proc/<pid>/io");
        assert!(!light.scheduler, "light must not arm the event source");

        let forensic = plan_for("forensic");
        assert!(forensic.wants_pss(0), "forensic wants PSS on tick zero");
        assert!(forensic.wants_pss(1), "forensic wants PSS every tick");
        assert!(forensic.wants_io(1), "forensic wants I/O every tick");
        assert!(forensic.scheduler, "forensic wants scheduler events");
    }

    /// An explicit `--interval-ms` wins over the profile's cadence; the
    /// settings registry has already folded the flag into `settings`.
    #[test]
    fn an_explicit_interval_overrides_the_profile_cadence() {
        let mut settings = settings_with(&[]);
        apply_profile(&mut settings, "forensic", Some(750)).expect("apply");
        assert_eq!(settings.interval_ms, 750);
        // The watcher set and cadences still come from the profile.
        assert!(settings.watchers.iter().any(|w| w == WATCHER_SCHEDULER));
        assert_eq!(settings.pss_every_n_ticks, 1);
    }

    /// Without an override the profile's cadence is used verbatim.
    #[test]
    fn a_profile_supplies_the_cadence_when_no_flag_is_given() {
        let mut settings = settings_with(&[]);
        apply_profile(&mut settings, "light", None).expect("apply");
        assert_eq!(settings.interval_ms, 1_000);
        assert_eq!(settings.pss_every_n_ticks, 0);
        assert_eq!(settings.io_every_n_ticks, 0);
    }

    /// A mistyped profile is a usage error, not a silent default.
    #[test]
    fn an_unknown_profile_is_rejected() {
        let mut settings = settings_with(&[]);
        assert!(apply_profile(&mut settings, "turbo", None).is_err());
    }

    /// Evidence-oriented profiles turn detection on; the cheap ones do
    /// no detection work at all. This is a real switch: a session with
    /// no detector does no extra work per sample.
    #[test]
    fn evidence_profiles_enable_detection_and_cheap_profiles_do_not() {
        for (profile, expected) in [
            ("light", false),
            ("balanced", false),
            ("scheduler", false),
            ("evidence", true),
            ("forensic", true),
        ] {
            let mut settings = settings_with(&[]);
            apply_profile(&mut settings, profile, None).expect("apply");
            assert_eq!(
                settings.anomaly_detection, expected,
                "profile {profile} detection flag"
            );
        }
    }

    /// Evidence profiles enable adaptive cadence; cheap ones do not.
    #[test]
    fn evidence_profiles_enable_adaptive_cadence() {
        for (profile, expected) in [
            ("light", false),
            ("balanced", false),
            ("scheduler", false),
            ("evidence", true),
            ("forensic", true),
        ] {
            let mut settings = settings_with(&[]);
            apply_profile(&mut settings, profile, None).expect("apply");
            assert_eq!(
                settings.adaptive, expected,
                "profile {profile} adaptive flag"
            );
        }
    }

    /// An anomaly event becomes a named range with run-relative
    /// offsets; lifecycle events are not evidence ranges.
    #[test]
    fn anomaly_events_become_named_evidence_ranges() {
        use ryuk_core::time::MonotonicTimestamp;
        let events = vec![
            SessionEvent::AnomalyDetected {
                tick: 42,
                metric: "cpu".to_string(),
                description: "cpu changed +900.0%".to_string(),
                start: MonotonicTimestamp::from_nanos(95_000_000_000),
                end: MonotonicTimestamp::from_nanos(105_000_000_000),
            },
            SessionEvent::CommChanged {
                tick: 7,
                before: "a".to_string(),
                after: "b".to_string(),
            },
        ];
        let ranges = evidence_ranges_from_events(&events, 90_000_000_000);
        assert_eq!(ranges.len(), 1, "only anomalies name evidence: {ranges:?}");
        let range = &ranges[0];
        assert_eq!(range.name, "anomaly-cpu-42");
        assert!((range.start_offset_secs - 5.0).abs() < 1e-9);
        assert!((range.end_offset_secs - 15.0).abs() < 1e-9);
        assert_eq!(range.reason, "cpu changed +900.0%");
    }

    /// A profile only ever turns detection on; it must not clear an
    /// explicit request from the operator.
    #[test]
    fn a_profile_does_not_turn_off_explicit_detection() {
        let mut settings = settings_with(&[]);
        settings.anomaly_detection = true;
        apply_profile(&mut settings, "light", None).expect("apply");
        assert!(settings.anomaly_detection);
    }
}
