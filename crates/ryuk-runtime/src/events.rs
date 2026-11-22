//! Lifecycle facts and completion shapes for an observation run.

use std::time::Duration;

use ryuk_core::sample::RawSample;
use ryuk_core::scheduler::{SchedulerCoverage, WakeupDelay};
use ryuk_core::time::MonotonicTimestamp;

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
pub(crate) const ANOMALY_EVENT_COOLDOWN_TICKS: u64 = 10;

/// Turn the detector's metric into short, stable vocabulary for reports.
pub(crate) fn anomaly_metric_name(metric: &ryuk_analysis::anomaly::AnomalyMetric) -> &'static str {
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
pub(crate) fn anomaly_description(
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
