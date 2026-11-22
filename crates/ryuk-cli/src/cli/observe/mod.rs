//! The observing half of the CLI: attach, sample, persist, and finalize.
//!
//! `watch`, `run`, and `attach` all share this path. Keeping it out of the
//! `watch` subcommand means those commands depend downward on observation
//! machinery instead of sideways on one sibling's implementation.

pub(crate) mod live;
pub(crate) mod records;
pub(crate) mod report;
pub(crate) mod scheduler;

use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ryuk_collect::{CollectError, clock_ticks_per_second, monotonic_nanos, process_details};
use ryuk_core::live::{FinalReport, StoreProgress};
use ryuk_core::plan::ObservationPlan;
use ryuk_runtime::{CancellationToken, Session, SessionObserver, SessionOutcome};
use ryuk_storage::{
    CHUNK_FORMAT_VERSION, ChunkStore, DEFAULT_CHUNK_CAPACITY, RedbStore, RetentionPolicy,
    SchedulerSummary, SessionMeta, StorageSink,
};

use super::args::IdentityArgs;
use super::profile::validate_watchers;
use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_USAGE};
use crate::settings::Settings;
pub(crate) use live::{LiveSession, attach_live};
use records::{MAX_PERSISTED_EVENTS, evidence_ranges_from_events, persisted_events};
use report::{Report, SchedulerReport, StorageSection};
pub(crate) use scheduler::maybe_scheduler_source;

/// How a run ended — printed as the closing line of the report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunOutcome {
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
    pub(crate) fn describe(self) -> String {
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

pub(crate) struct SessionStart {
    pub(crate) wall_secs: u64,
    pub(crate) monotonic_nanos: u64,
    pub(crate) comm: String,
    pub(crate) cmdline: String,
    /// What the user named this run, if anything, plus the launch context
    /// discovery needs. Explicit flags fill the stored identity first,
    /// discovery fills what is left, the process name is the fallback.
    pub(crate) identity: IdentityArgs,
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

/// Wall-clock seconds since the Unix epoch, for session records.
/// Display metadata captured by the caller — never a clock read hidden
/// inside storage. Falls back to zero on a pre-epoch clock, which cannot
/// happen on a running Linux system; the record stays well-formed either
/// way.
pub(crate) fn unix_secs_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Apply the detector/adaptive switches the settings ask for.
///
/// `watch` used to skip this wiring while `run` and `attach` enabled it, so
/// a profile that promised anomaly evidence produced none when invoked as
/// the most direct command. One helper, called from every observing path,
/// keeps the promise.
pub(crate) fn arm_policies(mut session: Session, settings: &Settings) -> Session {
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
    session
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
    let session = arm_policies(session, settings);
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
pub(crate) fn run_with_store(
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
        summary: Default::default(),
        command: start.identity.launcher,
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
