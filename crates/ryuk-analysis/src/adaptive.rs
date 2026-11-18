//! An explicit, bounded policy for changing cadence around anomalies.
//!
//! The point of adaptive capture is *not* to watch harder all the time.
//! It is to stay cheap while a workload is ordinary and pay for detail
//! only around a moment that earned it. Every bound here is explicit so
//! the cost can be reasoned about before a run starts (AGENTS.md §3.3,
//! §21; guide §19).
//!
//! This module is pure: it decides *what interval should be in force*,
//! never how to re-arm a timer. The runtime owns the timer and reports
//! each transition as an event, so a mixed-cadence run can explain
//! itself afterwards.

/// The cost envelope of adaptive capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AdaptivePolicy {
    /// Cadence, in milliseconds, while in dense mode. Must be smaller
    /// than the base interval to be a real escalation.
    pub dense_interval_ms: u64,
    /// How many dense ticks to run after the last anomaly. The window
    /// slides: another excursion extends the hold.
    pub dense_hold_ticks: u64,
    /// Hard cap on dense ticks in a whole run. Once spent, the run
    /// stays at its base cadence no matter what the detector says —
    /// a profiler must never turn into an always-on expensive tracer.
    pub max_dense_ticks: u64,
}

impl AdaptivePolicy {
    /// A conservative starting policy: ten dense ticks per excursion,
    /// at most a hundred in a run.
    ///
    /// A named choice, not a hidden default in the loop.
    pub fn balanced() -> Self {
        Self {
            dense_interval_ms: 100,
            dense_hold_ticks: 10,
            max_dense_ticks: 100,
        }
    }

    /// Whether the policy is usable. An unusable policy is refused by
    /// the caller, which leaves the base cadence in force.
    pub fn is_valid(&self, base_interval_ms: u64) -> bool {
        self.dense_interval_ms > 0
            && self.dense_interval_ms < base_interval_ms
            && self.dense_hold_ticks > 0
            && self.max_dense_ticks > 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Base,
    Dense { remaining: u64 },
}

/// State machine turning anomalies and ticks into a cadence.
#[derive(Debug, Clone)]
pub struct AdaptiveDriver {
    policy: AdaptivePolicy,
    base_interval_ms: u64,
    mode: Mode,
    dense_ticks_used: u64,
}

impl AdaptiveDriver {
    pub fn new(policy: AdaptivePolicy, base_interval_ms: u64) -> Self {
        Self {
            policy,
            base_interval_ms,
            mode: Mode::Base,
            dense_ticks_used: 0,
        }
    }

    /// The interval that should be in force right now, in milliseconds.
    pub fn interval_ms(&self) -> u64 {
        match self.mode {
            Mode::Base => self.base_interval_ms,
            Mode::Dense { .. } => self.policy.dense_interval_ms,
        }
    }

    /// Called when the detector emits a marker. Returns `true` when
    /// this transition changes the cadence, so the caller re-arms the
    /// timer and reports the change exactly once.
    pub fn on_anomaly(&mut self) -> bool {
        if self.dense_ticks_used >= self.policy.max_dense_ticks {
            return false;
        }
        let was_dense = matches!(self.mode, Mode::Dense { .. });
        self.mode = Mode::Dense {
            remaining: self.policy.dense_hold_ticks,
        };
        !was_dense
    }

    /// Called once per observed sample, after that sample has been
    /// handled. Returns `Some(interval_ms)` when the cadence changes.
    pub fn on_tick(&mut self) -> Option<u64> {
        let Mode::Dense { remaining } = self.mode else {
            return None;
        };
        self.dense_ticks_used = self.dense_ticks_used.saturating_add(1);
        // Both bounds end the hold: a short excursion, or the run-wide
        // cap. The cap is checked here as well as on entry so a fresh
        // marker cannot spend more than the budget in total.
        if remaining <= 1 || self.dense_ticks_used >= self.policy.max_dense_ticks {
            self.mode = Mode::Base;
            return Some(self.base_interval_ms);
        }
        self.mode = Mode::Dense {
            remaining: remaining - 1,
        };
        None
    }

    /// How many dense ticks the run has spent. Reported with the cadence
    /// so a reader can see the cost of adaptation.
    pub fn dense_ticks_used(&self) -> u64 {
        self.dense_ticks_used
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> AdaptivePolicy {
        AdaptivePolicy {
            dense_interval_ms: 50,
            dense_hold_ticks: 3,
            max_dense_ticks: 4,
        }
    }

    #[test]
    fn an_anomaly_escalates_once_and_a_hold_expires() {
        let mut driver = AdaptiveDriver::new(policy(), 250);
        assert_eq!(driver.interval_ms(), 250);
        assert!(driver.on_anomaly(), "base → dense is a transition");
        assert_eq!(driver.interval_ms(), 50);
        assert!(!driver.on_anomaly(), "already dense: no second transition");
        assert_eq!(driver.on_tick(), None);
        assert_eq!(driver.on_tick(), None);
        assert_eq!(driver.on_tick(), Some(250), "the third tick ends the hold");
        assert_eq!(driver.interval_ms(), 250);
    }

    #[test]
    fn a_new_anomaly_extends_the_hold() {
        let mut driver = AdaptiveDriver::new(policy(), 250);
        driver.on_anomaly();
        driver.on_tick();
        assert!(!driver.on_anomaly(), "still dense, no transition");
        // Three more ticks use the refreshed hold rather than the
        // original; the run-wide cap then still wins.
        assert_eq!(driver.on_tick(), None);
        assert_eq!(driver.on_tick(), None);
        assert_eq!(driver.on_tick(), Some(250));
    }

    #[test]
    fn the_run_wide_cap_wins_over_repeated_anomalies() {
        let mut driver = AdaptiveDriver::new(policy(), 250);
        // Spend the entire budget in dense ticks.
        driver.on_anomaly();
        for _ in 0..3 {
            driver.on_tick();
        }
        assert_eq!(driver.dense_ticks_used(), 3);
        driver.on_anomaly();
        assert_eq!(driver.on_tick(), Some(250), "the cap ends the second hold");
        assert_eq!(driver.dense_ticks_used(), 4);
        for _ in 0..10 {
            assert!(!driver.on_anomaly());
            assert_eq!(driver.interval_ms(), 250);
        }
    }

    #[test]
    fn an_unusable_policy_is_rejected() {
        assert!(!policy().is_valid(50), "dense must be denser than base");
        assert!(policy().is_valid(250));
    }
}
