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
//! smaps_rollup              read only for PSS, on its own cadence —
//!                           by far the most expensive read.
//! ```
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

/// Which metrics to collect, and how often to pay for the expensive ones.
///
/// Built from `Settings` (`watchers` + `pss_every_n_ticks`) at the CLI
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
    /// Collect PSS on ticks where `tick % pss_every_n_ticks == 0`.
    /// `0` disables PSS collection entirely. Ignored unless `memory`.
    ///
    /// Tick 0 always satisfies the cadence, so a run's first
    /// observation carries PSS whenever PSS is enabled at all.
    pub pss_every_n_ticks: u64,
}

impl ObservationPlan {
    /// Everything, every tick — the pre-plan behavior, kept as the
    /// default behind `ProcfsWatcher::sample`.
    pub fn all() -> Self {
        Self {
            cpu: true,
            memory: true,
            context_switches: true,
            pss_every_n_ticks: 1,
        }
    }

    /// Build a plan from CLI-level settings: enabled watcher names plus
    /// the PSS cadence. Unknown names are ignored here (the CLI rejects
    /// them before a plan is ever built); an empty selection collects
    /// nothing but the identity check.
    pub fn from_watchers(watchers: &[String], pss_every_n_ticks: u64) -> Self {
        let has = |name: &str| watchers.iter().any(|w| w == name);
        Self {
            cpu: has(WATCHER_CPU),
            memory: has(WATCHER_MEMORY),
            context_switches: has(WATCHER_CONTEXT_SWITCHES),
            pss_every_n_ticks,
        }
    }

    /// Whether `kind` is collected at all under this plan.
    pub fn enables(&self, kind: MetricKind) -> bool {
        match kind {
            MetricKind::Cpu => self.cpu,
            MetricKind::Memory => self.memory,
            MetricKind::ContextSwitches => self.context_switches,
        }
    }

    /// Whether the expensive PSS read runs on `tick`.
    ///
    /// Total even for `pss_every_n_ticks = 0` (the `> 0` guard
    /// short-circuits before the modulo — `tick % 0` would panic).
    pub fn wants_pss(&self, tick: u64) -> bool {
        self.memory && self.pss_every_n_ticks > 0 && tick.is_multiple_of(self.pss_every_n_ticks)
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
        ] {
            assert!(plan.enables(kind));
        }
        for tick in [0, 1, 2, 100] {
            assert!(plan.wants_pss(tick), "tick {tick} should collect PSS");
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

    #[test]
    fn from_watchers_selects_metrics() {
        let plan = ObservationPlan::from_watchers(&["cpu".to_string()], 10);
        assert!(plan.enables(MetricKind::Cpu));
        assert!(!plan.enables(MetricKind::Memory));
        assert!(!plan.enables(MetricKind::ContextSwitches));
        assert_eq!(plan.pss_every_n_ticks, 10);
        // Unknown names select nothing rather than panicking.
        let plan = ObservationPlan::from_watchers(&["frobnicate".to_string()], 1);
        assert!(!plan.enables(MetricKind::Cpu));
        assert!(!plan.enables(MetricKind::Memory));
        assert!(!plan.enables(MetricKind::ContextSwitches));
    }

    #[test]
    fn enables_reports_each_metric() {
        let plan = ObservationPlan {
            cpu: false,
            memory: true,
            context_switches: false,
            pss_every_n_ticks: 1,
        };
        assert!(!plan.enables(MetricKind::Cpu));
        assert!(plan.enables(MetricKind::Memory));
        assert!(!plan.enables(MetricKind::ContextSwitches));
    }
}
