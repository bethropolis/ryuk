//! The observation session: attach, sample on absolute deadlines, finalize.
//!
//! The long-lived runtime half of `watch`. The CLI command owns argument
//! parsing and the final report; *this* type owns the attach → sample →
//! finalize lifecycle, including the absolute-deadline loop, the bounded
//! producer → consumer pipeline, and lifecycle handling, so it can be
//! driven by tests without a subprocess.
//!
//! Two consumption modes: [`Session::run`] collects the finished run
//! for the short-watch harness, while
//! [`Session::run_with_sink`] streams observations into an
//! [`ObservationSink`] so a long-lived profiler never needs an
//! ever-growing `Vec`. Between the sampler and the sink sits a bounded
//! pipeline: when the sink cannot keep up, the oldest low-value
//! samples are dropped and counted ([`TelemetryLoss`]) instead of
//! growing memory without bound (PLAN.md §6; AGENTS.md §12).
//!
//! The crate is thread-light: one sampler thread (the calling thread)
//! plus one consumer thread per running session, both joined before the
//! run returns. No global threads, no daemon by default (PLAN.md §6.5).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ryuk_analysis::AdaptiveDriver;
use ryuk_analysis::AdaptivePolicy as AdaptiveDriverPolicy;
use ryuk_collect::{
    CollectError, CommChange, MAX_DRAIN_PER_TICK, PidFd, ProcfsWatcher, SchedulerSource,
    boottime_nanos,
};
use ryuk_core::plan::ObservationPlan;
use ryuk_core::sample::RawSample;
use ryuk_core::scheduler::{DelayTracker, SchedulerCoverage, SchedulerEvent, WakeupDelay};
use ryuk_core::sink::ObservationSink;
use ryuk_core::time::MonotonicTimestamp;

use crate::engine::EventEngine;

/// How many samples the producer → consumer channel stages before
/// backpressure engages. At a 1 Hz cadence this is about a minute of
/// observations; a [`RawSample`] is well under 100 bytes, so the hot
/// bound is a few KiB regardless of session length.
pub const DEFAULT_PIPELINE_CAPACITY: usize = 64;

pub const DEFAULT_DELAY_CAPACITY: usize = 4096;

/// How many recent delays a live scheduler snapshot summarizes.
///
/// Bounded on purpose: publishing every delay a wakeup-heavy target
/// produces would make the cost of watching scale with the target's
/// activity, which is exactly what a profiler must not do.
pub const LIVE_DELAY_WINDOW: usize = 64;

/// Something that can unblock a session's kernel wait.
///
/// The point of the abstraction: [`CancellationToken`] knows how to *ask*
/// for cancellation without knowing that the kernel's answer is an
/// `eventfd` write. [`crate::engine::CancelSignal`] is the implementation
/// the engine hands it.
pub trait CancelWake: std::fmt::Debug + Send + Sync {
    /// Make a blocked wait return. Must not block, and must be safe to
    /// call from a thread that is not the waiter.
    fn wake(&self);
}

#[derive(Debug, Default)]
struct TokenState {
    flag: Arc<AtomicBool>,
    waker: Option<Box<dyn CancelWake>>,
}

/// Cancellation, shared between whoever requests it and the session's
/// kernel wait.
///
/// Requesting cancellation sets a flag *and* wakes the engine, so the
/// session notices within microseconds instead of at its next tick. The
/// flag alone is kept because it is what [`Self::is_cancelled`] reads
/// without touching any file descriptor — including on the degraded sleep
/// path, where no `eventfd` exists.
#[derive(Debug, Clone, Default)]
pub struct CancellationToken(Arc<Mutex<TokenState>>);

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    /// Request cancellation and wake the session if it is waiting.
    ///
    /// Idempotent. The waker runs while the lock is held, which is safe
    /// because [`CancelWake::wake`] is a single non-blocking `eventfd`
    /// write: it cannot block, and it cannot re-enter this mutex.
    pub fn cancel(&self) {
        let state = self.lock();
        state.flag.store(true, Ordering::Release);
        if let Some(waker) = state.waker.as_deref() {
            waker.wake();
        }
    }

    /// Whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.lock().flag.load(Ordering::Acquire)
    }

    /// The raw flag, for the engine's degraded path and for tests.
    pub fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.lock().flag)
    }

    /// Register the engine's wakeup, replacing any previous one.
    ///
    /// A token cancelled *before* the engine existed would otherwise leave
    /// the session blocked in `epoll_wait` until its next tick, so an
    /// already-set flag wakes the freshly attached waker immediately.
    fn attach(&self, waker: Box<dyn CancelWake>) {
        let mut state = self.lock();
        let cancelled = state.flag.load(Ordering::Acquire);
        state.waker = Some(waker);
        if cancelled && let Some(waker) = state.waker.as_deref() {
            waker.wake();
        }
    }

    /// Lock, tolerating poisoning: a panicked holder leaves a flag and a
    /// waker that are still safe to read, and one thread's panic must not
    /// turn into a stuck session.
    fn lock(&self) -> std::sync::MutexGuard<'_, TokenState> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

struct DelayAccumulator {
    retained: VecDeque<WakeupDelay>,
    capacity: usize,
    dropped: u64,
}

impl DelayAccumulator {
    fn new() -> Self {
        Self {
            retained: VecDeque::with_capacity(DEFAULT_DELAY_CAPACITY),
            capacity: DEFAULT_DELAY_CAPACITY,
            dropped: 0,
        }
    }

    fn extend(&mut self, delays: impl IntoIterator<Item = WakeupDelay>) {
        for delay in delays {
            if self.retained.len() == self.capacity {
                self.retained.pop_front();
                self.dropped = self.dropped.saturating_add(1);
            }
            self.retained.push_back(delay);
        }
    }

    fn finish(self) -> (Vec<WakeupDelay>, u64) {
        (self.retained.into_iter().collect(), self.dropped)
    }

    /// The most recent `window` delays, for a live snapshot.
    ///
    /// A bounded *recent* window rather than the whole retained run: a
    /// wakeup-heavy target would otherwise make the cost of publishing grow
    /// with how busy it is (AGENTS.md §25 — keep recent detail, aggregate
    /// the rest), and a percentile over the last few hundred delays is the
    /// figure a viewer watching *now* actually wants.
    fn recent(&self, window: usize) -> Vec<WakeupDelay> {
        let skip = self.retained.len().saturating_sub(window);
        self.retained.iter().skip(skip).copied().collect()
    }

    /// How many delays are retained.
    fn len(&self) -> usize {
        self.retained.len()
    }
}

/// Monotonic-vs-boottime skew at or above this is reported as a possible
/// system suspend rather than scheduling noise. Suspends last seconds to
/// hours; scheduler jitter lives in milliseconds — with two orders of
/// magnitude between them, thirty seconds misclassifies neither.
pub const SUSPEND_THRESHOLD: Duration = Duration::from_secs(30);

/// How an observation run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionOutcome {
    /// The requested duration elapsed with the target still alive.
    DurationElapsed,
    /// The target exited mid-run, after the given sample count.
    TargetExited { samples: u64 },
    /// The PID came back as a different process (kernel PID reuse).
    IdentityChanged { samples: u64 },
    /// The caller requested cancellation.
    Cancelled { samples: u64 },
}

impl SessionOutcome {
    /// One-line closing description for reports.
    pub fn describe(self) -> String {
        match self {
            SessionOutcome::DurationElapsed => "target still running at duration end".to_string(),
            SessionOutcome::TargetExited { samples } => {
                format!("target exited after {samples} sample(s)")
            }
            SessionOutcome::IdentityChanged { samples } => {
                format!("pid reused by a new process after {samples} sample(s)")
            }
            SessionOutcome::Cancelled { samples } => {
                format!("observer cancelled after {samples} sample(s)")
            }
        }
    }
}

/// A finished observation run: cumulative observations plus how it ended.
#[derive(Debug)]
pub struct SessionRun {
    /// Every observation collected, in capture order.
    pub samples: Vec<RawSample>,
    /// How the run ended.
    pub outcome: SessionOutcome,
    /// Wall-clock time from session start to the last sample.
    /// Display-only: rates derive from per-pair monotonic timestamps.
    pub elapsed: Duration,
    /// Kernel identity of the observed process.
    pub start_time: u64,
    /// Intervals where capture lagged behind schedule (see
    /// [`SamplingGap`]). Empty is the common case.
    pub gaps: Vec<SamplingGap>,
    /// Lifecycle events observed mid-run (exec heuristics, …).
    /// Empty is the common case.
    pub events: Vec<SessionEvent>,
    /// Telemetry the pipeline dropped under backpressure. Zero is the
    /// common case; nonzero means the sink was slower than the sampler
    /// and the report must say so.
    pub loss: TelemetryLoss,
    /// Wakeup delays paired during the run, in completion order. Empty
    /// when no event source was attached — absent data, not zero delay.
    ///
    /// Like `samples`, this accumulates for the run's lifetime: the
    /// short-harness `run` path keeps everything, while a future
    /// streaming consumer will histogram instead. Pairing state itself
    /// stays bounded (one pending wakeup per tid); only completed
    /// delays accumulate here.
    pub scheduler_delays: Vec<WakeupDelay>,
    pub scheduler_delays_dropped: u64,
    /// Wakeup events observed during the run (paired, coalesced, and
    /// unpaired alike — the rate denominator).
    pub scheduler_wakeups: u64,
    /// Wakeups still unanswered at finalize (task still runnable, or
    /// gone without a switch-in). Counted, never silently dropped.
    pub scheduler_unpaired: u64,
    /// Whether an event source was attached for this run. Lets the
    /// report distinguish "source attached, target never woke" (data:
    /// zero wakeups) from "no source attached" (absent data) — the
    /// honest-vocabulary difference between zero and unknown.
    pub scheduler_source_attached: bool,
    /// How much of the target's thread group the scheduler source actually
    /// covered. Kept here for the same reason as on [`SessionSummary`]: the
    /// no-store report path reads this struct, and it must not launder a
    /// partial filter into a whole one either.
    pub scheduler_coverage: Option<SchedulerCoverage>,
}

/// A finished observation run without the samples: what
/// [`run_with_sink`][Session::run_with_sink] hands back when the
/// observations themselves went to a sink (disk, downsampler, …).
#[derive(Debug)]
pub struct SessionSummary {
    /// How many observations the sink received.
    pub sample_count: u64,
    /// How the run ended.
    pub outcome: SessionOutcome,
    /// Wall-clock time from session start to the last sample.
    pub elapsed: Duration,
    /// Kernel identity of the observed process.
    pub start_time: u64,
    /// Intervals where capture lagged behind schedule.
    pub gaps: Vec<SamplingGap>,
    /// Lifecycle events observed mid-run.
    pub events: Vec<SessionEvent>,
    /// Telemetry the pipeline dropped under backpressure. See
    /// [`SessionRun::loss`].
    pub loss: TelemetryLoss,
    /// Wakeup delays paired during the run. See
    /// [`SessionRun::scheduler_delays`].
    pub scheduler_delays: Vec<WakeupDelay>,
    pub scheduler_delays_dropped: u64,
    /// Wakeup events observed during the run. See
    /// [`SessionRun::scheduler_wakeups`].
    pub scheduler_wakeups: u64,
    /// Wakeups still unanswered at finalize. See
    /// [`SessionRun::scheduler_unpaired`].
    pub scheduler_unpaired: u64,
    /// Whether an event source was attached for this run. See
    /// [`SessionRun::scheduler_source_attached`].
    pub scheduler_source_attached: bool,
    /// How much of the target's thread group the scheduler source actually
    /// covered, when it filters on one.
    ///
    /// `None` means the source has no filter, or coverage could not be
    /// determined — deliberately not "complete". A source attached to a
    /// thread-heavy target can be watching only part of it, and the
    /// percentiles above are then computed over that part alone.
    pub scheduler_coverage: Option<SchedulerCoverage>,
}

/// Telemetry the session chose to lose rather than grow memory
/// (PLAN.md §6.2; AGENTS.md §26: target health > telemetry completeness).
///
/// A lost sample is evidence about the *profiler* — the sink was slower
/// than the sampler — never evidence about the target. It is counted
/// here and reported, never silently converted into a gap-free history.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TelemetryLoss {
    /// Samples dropped from a full pipeline because the consumer could
    /// not keep up. The dropped samples are always the *oldest* staged
    /// ones: recent high-resolution history is preserved first
    /// (AGENTS.md §25).
    pub dropped_samples: u64,
    /// Scheduler events the source observed but could not deliver
    /// (ring-buffer overwrite, full staging queue). After loss, exact
    /// wakeup totals are unknown — the report says "at least N", never
    /// a precise count (AGENTS.md §20).
    pub lost_scheduler_events: u64,
}

impl TelemetryLoss {
    /// Whether anything was lost, of either kind.
    pub fn is_empty(self) -> bool {
        self.dropped_samples == 0 && self.lost_scheduler_events == 0
    }
}

/// One interval where reality lagged behind the schedule (PLAN.md §5.3).
///
/// Absolute deadlines keep long-run drift from accumulating, but they
/// cannot conjure a sample that never ran: when the profiler wakes late
/// — load, suspension, a slow procfs read — the missing time is recorded
/// here instead of being papered over with fabricated samples.
///
/// A gap is recorded when the monotonic time between two consecutive
/// captures exceeds twice the configured interval: at least one full
/// expected tick passed without an observation. Smaller jitter is
/// ordinary scheduling noise, not a gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SamplingGap {
    /// Tick of the sample *before* the stretched interval.
    pub after_tick: u64,
    /// The configured sampling interval — what the gap "should" have been.
    pub expected: Duration,
    /// The monotonic time actually elapsed before the next capture.
    pub actual: Duration,
}

impl SamplingGap {
    /// Decide whether the `actual` time after tick `after_tick` is a gap
    /// worth recording under the `expected` interval: strictly more than
    /// twice the interval, so at least one full expected tick passed
    /// without an observation. Pure decision logic, unit-tested below;
    /// `drive` applies it per consecutive pair.
    pub fn detect(after_tick: u64, expected: Duration, actual: Duration) -> Option<Self> {
        if !expected.is_zero() && actual > expected.saturating_mul(2) {
            Some(Self {
                after_tick,
                expected,
                actual,
            })
        } else {
            None
        }
    }
}

/// A lifecycle fact observed mid-run (PLAN.md §5.2).
///
/// Observations are periodic state; events are things that happened.
/// The session keeps them separate so a future event-driven backend
/// (eBPF) can feed the same type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEvent {
    /// The target's main-thread `comm` changed between two samples.
    /// Consistent with `execve`, but rename-happy threads make it a
    /// heuristic — the report says "suspected", never "exec'd".
    CommChanged {
        /// Tick of the sample that carried the new `comm`.
        tick: u64,
        /// Previous `comm`.
        before: String,
        /// New `comm`.
        after: String,
    },
    /// The machine may have suspended between two samples: `CLOCK_BOOTTIME`
    /// advanced far more than `CLOCK_MONOTONIC` (see
    /// [`detect_suspend`]). An extreme scheduling stall is
    /// indistinguishable from a short suspend by clocks alone, so the
    /// report says "suspected", never "suspended".
    SuspendSuspected {
        /// Tick of the sample after the skew.
        tick: u64,
        /// The boottime-minus-monotonic skew — the time unaccounted for.
        duration: Duration,
    },
    /// A streaming detector saw a metric excursion in a fresh sample.
    ///
    /// The range is run-relative, so it names the same moment in every
    /// run of the same workload. It is an observation, not a verdict:
    /// the description says what moved and by how much, and the reader
    /// decides what it means (AGENTS.md §24).
    AnomalyDetected {
        tick: u64,
        /// Which metric moved: `cpu`, `rss`, or `ctxsw`.
        metric: String,
        /// Human-readable observation with the baseline and the change.
        description: String,
        /// Start of the excursion, on the run's own monotonic clock.
        start: MonotonicTimestamp,
        /// End of the excursion, on the run's own monotonic clock.
        end: MonotonicTimestamp,
    },
    /// The sampling cadence changed because of an adaptive policy.
    ///
    /// Mid-run cadence changes are profiler facts, not target behavior.
    /// They are recorded so a mixed-cadence run can be read honestly:
    /// a CPU series spanning two cadences is not one measurement.
    CaptureModeChanged {
        tick: u64,
        /// Cadence before the change, in milliseconds.
        from_ms: u64,
        /// Cadence after the change, in milliseconds.
        to_ms: u64,
        /// Why the cadence moved.
        reason: String,
    },
}

impl SessionEvent {
    /// One-line human description for reports.
    pub fn describe(&self) -> String {
        match self {
            SessionEvent::CommChanged {
                tick,
                before,
                after,
            } => {
                format!("possible exec at tick {tick}: comm '{before}' → '{after}'")
            }
            SessionEvent::SuspendSuspected { tick, duration } => {
                format!(
                    "possible system suspend of {:.0}s before tick {tick} (clock skew; a long stall reads the same)",
                    duration.as_secs_f64()
                )
            }
            SessionEvent::AnomalyDetected {
                tick,
                metric: _,
                description,
                ..
            } => format!("anomaly at tick {tick}: {description}"),
            SessionEvent::CaptureModeChanged {
                tick,
                from_ms,
                to_ms,
                reason,
            } => format!(
                "capture cadence {from_ms}ms → {to_ms}ms at tick {tick} ({reason}; profiler-side change)"
            ),
        }
    }
}

/// Minimum ticks between *emitted* anomaly events. Detection still runs
/// on every sample; this only bounds how many markers reach the report
/// and the live socket, so a pathological run cannot flood either.
/// It is an emission guard, not a detection threshold — those are all
/// explicit in `AnomalyPolicy`.
const ANOMALY_EVENT_COOLDOWN_TICKS: u64 = 10;

/// Turn the detector's metric into short, stable vocabulary for reports.
fn anomaly_metric_name(metric: &ryuk_analysis::anomaly::AnomalyMetric) -> &'static str {
    use ryuk_analysis::anomaly::AnomalyMetric;
    match metric {
        AnomalyMetric::CpuMeanPercent => "cpu",
        AnomalyMetric::RssLastBytes => "rss",
        AnomalyMetric::ContextSwitchesPerSecond => "ctxsw",
    }
}

/// Describe an excursion without turning it into a verdict.
///
/// Backpressure loss is named when present: a marker emitted after the
/// pipeline has dropped samples cannot claim its surrounding window is
/// complete, and saying so is the difference between evidence and a
/// guess (AGENTS.md §20).
fn anomaly_description(
    marker: &ryuk_analysis::anomaly::AnomalyMarker,
    samples_lost: u64,
) -> String {
    let change = marker
        .relative_percent
        .map(|value| format!("{value:+.1}%"))
        .unwrap_or_else(|| "relative change unavailable".to_string());
    let score = marker
        .z_score
        .map(|value| format!(" ({value:+.1} sigma)"))
        .unwrap_or_else(|| " (step from a constant baseline; no sigma)".to_string());
    let loss = if samples_lost > 0 {
        format!(
            "; {samples_lost} earlier sample(s) lost under backpressure — surrounding window incomplete"
        )
    } else {
        String::new()
    };
    format!(
        "{} changed {change}{score}{loss}",
        anomaly_metric_name(&marker.metric)
    )
}

/// Decide whether the two clocks' elapsed times across one tick imply a
/// suspend: `boot_elapsed` (suspend-inclusive) minus `mono_elapsed`
/// (suspend-exclusive) at or above [`SUSPEND_THRESHOLD`]. Pure decision
/// logic, unit-tested below; the session applies it per consecutive pair.
///
/// Either boottime reading being zero means `clock_gettime` failed, and
/// unknown is not a suspend — `None`. (A zero *delta* with nonzero
/// readings is a genuine instant tick, also `None` unless paired with a
/// huge boottime jump, which is exactly the suspend signature.)
pub fn detect_suspend(
    tick: u64,
    mono_elapsed: Duration,
    boot_before: u64,
    boot_after: u64,
) -> Option<SessionEvent> {
    if boot_before == 0 || boot_after == 0 {
        return None;
    }
    let boot_elapsed = Duration::from_nanos(boot_after.saturating_sub(boot_before));
    let skew = boot_elapsed.saturating_sub(mono_elapsed);
    if skew >= SUSPEND_THRESHOLD {
        Some(SessionEvent::SuspendSuspected {
            tick,
            duration: skew,
        })
    } else {
        None
    }
}

/// An attached observation session on one process.
///
/// Owns the watcher, the plan, and the cadence. [`run`][Self::run]
/// blocks on absolute deadlines until the duration elapses, the target
/// exits, or the PID is reused — then hands back a [`SessionRun`].
/// Mid-run collector failures other than death/reuse are returned as
/// `Err`, never hidden.
#[derive(Debug)]
pub struct Session {
    watcher: ProcfsWatcher,
    plan: ObservationPlan,
    interval: Duration,
    duration: Option<Duration>,
    cancellation: CancellationToken,
    /// Event-driven exit hint. `None` where the kernel lacks pidfds —
    /// the deadline loop alone still detects death on the next sample,
    /// only later (PLAN.md §6.3 graceful degradation).
    pidfd: Option<PidFd>,
    /// Producer → consumer staging bound. See
    /// [`with_pipeline_capacity`][Self::with_pipeline_capacity].
    pipeline_capacity: usize,
    /// Event-driven scheduler telemetry, drained once per tick. `None`
    /// is the common case (plan off, or no source available): scheduler
    /// data is then absent, never zeroed.
    scheduler_source: Option<Box<dyn SchedulerSource>>,
    /// A cancellation endpoint supplied by the caller, so a signal handler
    /// can hold the matching end. `None` means the session mints its own
    /// when sampling starts, leaving only
    /// [`CancellationToken::cancel`] able to wake it.
    cancel_signal: Option<crate::engine::CancelSignal>,
    /// Where a running session's progress is published. `NoObserver` is the
    /// default, so a session nobody watches does no publishing work at all
    /// (AGENTS.md §3.3 — a switch must change work, not just output).
    observer: Arc<dyn crate::broadcaster::SessionObserver>,
    /// Optional streaming anomaly detector. `None` is the default: a
    /// session with no detector does no detection work at all.
    detector: Option<ryuk_analysis::StreamingDetector>,
    /// Tick of the last emitted anomaly event, for the emission cooldown.
    last_anomaly_tick: Option<u64>,
    /// Optional adaptive cadence driver. `None` keeps one fixed cadence.
    adaptive: Option<AdaptiveDriver>,
}

impl Session {
    /// Attach to `pid` and prepare a session under `plan`.
    ///
    /// A missing PID at attach is [`CollectError::NoSuchProcess`] —
    /// the caller decides whether that is a usage error or a retry.
    /// A pidfd is opened opportunistically for early exit wakeups;
    /// kernels without `pidfd_open` simply run without one.
    pub fn attach(
        pid: i32,
        plan: ObservationPlan,
        interval: Duration,
        duration: Duration,
    ) -> Result<Self, CollectError> {
        Self::attach_with_duration(pid, plan, interval, Some(duration))
    }

    pub fn attach_indefinite(
        pid: i32,
        plan: ObservationPlan,
        interval: Duration,
    ) -> Result<Self, CollectError> {
        Self::attach_with_duration(pid, plan, interval, None)
    }

    fn attach_with_duration(
        pid: i32,
        plan: ObservationPlan,
        interval: Duration,
        duration: Option<Duration>,
    ) -> Result<Self, CollectError> {
        let watcher = ProcfsWatcher::attach(pid)?;
        let pidfd = PidFd::open(pid);
        Ok(Self {
            watcher,
            plan,
            interval,
            duration,
            cancellation: CancellationToken::new(),
            pidfd,
            pipeline_capacity: DEFAULT_PIPELINE_CAPACITY,
            scheduler_source: None,
            cancel_signal: None,
            observer: Arc::new(crate::broadcaster::NoObserver),
            detector: None,
            last_anomaly_tick: None,
            adaptive: None,
        })
    }

    pub fn with_cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = cancellation;
        self
    }

    /// Publish this session's progress to `observer`.
    ///
    /// The seam keeps the sampling loop ignorant of transports: a live
    /// socket, a test recorder, and a metrics sink look the same here, and
    /// the default publishes nothing.
    pub fn with_observer(mut self, observer: Arc<dyn crate::broadcaster::SessionObserver>) -> Self {
        self.observer = observer;
        self
    }

    /// Run a streaming anomaly detector over every sample.
    ///
    /// Detection is opt-in: a session without a detector does no extra
    /// work. The detector only *emits events*; it does not change what is
    /// collected or how often. Preservation and adaptive cadence are
    /// separate decisions that consume these markers.
    pub fn with_detector(
        mut self,
        policy: ryuk_analysis::AnomalyPolicy,
        clock_ticks_per_second: u64,
    ) -> Self {
        self.detector = Some(ryuk_analysis::StreamingDetector::new(
            policy,
            clock_ticks_per_second,
        ));
        self
    }

    /// Change cadence around anomalies under `policy`.
    ///
    /// Needs a detector as well — without markers there is nothing to
    /// adapt to. An unusable policy is ignored: the run keeps its base
    /// cadence rather than guessing a replacement.
    pub fn with_adaptive(mut self, policy: AdaptiveDriverPolicy) -> Self {
        let base_ms = self.interval.as_millis().min(u64::MAX as u128) as u64;
        if policy.is_valid(base_ms) {
            self.adaptive = Some(AdaptiveDriver::new(policy, base_ms));
        }
        self
    }

    /// Supply the cancellation endpoint the engine will wait on.
    ///
    /// A daemon needs this: its SIGTERM handler must wake a session blocked
    /// in `epoll_wait`, and a handler can only do that by writing to an
    /// endpoint it already holds. Callers that do not need signals can skip
    /// it — the session creates an endpoint of its own.
    ///
    /// The endpoint has to be the one the session *checks*. Cancellation is
    /// observed by testing the session's own [`CancellationToken`], so a
    /// handler wired to some other file descriptor would wake the engine
    /// without ever setting the flag, and the session would keep sampling.
    /// This is why the CLI does not use this seam: its signal handling runs
    /// on a `signal_hook` iterator thread that calls
    /// [`CancellationToken::cancel`], which sets the flag *and* writes to
    /// the eventfd, so both the kernel path and the degraded sliced-sleep
    /// path are woken. Reaching for a raw handler here would look tidier and
    /// would quietly break the fallback.
    pub fn with_cancel_signal(mut self, signal: crate::engine::CancelSignal) -> Self {
        self.cancel_signal = Some(signal);
        self
    }

    /// Stage at most `capacity` samples between the sampler and the sink
    /// before backpressure drops the oldest staged sample (counted in
    /// [`TelemetryLoss`]). Clamped to at least 1: a zero-capacity channel
    /// would drop everything. Tests use small values to force pressure
    /// deterministically; production uses [`DEFAULT_PIPELINE_CAPACITY`].
    pub fn with_pipeline_capacity(mut self, capacity: usize) -> Self {
        self.pipeline_capacity = capacity.max(1);
        self
    }

    /// Attach a scheduler event source, drained once per tick when the
    /// plan enables the scheduler watcher. A source with the plan off
    /// is never drained (the plan is the cost switch); a plan with no
    /// source yields absent scheduler data. Tests use a
    /// [`SyntheticSchedulerSource`][ryuk_collect::SyntheticSchedulerSource];
    /// production will use the eBPF loader.
    pub fn with_scheduler_source(mut self, source: Box<dyn SchedulerSource>) -> Self {
        self.scheduler_source = Some(source);
        self
    }

    /// PID under observation.
    pub fn pid(&self) -> i32 {
        self.watcher.pid()
    }

    /// Kernel start-time identity of the observed process.
    pub fn start_time(&self) -> u64 {
        self.watcher.start_time()
    }

    /// Whether this session holds a pidfd exit hint. Primarily for
    /// tests: `None` on kernels without `pidfd_open` is supported, not a
    /// failure.
    #[cfg(test)]
    fn has_pidfd(&self) -> bool {
        self.pidfd.is_some()
    }

    /// Run until the duration elapses, the target exits, or the PID is
    /// reused. Absolute deadlines (`next_deadline += interval`), never
    /// `sleep(interval)` per iteration, so wake-up jitter cannot
    /// accumulate into drift over a long run.
    ///
    /// Short-harness convenience over [`run_with_sink`][Self::run_with_sink]:
    /// the samples accumulate in a `Vec`. Fine for a bounded `watch
    /// --duration`, wrong for hours-long profiling — stream there.
    pub fn run(self) -> Result<SessionRun, CollectError> {
        let mut samples: Vec<RawSample> = Vec::new();
        let summary = self.drive(&mut samples)?;
        Ok(SessionRun {
            samples,
            outcome: summary.outcome,
            elapsed: summary.elapsed,
            start_time: summary.start_time,
            gaps: summary.gaps,
            events: summary.events,
            loss: summary.loss,
            scheduler_delays: summary.scheduler_delays,
            scheduler_delays_dropped: summary.scheduler_delays_dropped,
            scheduler_wakeups: summary.scheduler_wakeups,
            scheduler_unpaired: summary.scheduler_unpaired,
            scheduler_source_attached: summary.scheduler_source_attached,
            scheduler_coverage: summary.scheduler_coverage,
        })
    }

    /// Run like [`run`][Self::run] but stream each observation into
    /// `sink` instead of retaining it. The returned [`SessionSummary`]
    /// carries the outcome, timing gaps, lifecycle events, and loss
    /// accounting — the small, rare data — while the (potentially
    /// unbounded) observation stream never sits in session memory.
    ///
    /// `S: Send` because the sink is fed from a consumer thread inside a
    /// [`std::thread::scope`]; the scope joins it before returning, so no
    /// `'static` bound leaks out. A sink that blocks forever stalls the
    /// run's return (its already-staged samples are still delivered) —
    /// sinks must make progress, the way files and bounded buffers do.
    pub fn run_with_sink<S: ObservationSink + Send>(
        self,
        sink: &mut S,
    ) -> Result<SessionSummary, CollectError> {
        self.drive(sink)
    }

    /// The shared attach → sample → finalize loop: a sampler on the
    /// calling thread feeds a bounded [`Pipeline`], one consumer thread
    /// drains it into the sink, and the scope joins the consumer before
    /// the summary returns — every produced sample is either delivered
    /// or counted in [`TelemetryLoss`], never stranded in a buffer.
    fn drive<S: ObservationSink + Send>(
        mut self,
        sink: &mut S,
    ) -> Result<SessionSummary, CollectError> {
        let pipeline = Pipeline::new(self.pipeline_capacity);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while let Some(sample) = pipeline.pop() {
                    sink.push(sample);
                }
            });
            let summary = self.produce(&pipeline);
            // No more pushes after this point on any path (`produce`
            // returned), so closing wakes the consumer exactly when the
            // queue drains — including on mid-run collector errors.
            pipeline.close();
            summary
        })
    }

    /// The sampling half of [`drive`][Self::drive]: attach → sample on
    /// cadence → outcome. Gaps are derived from consecutive monotonic
    /// capture timestamps, never from the tick counter: `tick` counts
    /// samples, time measures reality (PLAN.md §5.3; AGENTS.md §5).
    ///
    /// Between samples the loop blocks in the kernel
    /// ([`EventEngine`]) on four descriptors at once: the cadence timer,
    /// the target's pidfd, the cancellation eventfd, and the scheduler
    /// ring buffer. No sleeps, no polling slices, no wakeups the profiler
    /// did not ask for.
    ///
    /// The pidfd is only a wakeup hint: the sample's `(pid, start_time)`
    /// check stays the source of truth, so a hint that fires without the
    /// target actually being gone costs one extra sample and nothing else.
    fn produce(&mut self, pipeline: &Pipeline) -> Result<SessionSummary, CollectError> {
        let started = Instant::now();
        let end = self.duration.map(|duration| started + duration);
        // The engine and the token address the same eventfd counter, so a
        // write through either wakes the other's wait.
        let cancel_signal = self
            .cancel_signal
            .take()
            .unwrap_or_else(|| crate::engine::CancelSignal::new().expect("eventfd(2)"));
        let mut engine = EventEngine::new(
            self.interval,
            self.pidfd.as_ref(),
            self.cancellation.flag(),
            cancel_signal,
        );
        // Hand the engine's endpoint to the token so `CancellationToken::cancel`
        // from any thread unblocks the kernel wait.
        self.cancellation.attach(Box::new(engine.cancel_signal()));
        // The engine owns the live cadence; the driver only decides what
        // it should be next. Taking it out of `self` keeps the decision
        // state local to the loop.
        let mut adaptive = self.adaptive.take();
        if engine.is_degraded() {
            // Profiler-side, said out loud: cancellation will be noticed
            // within a slice rather than immediately.
            tracing::debug!("kernel event multiplexing unavailable; polling fallback in use");
        }
        if self.plan.scheduler
            && let Some(source) = self.scheduler_source.as_ref()
            && let Some(fd) = source.poll_fd()
        {
            // A source without a pollable descriptor is not a failure: the
            // cadence tick still drains it, just less promptly.
            if let Err(error) = engine.register_event_source(fd) {
                tracing::debug!(%error, "scheduler descriptor not registered; draining on cadence");
            }
        }

        let mut sample_count: u64 = 0;
        let mut gaps: Vec<SamplingGap> = Vec::new();
        let mut events: Vec<SessionEvent> = Vec::new();
        let mut last_sample_at = started;
        let mut prev: Option<(u64, MonotonicTimestamp)> = None;
        let mut prev_boot: Option<u64> = None;
        // Pairing state for the whole run: pending wakeups survive
        // across drains, so a wakeup late in tick N still pairs with a
        // switch-in early in tick N+1.
        let mut tracker = DelayTracker::new();
        let mut scheduler_delays = DelayAccumulator::new();
        let mut scheduler_wakeups: u64 = 0;
        // The last `(wakeups, paired)` published, so an unchanged scheduler
        // state does not go back on the wire every tick.
        let mut last_published = (u64::MAX, u64::MAX);
        // Whether the end-of-run one-shot timer has been armed. A run
        // without a duration never arms it.
        let mut end_armed = false;

        let outcome = loop {
            let signals = engine.wait().map_err(CollectError::Engine)?;

            // Cancellation wins over everything else in the same wakeup:
            // a run asked to stop stops, and the samples it already took
            // are still in the pipeline.
            if signals.cancelled {
                break SessionOutcome::Cancelled {
                    samples: sample_count,
                };
            }

            // A due tick, or the pidfd hinting at an exit, each mean "take
            // one sample". A hint and a tick landing together still take
            // exactly one: the sample count is evidence, and inventing a
            // second observation would be fabrication.
            if signals.timer || signals.target_exited {
                // The sample *is* the liveness check: a dead target
                // surfaces as NoSuchProcess here, a recycled PID as
                // ProcessIdentityChanged — on every tick, not just attach.
                match self.watcher.sample_with_plan(&self.plan) {
                    Ok(sample) => {
                        // Both clocks are read per tick, adjacent to the
                        // sample: `CLOCK_MONOTONIC` stamps the observation,
                        // `CLOCK_BOOTTIME` feeds suspend detection. Each is a
                        // vdso call — no syscall wakeup cost worth metering.
                        let boot_now = boottime_nanos();
                        if let Some((prev_tick, prev_ts)) = prev {
                            let mono_elapsed = sample.timestamp.saturating_duration_since(prev_ts);
                            if let Some(gap) =
                                // The interval that was actually scheduled for
                                // this tick, not the run's original cadence:
                                // an adaptive run can be denser in the middle
                                // and a gap must be measured against the
                                // cadence in force when the tick was due.
                                SamplingGap::detect(
                                    prev_tick,
                                    engine.interval(),
                                    mono_elapsed,
                                )
                            {
                                // Published as it happens: a stretched
                                // interval is something a viewer should see
                                // before the line jumps, not after.
                                self.observer.on_gap(gap);
                                gaps.push(gap);
                            }
                            if let Some(boot_before) = prev_boot
                                && let Some(event) =
                                    detect_suspend(prev_tick, mono_elapsed, boot_before, boot_now)
                            {
                                self.observer.on_event(&event);
                                events.push(event);
                            }
                        }
                        prev = Some((sample.tick, sample.timestamp));
                        prev_boot = Some(boot_now);
                        if let Some(CommChange { before, after }) = self.watcher.take_comm_change()
                        {
                            let event = SessionEvent::CommChanged {
                                tick: sample.tick,
                                before,
                                after,
                            };
                            self.observer.on_event(&event);
                            events.push(event);
                        }
                        // Streaming detection, when configured. The
                        // detector sees the sample before the pipeline
                        // consumes it and only emits events — it never
                        // changes what is collected or how often.
                        if let Some(detector) = self.detector.as_mut() {
                            let markers = detector.observe(&sample);
                            let cooled = self.last_anomaly_tick.is_none_or(|last| {
                                sample.tick.saturating_sub(last) >= ANOMALY_EVENT_COOLDOWN_TICKS
                            });
                            if cooled && let Some(marker) = markers.first() {
                                // The marker names the moment; the event
                                // names the surrounding interval whose
                                // evidence must survive pruning. No new
                                // samples are collected here — the range
                                // is a claim about history already stored.
                                let policy = detector.policy();
                                let before = (policy.preserve_before_secs * 1_000_000_000.0) as u64;
                                let after = (policy.preserve_after_secs * 1_000_000_000.0) as u64;
                                let event = SessionEvent::AnomalyDetected {
                                    tick: sample.tick,
                                    metric: anomaly_metric_name(&marker.metric).to_string(),
                                    description: anomaly_description(
                                        marker,
                                        pipeline.loss().dropped_samples,
                                    ),
                                    start: MonotonicTimestamp::from_nanos(
                                        marker.range.start.as_nanos().saturating_sub(before),
                                    ),
                                    end: MonotonicTimestamp::from_nanos(
                                        marker.range.end.as_nanos().saturating_add(after),
                                    ),
                                };
                                self.observer.on_event(&event);
                                events.push(event);
                                self.last_anomaly_tick = Some(sample.tick);
                                // Adaptive capture reacts to the marker,
                                // never to ordinary samples. Re-arming is
                                // profiler work and is reported as such.
                                if let Some(driver) = adaptive.as_mut()
                                    && driver.on_anomaly()
                                {
                                    let from_ms =
                                        engine.interval().as_millis().min(u64::MAX as u128) as u64;
                                    let to_ms = driver.interval_ms();
                                    if engine.set_interval(Duration::from_millis(to_ms)).is_ok() {
                                        let change = SessionEvent::CaptureModeChanged {
                                            tick: sample.tick,
                                            from_ms,
                                            to_ms,
                                            reason: "anomaly observed".to_string(),
                                        };
                                        self.observer.on_event(&change);
                                        events.push(change);
                                    } else {
                                        tracing::debug!(
                                            "cadence change refused; keeping {from_ms}ms"
                                        );
                                    }
                                }
                            }
                        }
                        // Published before the pipeline sees it, so a live
                        // viewer gets an observation when it is captured
                        // rather than whenever the sink gets round to it.
                        self.observer.on_sample(&sample);
                        pipeline.push(sample);
                        sample_count += 1;
                        last_sample_at = Instant::now();
                        // The driver counts this tick before deciding to
                        // return to the base cadence, so a dense sample is
                        // charged against the run-wide budget.
                        if let Some(driver) = adaptive.as_mut()
                            && let Some(to_ms) = driver.on_tick()
                        {
                            let from_ms =
                                engine.interval().as_millis().min(u64::MAX as u128) as u64;
                            if engine.set_interval(Duration::from_millis(to_ms)).is_ok() {
                                let change = SessionEvent::CaptureModeChanged {
                                    tick: sample.tick,
                                    from_ms,
                                    to_ms,
                                    reason: "dense hold elapsed or budget spent".to_string(),
                                };
                                self.observer.on_event(&change);
                                events.push(change);
                            }
                        }
                    }
                    Err(CollectError::NoSuchProcess(_)) => {
                        break SessionOutcome::TargetExited {
                            samples: sample_count,
                        };
                    }
                    Err(CollectError::ProcessIdentityChanged(_)) => {
                        break SessionOutcome::IdentityChanged {
                            samples: sample_count,
                        };
                    }
                    Err(error) => return Err(error),
                }
            }

            // Event-driven telemetry rides alongside the periodic sample:
            // one bounded drain per wakeup that could have produced events,
            // so scheduler work stays flat no matter how chatty the target
            // is. Draining on the tick too keeps a source without a
            // pollable descriptor working, just less promptly.
            // Thread reconciliation belongs to the cadence tick, not to
            // each event-driven drain: a wakeup storm must not turn into a
            // continuous `/proc` + BPF-map scan (REVIEW §5.3).
            if signals.timer
                && let Some(source) = self.scheduler_source.as_mut()
            {
                source.reconcile();
            }
            if signals.scheduler || signals.timer {
                self.drain_scheduler(&mut tracker, &mut scheduler_wakeups, &mut scheduler_delays);
                // Only when the numbers move: a snapshot per tick would put
                // an unchanged histogram on the wire ten times a second.
                let progress = (scheduler_wakeups, scheduler_delays.len() as u64);
                if progress != last_published {
                    last_published = progress;
                    self.observer.on_scheduler(
                        &crate::broadcaster::LiveBroadcaster::snapshot_from(
                            scheduler_wakeups,
                            &scheduler_delays.recent(LIVE_DELAY_WINDOW),
                            tracker.pending_count() as u64,
                            self.scheduler_source
                                .as_ref()
                                .map_or(0, |source| source.lost_events()),
                        ),
                    );
                }
            }

            if end.is_some_and(|end| Instant::now() >= end) {
                break SessionOutcome::DurationElapsed;
            }
            // When the run's end falls before the next periodic tick, aim
            // one wakeup straight at it: `--duration 10s` means ten
            // seconds, not ten seconds plus a fraction of an interval.
            if !end_armed && let Some(end) = end {
                let now = Instant::now();
                // Use the cadence actually in force: a denser window
                // makes the final tick land sooner, not later.
                if end.saturating_duration_since(now) < engine.interval() {
                    engine.arm_until(end).map_err(CollectError::Engine)?;
                    end_armed = true;
                }
            }
        };

        // One final drain after the loop: events that arrived with the
        // last tick's sample would otherwise be stranded. Unanswered
        // wakeups are counted, never silently dropped.
        self.drain_scheduler(&mut tracker, &mut scheduler_wakeups, &mut scheduler_delays);
        let (scheduler_delays, scheduler_delays_dropped) = scheduler_delays.finish();
        let scheduler_unpaired = tracker.drain_unpaired().len() as u64;
        let mut loss = pipeline.loss();
        loss.lost_scheduler_events = self
            .scheduler_source
            .as_ref()
            .map(|source| source.lost_events())
            .unwrap_or(0);

        Ok(SessionSummary {
            sample_count,
            outcome,
            elapsed: last_sample_at.saturating_duration_since(started),
            start_time: self.watcher.start_time(),
            gaps,
            events,
            loss,
            scheduler_delays,
            scheduler_delays_dropped,
            scheduler_wakeups,
            scheduler_unpaired,
            scheduler_source_attached: self.scheduler_source.is_some(),
            scheduler_coverage: self
                .scheduler_source
                .as_ref()
                .and_then(|source| source.coverage()),
        })
    }

    /// One bounded scheduler drain into the run's pairing state.
    ///
    /// Drains only when the plan enables the scheduler watcher: the
    /// plan is the cost switch, so an attached source with the plan off
    /// is left alone (and a plan with no source drains nothing — absent
    /// data, not an error).
    fn drain_scheduler(
        &mut self,
        tracker: &mut DelayTracker,
        wakeups: &mut u64,
        delays: &mut DelayAccumulator,
    ) {
        if !self.plan.scheduler {
            return;
        }
        let Some(source) = self.scheduler_source.as_mut() else {
            return;
        };
        let events = source.drain_events(MAX_DRAIN_PER_TICK);
        *wakeups += events
            .iter()
            .filter(|event| matches!(event, SchedulerEvent::WakeupObserved { .. }))
            .count() as u64;
        delays.extend(tracker.ingest(&events));
    }
}

/// Bounded staging between the sampler and the sink (PLAN.md §6.1).
///
/// One sampler pushes, one consumer pops; both sides never block on each
/// other beyond a mutex critical section of a few instructions. When the
/// buffer is full the *oldest* staged sample is discarded and counted —
/// recent high-resolution history is preserved first (AGENTS.md §25) —
/// and [`loss`][Self::loss] reports the count, so pressure is visible
/// instead of silent (PLAN.md §6.2).
///
/// [`close`][Self::close] wakes a blocked consumer exactly when the
/// queue drains, on every shutdown path including mid-run errors.
struct Pipeline {
    state: Mutex<PipelineState>,
    not_empty: Condvar,
    capacity: usize,
}

struct PipelineState {
    queue: VecDeque<RawSample>,
    closed: bool,
    dropped_samples: u64,
}

impl Pipeline {
    /// Stage up to `capacity` samples; clamped to at least 1 like every
    /// other total constructor in this codebase.
    fn new(capacity: usize) -> Self {
        Self {
            state: Mutex::new(PipelineState {
                queue: VecDeque::with_capacity(capacity.max(1)),
                closed: false,
                dropped_samples: 0,
            }),
            not_empty: Condvar::new(),
            capacity: capacity.max(1),
        }
    }

    /// Stage one sample, discarding the oldest staged sample (and
    /// counting it) when full. Never blocks: a slow sink costs data,
    /// never sampler progress or memory.
    fn push(&self, sample: RawSample) {
        let mut state = self.lock();
        if state.queue.len() >= self.capacity {
            state.queue.pop_front();
            state.dropped_samples += 1;
        }
        state.queue.push_back(sample);
        self.not_empty.notify_one();
    }

    /// Take the oldest staged sample, blocking while the queue is empty
    /// and open. Returns `None` once closed *and* drained — the consumer
    /// loop's exact termination condition on every path.
    fn pop(&self) -> Option<RawSample> {
        let mut state = self.lock();
        loop {
            if let Some(sample) = state.queue.pop_front() {
                return Some(sample);
            }
            if state.closed {
                return None;
            }
            state = self.wait(state);
        }
    }

    /// Stop accepting shutdown races: no further samples will arrive.
    /// Wakes the consumer so it drains whatever remains, then observes
    /// `closed && empty` and returns.
    fn close(&self) {
        self.lock().closed = true;
        self.not_empty.notify_all();
    }

    /// Samples dropped so far. Read once, after the consumer joined, so
    /// the count is final. Scheduler loss is unknown to the pipeline —
    /// the session fills it from the event source at finalize.
    fn loss(&self) -> TelemetryLoss {
        TelemetryLoss {
            dropped_samples: self.lock().dropped_samples,
            lost_scheduler_events: 0,
        }
    }

    /// Lock, tolerating poisoning: a panicked holder's data is still
    /// valid here (plain counters and samples), and the data path must
    /// stay total rather than cascade one thread's panic into another's.
    fn lock(&self) -> std::sync::MutexGuard<'_, PipelineState> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Wait, tolerating poisoning the same way as [`lock`][Self::lock].
    fn wait<'a>(
        &self,
        guard: std::sync::MutexGuard<'a, PipelineState>,
    ) -> std::sync::MutexGuard<'a, PipelineState> {
        self.not_empty
            .wait(guard)
            .unwrap_or_else(|poison| poison.into_inner())
    }
}
#[cfg(test)]
mod tests {
    use ryuk_collect::SyntheticSchedulerSource;

    use super::*;

    fn full_plan() -> ObservationPlan {
        ObservationPlan::all()
    }

    /// A session on our own process runs to duration end with ordered,
    /// timestamped observations.
    #[test]
    fn session_runs_to_duration_end() {
        let pid = std::process::id() as i32;
        let session = Session::attach(
            pid,
            full_plan(),
            Duration::from_millis(100),
            Duration::from_millis(250),
        )
        .expect("attach to self");
        assert_eq!(session.pid(), pid);
        let run = session.run().expect("run");
        assert_eq!(run.outcome, SessionOutcome::DurationElapsed);
        assert!(
            run.samples.len() >= 2,
            "expected several ticks, got {}",
            run.samples.len()
        );
        for pair in run.samples.windows(2) {
            assert!(pair[1].timestamp >= pair[0].timestamp);
            assert_eq!(pair[1].tick, pair[0].tick + 1);
        }
    }

    #[test]
    fn cancellation_stops_indefinite_session() {
        let cancellation = CancellationToken::new();
        let session = Session::attach_indefinite(
            std::process::id() as i32,
            full_plan(),
            Duration::from_millis(25),
        )
        .expect("attach to self")
        .with_cancellation(cancellation.clone());
        let cancel = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            cancellation.cancel();
        });
        let run = session.run().expect("cancelled run");
        cancel.join().expect("cancel thread");
        assert!(matches!(run.outcome, SessionOutcome::Cancelled { .. }));
    }

    /// The point of the event engine, measured: a session parked on a
    /// 60-second cadence must react to cancellation in *microseconds*, not
    /// at the next tick.
    ///
    /// The pre-`epoll` loop slept in 100 ms slices, so its floor was 100 ms
    /// no matter how slow the cadence was. The `eventfd` write makes the
    /// kernel wake the wait directly. The 200 ms bar is deliberately loose
    /// around the 10 ms target: a loaded CI box can deschedule the measuring
    /// thread for tens of milliseconds, and this asserts the mechanism
    /// (cadence-independent) rather than a machine's speed.
    #[test]
    fn cancellation_latency_does_not_depend_on_the_cadence() {
        let cancellation = CancellationToken::new();
        let session = Session::attach_indefinite(
            std::process::id() as i32,
            full_plan(),
            Duration::from_secs(60),
        )
        .expect("attach to self")
        .with_cancellation(cancellation.clone());
        let cancel = std::thread::spawn(move || {
            // Let the session reach its wait, so the measurement covers a
            // parked engine rather than setup.
            std::thread::sleep(Duration::from_millis(50));
            let requested_at = Instant::now();
            cancellation.cancel();
            requested_at
        });
        let run = session.run().expect("cancelled run");
        let stopped_at = Instant::now();
        let requested_at = cancel.join().expect("cancel thread");
        assert!(matches!(run.outcome, SessionOutcome::Cancelled { .. }));

        let latency = stopped_at.saturating_duration_since(requested_at);
        assert!(
            latency < Duration::from_millis(200),
            "cancellation took {latency:?} on a 60s cadence; the wait is not event-driven"
        );
    }

    #[test]
    fn session_attach_rejects_missing_pid() {
        let pid_max: i32 = std::fs::read_to_string("/proc/sys/kernel/pid_max")
            .expect("read pid_max")
            .trim()
            .parse()
            .expect("parse pid_max");
        match Session::attach(
            pid_max,
            full_plan(),
            Duration::from_millis(100),
            Duration::from_secs(1),
        ) {
            Err(CollectError::NoSuchProcess(p)) => assert_eq!(p, pid_max),
            other => panic!("expected NoSuchProcess, got {other:?}"),
        }
    }

    /// Outcomes describe themselves for report closing lines.
    #[test]
    fn outcomes_describe_themselves() {
        assert_eq!(
            SessionOutcome::DurationElapsed.describe(),
            "target still running at duration end"
        );
        assert!(
            SessionOutcome::TargetExited { samples: 7 }
                .describe()
                .contains("exited")
        );
        assert!(
            SessionOutcome::IdentityChanged { samples: 3 }
                .describe()
                .contains("reused")
        );
    }

    #[test]
    fn delay_accumulator_discards_oldest_beyond_capacity() {
        let mut delays = DelayAccumulator {
            retained: VecDeque::with_capacity(2),
            capacity: 2,
            dropped: 0,
        };
        delays.extend((0..5).map(|nanos| WakeupDelay {
            tid: 1,
            wakeup_at: MonotonicTimestamp::from_nanos(0),
            switch_in_at: MonotonicTimestamp::from_nanos(nanos),
        }));
        let (retained, dropped) = delays.finish();
        assert_eq!(retained.len(), 2);
        assert_eq!(dropped, 3);
        assert_eq!(retained[0].switch_in_at.as_nanos(), 3);
        assert_eq!(retained[1].switch_in_at.as_nanos(), 4);
    }

    #[test]
    fn scheduler_event_storm_keeps_summary_bounded() {
        struct CountingSink(u64);
        impl ObservationSink for CountingSink {
            fn push(&mut self, _sample: RawSample) {
                self.0 += 1;
            }
        }

        let mut source = SyntheticSchedulerSource::new();
        for index in 0..6_000_u64 {
            let at = MonotonicTimestamp::from_nanos(index * 10);
            source.stage([
                SchedulerEvent::WakeupObserved { tid: 7, at },
                SchedulerEvent::SwitchIn {
                    tid: 7,
                    at: MonotonicTimestamp::from_nanos(index * 10 + 1),
                },
            ]);
        }
        let mut sink = CountingSink(0);
        let summary = Session::attach(
            std::process::id() as i32,
            full_plan(),
            Duration::from_millis(1),
            Duration::from_millis(30),
        )
        .expect("attach to self")
        .with_scheduler_source(Box::new(source))
        .run_with_sink(&mut sink)
        .expect("storm run");

        assert!(sink.0 > 0);
        assert!(summary.scheduler_wakeups >= 5_000);
        assert_eq!(summary.scheduler_delays.len(), DEFAULT_DELAY_CAPACITY);
        assert!(summary.scheduler_delays_dropped >= 1_000);
    }

    /// Gap threshold semantics: ordinary jitter (≤ 2× interval) is not a
    /// gap; a stretch past two intervals is; a zero interval never flags
    /// (a zero-interval session is a tight loop, not a missed deadline).
    #[test]
    fn gap_detection_threshold() {
        let interval = Duration::from_millis(100);
        assert_eq!(
            SamplingGap::detect(0, interval, Duration::from_millis(50)),
            None
        );
        assert_eq!(
            SamplingGap::detect(0, interval, Duration::from_millis(200)),
            None,
            "exactly 2× is jitter, not a gap"
        );
        let gap = SamplingGap::detect(7, interval, Duration::from_millis(350))
            .expect("3.5× the interval is a gap");
        assert_eq!(gap.after_tick, 7);
        assert_eq!(gap.expected, interval);
        assert_eq!(gap.actual, Duration::from_millis(350));
        assert_eq!(
            SamplingGap::detect(0, Duration::ZERO, Duration::from_secs(1)),
            None
        );
    }

    /// A healthy local run records no gaps and no events: the fields
    /// exist and stay empty rather than filling with noise.
    #[test]
    fn healthy_run_records_no_gaps_or_events() {
        let pid = std::process::id() as i32;
        let run = Session::attach(
            pid,
            full_plan(),
            Duration::from_millis(50),
            Duration::from_millis(150),
        )
        .expect("attach to self")
        .run()
        .expect("run");
        assert_eq!(run.outcome, SessionOutcome::DurationElapsed);
        assert!(run.gaps.is_empty(), "unexpected gaps: {:?}", run.gaps);
        assert!(run.events.is_empty(), "unexpected events: {:?}", run.events);
        assert!(
            run.loss.is_empty(),
            "a healthy run with a fast sink loses nothing: {:?}",
            run.loss
        );
    }

    /// A detector with a deliberately hair-trigger policy emits named
    /// events, and the emission cooldown bounds them even when almost
    /// every sample looks anomalous. Detection still runs each tick;
    /// only the number of emitted markers is capped.
    #[test]
    fn a_detector_emits_bounded_named_events() {
        let policy = ryuk_analysis::AnomalyPolicy {
            history_len: 8,
            min_history: 2,
            z_threshold: 0.001,
            constant_jump_percent: 0.001,
            preserve_before_secs: 0.0,
            preserve_after_secs: 0.0,
        };
        let observer = Arc::new(RecordingObserver::default());
        let pid = std::process::id() as i32;
        let interval = Duration::from_millis(20);
        let duration = Duration::from_millis(300);
        let run = Session::attach(pid, full_plan(), interval, duration)
            .expect("attach to self")
            .with_detector(policy, ryuk_collect::clock_ticks_per_second())
            .with_observer(observer.clone() as Arc<dyn crate::broadcaster::SessionObserver>)
            .run()
            .expect("run");

        let anomalies: Vec<_> = run
            .events
            .iter()
            .filter(|event| matches!(event, SessionEvent::AnomalyDetected { .. }))
            .collect();
        assert!(
            !anomalies.is_empty(),
            "a hair-trigger policy should fire: {:?}",
            run.events
        );
        let bound = (run.samples.len() as u64).div_ceil(ANOMALY_EVENT_COOLDOWN_TICKS) as usize + 1;
        assert!(
            anomalies.len() <= bound,
            "cooldown must bound emitted events: {} > {bound}",
            anomalies.len()
        );
        // What reaches the observer is what was recorded — there is no
        // second, divergent path for live viewers.
        assert_eq!(
            observer.events.lock().expect("observer lock").len(),
            run.events.len()
        );
        for event in anomalies {
            let SessionEvent::AnomalyDetected {
                metric,
                description,
                start,
                end,
                ..
            } = event
            else {
                unreachable!("filtered to anomalies")
            };
            assert!(["cpu", "rss", "ctxsw"].contains(&metric.as_str()));
            assert!(description.contains(metric));
            assert!(start.as_nanos() <= end.as_nanos());
        }
    }

    /// Adaptive capture re-arms the timer and reports each switch. A
    /// mixed-cadence run must say so, because its samples are not one
    /// homogeneous measurement.
    #[test]
    fn adaptive_capture_reports_cadence_switches() {
        let detector_policy = ryuk_analysis::AnomalyPolicy {
            history_len: 8,
            min_history: 2,
            z_threshold: 0.001,
            constant_jump_percent: 0.001,
            preserve_before_secs: 0.0,
            preserve_after_secs: 0.0,
        };
        let adaptive_policy = AdaptiveDriverPolicy {
            dense_interval_ms: 20,
            dense_hold_ticks: 2,
            max_dense_ticks: 20,
        };
        let pid = std::process::id() as i32;
        let run = Session::attach(
            pid,
            full_plan(),
            Duration::from_millis(100),
            Duration::from_millis(400),
        )
        .expect("attach to self")
        .with_detector(detector_policy, ryuk_collect::clock_ticks_per_second())
        .with_adaptive(adaptive_policy)
        .run()
        .expect("run");

        let switches: Vec<_> = run
            .events
            .iter()
            .filter(|event| matches!(event, SessionEvent::CaptureModeChanged { .. }))
            .collect();
        assert!(
            !switches.is_empty(),
            "a hair-trigger detector should escalate: {:?}",
            run.events
        );
        for event in &switches {
            let SessionEvent::CaptureModeChanged {
                from_ms,
                to_ms,
                reason,
                ..
            } = event
            else {
                unreachable!("filtered")
            };
            assert!(from_ms != to_ms, "a switch must be a real change");
            assert!(reason.contains("anomaly") || reason.contains("hold"));
        }
        // The cadence change is profiler-side, never confused with a
        // lifecycle event about the target.
        assert!(
            run.events
                .iter()
                .any(|event| event.describe().contains("profiler-side change"))
        );
    }

    /// With no detector configured, the loop does no detection work and
    /// records no detection events — a real switch, not a display flag.
    #[test]
    fn no_detector_means_no_detection_events() {
        let pid = std::process::id() as i32;
        let run = Session::attach(
            pid,
            full_plan(),
            Duration::from_millis(20),
            Duration::from_millis(100),
        )
        .expect("attach to self")
        .run()
        .expect("run");
        assert!(
            run.events
                .iter()
                .all(|event| !matches!(event, SessionEvent::AnomalyDetected { .. })),
            "no detector must emit no anomaly events: {:?}",
            run.events
        );
    }

    /// The streaming mode hands every observation to the sink and reports
    /// the same count the `Vec` mode retains — the engine does not need
    /// the full history in memory to run a session.
    #[test]
    fn sink_streams_every_sample_without_retaining() {
        struct CountingSink {
            count: u64,
            last_tick: Option<u64>,
        }
        impl ObservationSink for CountingSink {
            fn push(&mut self, sample: RawSample) {
                // Ticks still arrive in order through the sink.
                if let Some(last) = self.last_tick {
                    assert_eq!(sample.tick, last + 1);
                }
                self.last_tick = Some(sample.tick);
                self.count += 1;
            }
        }

        let pid = std::process::id() as i32;
        let interval = Duration::from_millis(50);
        let duration = Duration::from_millis(150);
        let summary = Session::attach(pid, full_plan(), interval, duration)
            .expect("attach to self")
            .run_with_sink(&mut CountingSink {
                count: 0,
                last_tick: None,
            })
            .expect("streaming run");
        assert_eq!(summary.outcome, SessionOutcome::DurationElapsed);
        assert!(summary.sample_count >= 2, "got {}", summary.sample_count);

        let retained = Session::attach(pid, full_plan(), interval, duration)
            .expect("attach to self")
            .run()
            .expect("retained run");
        // Same workload, same cadence: the streamed count and the
        // retained length agree up to scheduling fuzz (±1 tick).
        let retained_len = retained.samples.len() as u64;
        assert!(
            summary.sample_count.abs_diff(retained_len) <= 1,
            "streamed {} vs retained {retained_len}",
            summary.sample_count
        );
    }

    /// A recording observer: proves the seam delivers what the session
    /// observed, without a socket in the way.
    #[derive(Debug, Default)]
    struct RecordingObserver {
        samples: Mutex<Vec<RawSample>>,
        events: Mutex<Vec<SessionEvent>>,
        gaps: Mutex<Vec<SamplingGap>>,
        schedulers: Mutex<Vec<(u64, u64)>>,
        finals: Mutex<Vec<String>>,
    }

    impl RecordingObserver {
        fn sample_ticks(&self) -> Vec<u64> {
            self.samples
                .lock()
                .expect("observer lock")
                .iter()
                .map(|sample| sample.tick)
                .collect()
        }
    }

    impl crate::broadcaster::SessionObserver for RecordingObserver {
        fn on_sample(&self, sample: &RawSample) {
            self.samples.lock().expect("observer lock").push(*sample);
        }

        fn on_event(&self, event: &SessionEvent) {
            self.events
                .lock()
                .expect("observer lock")
                .push(event.clone());
        }

        fn on_gap(&self, gap: SamplingGap) {
            self.gaps.lock().expect("observer lock").push(gap);
        }

        fn on_scheduler(&self, snapshot: &ryuk_core::live::SchedulerSnapshot) {
            self.schedulers
                .lock()
                .expect("observer lock")
                .push((snapshot.wakeups, snapshot.paired));
        }

        fn on_finalize(&self, report: &ryuk_core::live::FinalReport) {
            self.finals
                .lock()
                .expect("observer lock")
                .push(report.outcome.clone());
        }
    }

    /// A live observer sees every observation the session took, in order,
    /// *while it runs* — not a summary at the end. This is the property the
    /// live feed exists for, so it is asserted directly.
    #[test]
    fn observer_sees_samples_while_the_run_is_in_progress() {
        let observer = Arc::new(RecordingObserver::default());
        let summary = Session::attach(
            std::process::id() as i32,
            full_plan(),
            Duration::from_millis(25),
            Duration::from_millis(200),
        )
        .expect("attach to self")
        .with_observer(Arc::clone(&observer) as Arc<dyn crate::broadcaster::SessionObserver>)
        .run_with_sink(&mut Vec::new())
        .expect("observed run");

        let ticks = observer.sample_ticks();
        assert_eq!(ticks.len() as u64, summary.sample_count);
        assert!(ticks.len() >= 2, "expected several ticks, got {ticks:?}");
        for pair in ticks.windows(2) {
            assert_eq!(pair[1], pair[0] + 1, "observations must stay ordered");
        }
    }

    /// The default observer publishes nothing, so an unwatched run does no
    /// observer work at all.
    #[test]
    fn no_observer_means_no_publishing() {
        let summary = Session::attach(
            std::process::id() as i32,
            full_plan(),
            Duration::from_millis(25),
            Duration::from_millis(100),
        )
        .expect("attach to self")
        .run_with_sink(&mut Vec::new())
        .expect("unwatched run");
        assert!(summary.sample_count > 0);
    }

    /// Scheduler progress reaches the observer as counters move, and
    /// percentiles stay absent until something has actually paired.
    #[test]
    fn scheduler_progress_is_published_with_absent_percentiles() {
        let observer = Arc::new(RecordingObserver::default());
        let mut staged = ryuk_collect::SyntheticSchedulerSource::new();
        staged.stage([
            SchedulerEvent::WakeupObserved {
                tid: 1,
                at: MonotonicTimestamp::from_nanos(1_000),
            },
            SchedulerEvent::SwitchIn {
                tid: 1,
                at: MonotonicTimestamp::from_nanos(9_000),
            },
        ]);
        Session::attach(
            std::process::id() as i32,
            full_plan(),
            Duration::from_millis(25),
            Duration::from_millis(150),
        )
        .expect("attach to self")
        .with_scheduler_source(Box::new(staged))
        .with_observer(Arc::clone(&observer) as Arc<dyn crate::broadcaster::SessionObserver>)
        .run_with_sink(&mut Vec::new())
        .expect("observed run");

        let published = observer.schedulers.lock().expect("observer lock").clone();
        assert!(
            !published.is_empty(),
            "scheduler progress must be published"
        );
        assert!(published.iter().any(|(wakeups, _)| *wakeups > 0));
    }

    /// Lifecycle events describe themselves for report lines.
    #[test]
    fn events_describe_themselves() {
        let event = SessionEvent::CommChanged {
            tick: 3,
            before: "sh".to_string(),
            after: "sleep".to_string(),
        };
        let text = event.describe();
        assert!(text.contains('3'), "{text}");
        assert!(text.contains("sh"), "{text}");
        assert!(text.contains("sleep"), "{text}");

        let suspend = SessionEvent::SuspendSuspected {
            tick: 9,
            duration: Duration::from_secs(90),
        };
        let text = suspend.describe();
        assert!(text.contains('9'), "{text}");
        assert!(text.contains("90"), "{text}");
        assert!(text.contains("possible"), "{text}");
    }

    /// Minimal observation for pipeline unit tests: only the tick
    /// matters here; every counter reads "not collected".
    fn bare_sample(tick: u64) -> RawSample {
        use ryuk_core::time::MonotonicTimestamp;
        RawSample {
            timestamp: MonotonicTimestamp::from_nanos(tick),
            tick,
            cpu_ticks: None,
            rss_bytes: None,
            pss_bytes: None,
            voluntary_ctxsw: None,
            nonvoluntary_ctxsw: None,
            io_read_bytes: None,
            io_write_bytes: None,
            io_rchar_bytes: None,
            io_wchar_bytes: None,
        }
    }

    /// The pipeline drops the *oldest* staged sample when full and counts
    /// it: capacity 2 holding ticks 0,1 keeps 1,2 after pushing tick 2,
    /// and `loss` reports exactly one drop.
    #[test]
    fn pipeline_drops_oldest_and_counts() {
        let pipeline = Pipeline::new(2);
        pipeline.push(bare_sample(0));
        pipeline.push(bare_sample(1));
        pipeline.push(bare_sample(2));
        assert_eq!(pipeline.pop().map(|s| s.tick), Some(1));
        assert_eq!(pipeline.pop().map(|s| s.tick), Some(2));
        // Closing an empty queue lets `pop` observe `closed && empty`
        // and return instead of blocking forever.
        pipeline.close();
        assert_eq!(pipeline.pop(), None);
        assert_eq!(pipeline.loss().dropped_samples, 1);
    }

    /// A closed, empty pipeline never blocks the consumer: `pop` returns
    /// `None` immediately. (A hang here would hang the test binary, so
    /// this doubles as the shutdown-path regression test.)
    #[test]
    fn closed_empty_pipeline_returns_none() {
        let pipeline = Pipeline::new(4);
        pipeline.close();
        assert_eq!(pipeline.pop(), None);
        assert!(pipeline.loss().is_empty());
    }

    /// Zero capacity is clamped to one: the constructor stays total and
    /// the buffer still stages a single sample.
    #[test]
    fn pipeline_capacity_clamps_to_one() {
        let session = Session::attach(
            std::process::id() as i32,
            full_plan(),
            Duration::from_millis(50),
            Duration::from_millis(10),
        )
        .expect("attach to self")
        .with_pipeline_capacity(0);
        assert_eq!(session.pipeline_capacity, 1);
    }

    /// Backpressure end to end: a sink slower than the sampler forces
    /// drops, every produced sample is either delivered or counted, and
    /// the run still finalizes normally. Margins are wide on purpose —
    /// 5 ms production vs 20 ms consumption over 300 ms can only end one
    /// way — so this is not timing-flaky in practice.
    #[test]
    fn backpressure_counts_loss_end_to_end() {
        struct SlowSink {
            count: u64,
        }
        impl ObservationSink for SlowSink {
            fn push(&mut self, _sample: RawSample) {
                std::thread::sleep(Duration::from_millis(20));
                self.count += 1;
            }
        }

        let pid = std::process::id() as i32;
        let mut sink = SlowSink { count: 0 };
        let summary = Session::attach(
            pid,
            full_plan(),
            Duration::from_millis(5),
            Duration::from_millis(300),
        )
        .expect("attach to self")
        .with_pipeline_capacity(2)
        .run_with_sink(&mut sink)
        .expect("pressured run");
        assert_eq!(summary.outcome, SessionOutcome::DurationElapsed);
        assert!(
            summary.loss.dropped_samples > 0,
            "a 4× slower sink must force drops"
        );
        assert_eq!(
            summary.sample_count,
            sink.count + summary.loss.dropped_samples,
            "produced = delivered + dropped, never stranded"
        );
    }

    /// Suspend-decision semantics: a boottime/monotonic skew past the
    /// threshold is a suspected suspend; ordinary jitter is not; a zero
    /// boottime reading (failed clock) is unknown, never a suspend.
    #[test]
    fn suspend_decision_threshold() {
        let mono = Duration::from_secs(1);
        let skew = SUSPEND_THRESHOLD + Duration::from_secs(1);
        let boot_before = 1_000u64;
        let boot_after = boot_before + (mono + skew).as_nanos() as u64;
        let event = detect_suspend(4, mono, boot_before, boot_after)
            .expect("past-threshold skew is a suspected suspend");
        match event {
            SessionEvent::SuspendSuspected { tick, duration } => {
                assert_eq!(tick, 4);
                assert!(duration >= SUSPEND_THRESHOLD);
            }
            other => panic!("expected SuspendSuspected, got {other:?}"),
        }
        assert_eq!(
            detect_suspend(4, Duration::from_secs(1), 1_000, 2_000_000_000),
            None,
            "a ~1s skew is jitter, not a suspend"
        );
        assert_eq!(
            detect_suspend(4, Duration::ZERO, 0, 100_000_000_000),
            None,
            "a failed boottime read is unknown, not a suspend"
        );
        assert_eq!(
            detect_suspend(4, Duration::ZERO, 100_000_000_000, 0),
            None,
            "a failed boottime read is unknown, not a suspend"
        );
    }

    /// Attach opens a pidfd exit hint where the kernel supports it.
    /// Kernels without `pidfd_open` run the plain loop instead — `None`
    /// is a supported state, so the test notes and passes either way.
    #[test]
    fn attach_opens_pidfd_where_supported() {
        let session = Session::attach(
            std::process::id() as i32,
            full_plan(),
            Duration::from_millis(50),
            Duration::from_millis(10),
        )
        .expect("attach to self");
        if !session.has_pidfd() {
            eprintln!("pidfd_open unavailable on this kernel; skipping");
        }
    }

    /// A drain-counting source: proves the plan gates the work. The
    /// counter is shared (`Rc`), so the test reads it back after the
    /// session consumed the boxed source.
    #[derive(Debug, Clone, Default)]
    struct CountingSource {
        drains: std::rc::Rc<std::cell::Cell<u64>>,
    }

    impl SchedulerSource for CountingSource {
        fn drain_events(&mut self, _budget: usize) -> Vec<SchedulerEvent> {
            self.drains.set(self.drains.get() + 1);
            Vec::new()
        }

        fn lost_events(&self) -> u64 {
            0
        }
    }

    /// Reconciliation must be driven by cadence, while drains may also be
    /// driven by event readiness. The counts prove the two are separate.
    #[derive(Debug, Clone, Default)]
    struct ReconcileSource {
        reconciles: std::rc::Rc<std::cell::Cell<u64>>,
        drains: std::rc::Rc<std::cell::Cell<u64>>,
    }

    impl SchedulerSource for ReconcileSource {
        fn reconcile(&mut self) {
            self.reconciles.set(self.reconciles.get() + 1);
        }

        fn drain_events(&mut self, _budget: usize) -> Vec<SchedulerEvent> {
            self.drains.set(self.drains.get() + 1);
            Vec::new()
        }

        fn lost_events(&self) -> u64 {
            0
        }
    }

    fn run_self_with(plan: ObservationPlan, source: Box<dyn SchedulerSource>) -> SessionSummary {
        Session::attach(
            std::process::id() as i32,
            plan,
            Duration::from_millis(50),
            Duration::from_millis(150),
        )
        .expect("attach to self")
        .with_scheduler_source(source)
        .run_with_sink(&mut Vec::new())
        .expect("sink run")
    }

    #[test]
    fn thread_reconciliation_follows_the_tick_not_every_drain() {
        let source = ReconcileSource::default();
        let counts = source.clone();
        let _ = run_self_with(full_plan(), Box::new(source));
        assert!(counts.reconciles.get() > 0, "no tick ever reconciled");
        assert!(
            counts.drains.get() >= counts.reconciles.get(),
            "drains {} should not be fewer than ticks {}",
            counts.drains.get(),
            counts.reconciles.get()
        );
    }

    /// Staged synthetic events stream through the per-tick drain into
    /// paired delays: wakeups counted, delays measured, nothing
    /// unpaired, nothing lost.
    #[test]
    fn synthetic_events_pair_into_delays() {
        use ryuk_collect::SyntheticSchedulerSource;

        let mut staged = SyntheticSchedulerSource::new();
        staged.stage([
            SchedulerEvent::WakeupObserved {
                tid: 1,
                at: MonotonicTimestamp::from_nanos(1_000),
            },
            SchedulerEvent::SwitchIn {
                tid: 1,
                at: MonotonicTimestamp::from_nanos(2_500),
            },
            SchedulerEvent::WakeupObserved {
                tid: 2,
                at: MonotonicTimestamp::from_nanos(3_000),
            },
            SchedulerEvent::SwitchIn {
                tid: 2,
                at: MonotonicTimestamp::from_nanos(3_100),
            },
        ]);
        let summary = run_self_with(full_plan(), Box::new(staged));
        assert_eq!(summary.scheduler_wakeups, 2);
        assert_eq!(summary.scheduler_delays.len(), 2);
        assert_eq!(
            summary.scheduler_delays[0].delay(),
            Duration::from_nanos(1_500)
        );
        assert_eq!(
            summary.scheduler_delays[1].delay(),
            Duration::from_nanos(100)
        );
        assert_eq!(summary.scheduler_unpaired, 0);
        assert!(summary.loss.is_empty());
    }

    /// A wakeup with no answering switch-in is counted at finalize,
    /// never silently dropped.
    #[test]
    fn unanswered_wakeups_count_at_finalize() {
        use ryuk_collect::SyntheticSchedulerSource;

        let mut staged = SyntheticSchedulerSource::new();
        staged.stage([SchedulerEvent::WakeupObserved {
            tid: 9,
            at: MonotonicTimestamp::from_nanos(7_000),
        }]);
        let summary = run_self_with(full_plan(), Box::new(staged));
        assert_eq!(summary.scheduler_wakeups, 1);
        assert!(summary.scheduler_delays.is_empty());
        assert_eq!(summary.scheduler_unpaired, 1);
    }

    /// Source-side loss lands in its own counter: exact wakeup totals
    /// are unknown after loss, and the accounting says so instead of
    /// folding the loss into the delivered stream.
    #[test]
    fn scheduler_loss_is_counted_not_folded() {
        use ryuk_collect::SyntheticSchedulerSource;

        let mut staged = SyntheticSchedulerSource::new();
        staged.note_loss(4);
        staged.stage([SchedulerEvent::WakeupObserved {
            tid: 1,
            at: MonotonicTimestamp::from_nanos(1_000),
        }]);
        let summary = run_self_with(full_plan(), Box::new(staged));
        assert_eq!(summary.loss.lost_scheduler_events, 4);
        assert!(!summary.loss.is_empty());
        // The delivered wakeup is unaffected by the loss count.
        assert_eq!(summary.scheduler_wakeups, 1);
    }

    /// The plan is the cost switch: with the scheduler watcher off, an
    /// attached source is never drained — no work, no pairing, no loss
    /// attribution.
    #[test]
    fn scheduler_plan_off_leaves_the_source_untouched() {
        let source = CountingSource::default();
        let plan = ObservationPlan {
            scheduler: false,
            ..ObservationPlan::all()
        };
        let summary = run_self_with(plan, Box::new(source.clone()));
        assert_eq!(source.drains.get(), 0, "plan off must drain nothing");
        assert_eq!(summary.scheduler_wakeups, 0);
        assert!(summary.scheduler_delays.is_empty());
        assert_eq!(summary.scheduler_unpaired, 0);
        assert!(summary.loss.is_empty());
    }

    /// With the watcher on, the source is drained every tick plus once
    /// at finalize — several drains for a multi-tick run.
    #[test]
    fn scheduler_plan_on_drains_every_tick() {
        let source = CountingSource::default();
        let summary = run_self_with(full_plan(), Box::new(source.clone()));
        assert!(
            source.drains.get() >= 2,
            "expected per-tick drains, got {}",
            source.drains.get()
        );
        assert!(summary.loss.is_empty());
        assert_eq!(summary.scheduler_wakeups, 0);
    }
}
