//! Collection plans: which metrics get collected, and how often.
//!
//! A plan turns configuration into *work* (PLAN.md §4, task 0.4;
//! AGENTS.md §3.3): disabling a metric must skip its procfs reads, not
//! merely hide its report line. The per-metric cost model it encodes:
//!
//! ```text
//! stat (/proc/<pid>/stat)   always read — the (pid, start_time)
//!                           identity anchor. CPU + RSS ride along
//!                           for free once it is parsed.
//! status                    read only when context switches are on.
//! io (/proc/<pid>/io)       read only for I/O, on its own cadence —
//!                           a small extra file, gated like PSS.
//! smaps_rollup              read only for PSS, on its own cadence —
//!                           by far the most expensive read.
//! ```
//!
//! CPU, RSS, and context switches ride every tick once their source file
//! is open: their cadence *is* the base interval, because the identity
//! anchor (`stat`) and the cheap `status` parse leave nothing to save by
//! skipping individual ticks. The genuinely per-read cadences are PSS
//! and I/O, each independently controllable (PLAN.md §5.4).
//!
//! Pure data + pure decisions: no I/O here. The collector interprets
//! the plan each tick; observations for skipped metrics are `None`
//! ("not collected"), never zero (AGENTS.md §3.5).

use serde::{Deserialize, Serialize};

use crate::sample::MetricKind;

/// Watcher names the CLI accepts in `watchers`, shared so settings,
/// validation, and the plan cannot spell them differently.
pub const WATCHER_CPU: &str = "cpu";
/// Memory watcher name (`rss` every tick, `pss` per cadence).
pub const WATCHER_MEMORY: &str = "memory";
/// Context-switch watcher name (honest proxy vocabulary, PLAN.md §4 task 0.3).
pub const WATCHER_CONTEXT_SWITCHES: &str = "context-switches";
/// I/O watcher name (storage-layer bytes from `/proc/<pid>/io`).
pub const WATCHER_IO: &str = "io";
/// Scheduler watcher name (wakeup/switch-in events + wakeup delays).
///
/// Opt-in and cost-gated like every watcher: enabling it arms the event
/// source (an eBPF attach in the full backend), so it is absent from the
/// default watcher set. Without an attached source the data is absent,
/// never zeroed.
pub const WATCHER_SCHEDULER: &str = "scheduler";

/// Which metrics to collect, and how often to pay for the expensive ones.
///
/// Built from `Settings` (`watchers` + per-metric cadences) at the CLI
/// edge; interpreted per tick by the collector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationPlan {
    /// Collect CPU counters (`utime + stime` lifetime totals).
    pub cpu: bool,
    /// Collect memory gauges (RSS every tick; PSS per
    /// [`wants_pss`][Self::wants_pss]).
    pub memory: bool,
    /// Collect context-switch counters (requires the `status` read).
    pub context_switches: bool,
    /// Collect storage-layer I/O counters (per [`wants_io`][Self::wants_io]).
    pub io: bool,
    /// Want scheduler/wakeup events. Arms the event source when one is
    /// attached; without a source the scheduler data is absent.
    pub scheduler: bool,
    /// Collect PSS on ticks where `tick % pss_every_n_ticks == 0`.
    /// `0` disables PSS collection entirely. Ignored unless `memory`.
    ///
    /// Tick 0 always satisfies the cadence, so a run's first
    /// observation carries PSS whenever PSS is enabled at all.
    pub pss_every_n_ticks: u64,
    /// Collect I/O on ticks where `tick % io_every_n_ticks == 0`.
    /// `0` disables I/O collection entirely. Ignored unless `io`.
    /// Tick 0 always satisfies the cadence, like PSS.
    pub io_every_n_ticks: u64,
}

impl ObservationPlan {
    /// Everything, every tick — the pre-plan behavior, kept as the
    /// default behind `ProcfsWatcher::sample`.
    pub fn all() -> Self {
        Self {
            cpu: true,
            memory: true,
            context_switches: true,
            io: true,
            scheduler: true,
            pss_every_n_ticks: 1,
            io_every_n_ticks: 1,
        }
    }

    /// Build a plan from CLI-level settings: enabled watcher names plus
    /// the expensive-read cadences. Unknown names are ignored here (the
    /// CLI rejects them before a plan is ever built); an empty selection
    /// collects nothing but the identity check.
    pub fn from_watchers(
        watchers: &[String],
        pss_every_n_ticks: u64,
        io_every_n_ticks: u64,
    ) -> Self {
        let has = |name: &str| watchers.iter().any(|w| w == name);
        Self {
            cpu: has(WATCHER_CPU),
            memory: has(WATCHER_MEMORY),
            context_switches: has(WATCHER_CONTEXT_SWITCHES),
            io: has(WATCHER_IO),
            scheduler: has(WATCHER_SCHEDULER),
            pss_every_n_ticks,
            io_every_n_ticks,
        }
    }

    /// Whether `kind` is collected at all under this plan.
    pub fn enables(&self, kind: MetricKind) -> bool {
        match kind {
            MetricKind::Cpu => self.cpu,
            MetricKind::Memory => self.memory,
            MetricKind::ContextSwitches => self.context_switches,
            MetricKind::Io => self.io,
            MetricKind::Scheduler => self.scheduler,
        }
    }

    /// Whether the expensive PSS read runs on `tick`.
    ///
    /// Total even for `pss_every_n_ticks = 0` (the `> 0` guard
    /// short-circuits before the modulo — `tick % 0` would panic).
    pub fn wants_pss(&self, tick: u64) -> bool {
        self.memory && self.pss_every_n_ticks > 0 && tick.is_multiple_of(self.pss_every_n_ticks)
    }

    /// Whether the `/proc/<pid>/io` read runs on `tick`.
    /// Same tick-0 and zero-disables semantics as [`wants_pss`][Self::wants_pss].
    pub fn wants_io(&self, tick: u64) -> bool {
        self.io && self.io_every_n_ticks > 0 && tick.is_multiple_of(self.io_every_n_ticks)
    }
}

/// A named capture profile, resolved to values the collector actually reads.
///
/// Every field maps to a real switch in [`ObservationPlan`]: watcher names
/// are the ones [`WATCHER_CPU`] and friends define, and the cadences gate
/// the expensive `smaps_rollup` / `/proc/<pid>/io` reads. A profile is not
/// a display preset — it changes work (AGENTS.md §3.3).
///
/// Lives here rather than inside one CLI subcommand because `watch`, `run`,
/// and `attach` all consume it, and because "what does `balanced` collect?"
/// is a question about the profiler, not about argument parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureProfile {
    /// Sampling interval in milliseconds.
    pub interval_ms: u64,
    /// Valid watcher names.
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

impl CaptureProfile {
    /// Resolve a profile name.
    ///
    /// Pure, so the mapping is testable without settings. Unknown names are
    /// a loud error rather than a silent fall back to defaults.
    pub fn parse(name: &str) -> Result<Self, String> {
        const CPU: &str = WATCHER_CPU;
        const MEMORY: &str = WATCHER_MEMORY;
        const CTXSW: &str = WATCHER_CONTEXT_SWITCHES;
        const IO: &str = WATCHER_IO;
        const SCHEDULER: &str = WATCHER_SCHEDULER;

        let spec = match name {
            "light" => Self {
                interval_ms: 1_000,
                watchers: &[CPU, MEMORY],
                pss_every_n_ticks: 0,
                io_every_n_ticks: 0,
                detect_anomalies: false,
                adaptive: false,
            },
            "balanced" => Self {
                interval_ms: 250,
                watchers: &[CPU, MEMORY, CTXSW, IO],
                pss_every_n_ticks: 10,
                io_every_n_ticks: 5,
                detect_anomalies: false,
                adaptive: false,
            },
            "scheduler" => Self {
                interval_ms: 250,
                watchers: &[CPU, MEMORY, CTXSW, IO, SCHEDULER],
                pss_every_n_ticks: 10,
                io_every_n_ticks: 5,
                detect_anomalies: false,
                adaptive: false,
            },
            "evidence" => Self {
                interval_ms: 100,
                watchers: &[CPU, MEMORY, CTXSW, IO, SCHEDULER],
                pss_every_n_ticks: 10,
                io_every_n_ticks: 2,
                detect_anomalies: true,
                adaptive: true,
            },
            "forensic" => Self {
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_enables_everything_every_tick() {
        let plan = ObservationPlan::all();
        for kind in [
            MetricKind::Cpu,
            MetricKind::Memory,
            MetricKind::ContextSwitches,
            MetricKind::Io,
            MetricKind::Scheduler,
        ] {
            assert!(plan.enables(kind));
        }
        for tick in [0, 1, 2, 100] {
            assert!(plan.wants_pss(tick), "tick {tick} should collect PSS");
            assert!(plan.wants_io(tick), "tick {tick} should collect I/O");
        }
    }

    #[test]
    fn pss_cadence_collects_every_nth_tick() {
        let plan = ObservationPlan {
            pss_every_n_ticks: 5,
            ..ObservationPlan::all()
        };
        for tick in [0, 5, 10] {
            assert!(plan.wants_pss(tick), "tick {tick} should collect PSS");
        }
        for tick in [1, 2, 4, 6, 9, 11] {
            assert!(!plan.wants_pss(tick), "tick {tick} should skip PSS");
        }
    }

    #[test]
    fn pss_zero_disables_entirely_without_panicking() {
        let plan = ObservationPlan {
            pss_every_n_ticks: 0,
            ..ObservationPlan::all()
        };
        // Tick 0 is the dangerous case: `0 % 0` would panic without
        // the guard in `wants_pss`.
        for tick in [0, 1, 5] {
            assert!(!plan.wants_pss(tick));
        }
    }

    #[test]
    fn memory_off_disables_pss_regardless_of_cadence() {
        let plan = ObservationPlan {
            memory: false,
            ..ObservationPlan::all()
        };
        assert!(!plan.wants_pss(0));
    }

    /// Profiles are data about work, and the edge that consumes them no
    /// longer owns the numbers. Verify the two ends of the range and the
    /// loud failure for a typo.
    #[test]
    fn capture_profiles_are_resolved_centrally() {
        let light = CaptureProfile::parse("light").expect("light");
        assert_eq!(light.interval_ms, 1_000);
        assert_eq!(light.pss_every_n_ticks, 0);
        assert_eq!(light.io_every_n_ticks, 0);
        assert!(!light.detect_anomalies);

        let forensic = CaptureProfile::parse("forensic").expect("forensic");
        assert_eq!(
            forensic.watchers,
            &[
                WATCHER_CPU,
                WATCHER_MEMORY,
                WATCHER_CONTEXT_SWITCHES,
                WATCHER_IO,
                WATCHER_SCHEDULER,
            ]
        );
        assert!(forensic.detect_anomalies);
        assert!(forensic.adaptive);

        assert!(CaptureProfile::parse("frobnicate").is_err());
    }

    #[test]
    fn from_watchers_selects_metrics() {
        let plan = ObservationPlan::from_watchers(&["cpu".to_string()], 10, 5);
        assert!(plan.enables(MetricKind::Cpu));
        assert!(!plan.enables(MetricKind::Memory));
        assert!(!plan.enables(MetricKind::ContextSwitches));
        assert!(!plan.enables(MetricKind::Io));
        assert!(!plan.enables(MetricKind::Scheduler));
        assert_eq!(plan.pss_every_n_ticks, 10);
        assert_eq!(plan.io_every_n_ticks, 5);
        // Unknown names select nothing rather than panicking.
        let plan = ObservationPlan::from_watchers(&["frobnicate".to_string()], 1, 1);
        assert!(!plan.enables(MetricKind::Cpu));
        assert!(!plan.enables(MetricKind::Memory));
        assert!(!plan.enables(MetricKind::ContextSwitches));
        assert!(!plan.enables(MetricKind::Io));
        assert!(!plan.enables(MetricKind::Scheduler));
    }

    /// The scheduler watcher is opt-in like the rest: named, it arms
    /// the plan; unnamed, the plan stays dark — cost follows
    /// configuration before any source is attached.
    #[test]
    fn from_watchers_selects_scheduler_by_name() {
        let plan = ObservationPlan::from_watchers(&["scheduler".to_string()], 10, 5);
        assert!(plan.enables(MetricKind::Scheduler));
        assert!(!plan.enables(MetricKind::Cpu));
    }

    #[test]
    fn enables_reports_each_metric() {
        let plan = ObservationPlan {
            cpu: false,
            memory: true,
            context_switches: false,
            io: true,
            scheduler: true,
            pss_every_n_ticks: 1,
            io_every_n_ticks: 1,
        };
        assert!(!plan.enables(MetricKind::Cpu));
        assert!(plan.enables(MetricKind::Memory));
        assert!(!plan.enables(MetricKind::ContextSwitches));
        assert!(plan.enables(MetricKind::Io));
        assert!(plan.enables(MetricKind::Scheduler));
    }

    /// I/O cadence mirrors PSS: tick 0 collects, every Nth tick after
    /// that, and `0` disables entirely without panicking on `tick % 0`.
    /// `io = false` disables regardless of cadence.
    #[test]
    fn io_cadence_collects_every_nth_tick() {
        let plan = ObservationPlan {
            io_every_n_ticks: 5,
            ..ObservationPlan::all()
        };
        for tick in [0, 5, 10] {
            assert!(plan.wants_io(tick), "tick {tick} should collect I/O");
        }
        for tick in [1, 2, 4, 6, 9, 11] {
            assert!(!plan.wants_io(tick), "tick {tick} should skip I/O");
        }

        let off = ObservationPlan {
            io_every_n_ticks: 0,
            ..ObservationPlan::all()
        };
        for tick in [0, 1, 5] {
            assert!(!off.wants_io(tick));
        }

        let disabled = ObservationPlan {
            io: false,
            ..ObservationPlan::all()
        };
        assert!(!disabled.wants_io(0));
    }
}
