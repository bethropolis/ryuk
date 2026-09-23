//! The observation session: attach, sample on absolute deadlines, finalize.
//!
//! The long-lived runtime half of `watch` (PLAN.md §4, task 0.5). The
//! CLI command owns argument parsing and the final report; *this* type
//! owns the attach → sample → finalize lifecycle, including the
//! absolute-deadline loop and lifecycle handling, so it can be driven
//! by tests without a subprocess.
//!
//! Deliberately still dependency-light: no channels, no threads, no
//! storage here. Bounded ingest and persistence arrive in later phases;
//! this session hands the finished observation run back to its caller.

use std::time::{Duration, Instant};

use ryuk_core::plan::ObservationPlan;
use ryuk_core::sample::RawSample;

use crate::{CollectError, ProcfsWatcher};

/// How an observation run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionOutcome {
    /// The requested duration elapsed with the target still alive.
    DurationElapsed,
    /// The target exited mid-run, after the given sample count.
    TargetExited { samples: u64 },
    /// The PID came back as a different process (kernel PID reuse).
    IdentityChanged { samples: u64 },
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
    duration: Duration,
}

impl Session {
    /// Attach to `pid` and prepare a session under `plan`.
    ///
    /// A missing PID at attach is [`CollectError::NoSuchProcess`] —
    /// the caller decides whether that is a usage error or a retry.
    pub fn attach(
        pid: i32,
        plan: ObservationPlan,
        interval: Duration,
        duration: Duration,
    ) -> Result<Self, CollectError> {
        let watcher = ProcfsWatcher::attach(pid)?;
        Ok(Self {
            watcher,
            plan,
            interval,
            duration,
        })
    }

    /// PID under observation.
    pub fn pid(&self) -> i32 {
        self.watcher.pid()
    }

    /// Kernel start-time identity of the observed process.
    pub fn start_time(&self) -> u64 {
        self.watcher.start_time()
    }

    /// Run until the duration elapses, the target exits, or the PID is
    /// reused. Absolute deadlines (`next_deadline += interval`), never
    /// `sleep(interval)` per iteration, so wake-up jitter cannot
    /// accumulate into drift over a long run.
    pub fn run(self) -> Result<SessionRun, CollectError> {
        let started = Instant::now();
        let end = started + self.duration;
        let mut next_deadline = started;
        let mut samples: Vec<RawSample> = Vec::new();
        let mut last_sample_at = started;

        let outcome = loop {
            // The sample *is* the liveness check: a dead target
            // surfaces as NoSuchProcess here, a recycled PID as
            // ProcessIdentityChanged — on every tick, not just attach.
            match self.watcher.sample_with_plan(&self.plan) {
                Ok(sample) => {
                    samples.push(sample);
                    last_sample_at = Instant::now();
                }
                Err(CollectError::NoSuchProcess(_)) => {
                    break SessionOutcome::TargetExited {
                        samples: samples.len() as u64,
                    };
                }
                Err(CollectError::ProcessIdentityChanged(_)) => {
                    break SessionOutcome::IdentityChanged {
                        samples: samples.len() as u64,
                    };
                }
                Err(error) => return Err(error),
            }

            next_deadline += self.interval;
            if Instant::now() >= end {
                break SessionOutcome::DurationElapsed;
            }
            // Wake at the earlier of the next tick and the end of run.
            let wake = next_deadline.min(end);
            let now = Instant::now();
            if wake > now {
                std::thread::sleep(wake - now);
            }
        };

        Ok(SessionRun {
            samples,
            outcome,
            elapsed: last_sample_at.saturating_duration_since(started),
            start_time: self.watcher.start_time(),
        })
    }
}

#[cfg(test)]
mod tests {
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

    /// Attaching to a PID that cannot exist is NoSuchProcess, not a panic.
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
}
