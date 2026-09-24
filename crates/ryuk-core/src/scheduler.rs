//! Scheduler/wakeup domain types (Phase 4, PLAN.md §8.1).
//!
//! Event vocabulary, never a mechanism: a thread became runnable, a
//! thread started running, and the delay between the two. Whether the
//! events arrived via eBPF tracepoints or another source is invisible
//! here (AGENTS.md §19) — and deliberately distinct from the procfs
//! context-switch counters, which are a different measurement
//! (AGENTS.md §8).
//!
//! Pure data + pure pairing math: no I/O. Capture happens outside this
//! crate and arrives as data.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::time::MonotonicTimestamp;

/// A thread observed becoming runnable, kernel-stamped at the wakeup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WakeupObserved {
    /// Thread id (`pid_t`) of the woken thread.
    pub tid: i32,
    /// When the wakeup fired, on the monotonic clock.
    pub at: MonotonicTimestamp,
}

/// A thread observed starting execution, kernel-stamped at the
/// switch-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SwitchIn {
    /// Thread id (`pid_t`) of the thread being switched to.
    pub tid: i32,
    /// When the switch completed, on the monotonic clock.
    pub at: MonotonicTimestamp,
}

/// Scheduler telemetry in domain language: what happened and when.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SchedulerEvent {
    /// A thread became runnable.
    WakeupObserved { tid: i32, at: MonotonicTimestamp },
    /// A thread started running.
    SwitchIn { tid: i32, at: MonotonicTimestamp },
}

/// One wakeup paired with the switch-in that answered it: the wakeup
/// delay (PLAN.md §8.1), runnable → running for a single thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeupDelay {
    /// Thread that was delayed.
    pub tid: i32,
    /// When it became runnable.
    pub wakeup_at: MonotonicTimestamp,
    /// When it actually started running.
    pub switch_in_at: MonotonicTimestamp,
}

impl WakeupDelay {
    /// Runnable → running. Saturates to zero on a backwards stamp pair
    /// (corrupt or cross-origin input) instead of panicking — the data
    /// path turns that into "no measurable delay", never a wrap-around
    /// of centuries.
    pub fn delay(&self) -> Duration {
        self.switch_in_at.saturating_duration_since(self.wakeup_at)
    }
}

/// Pairs wakeups with switch-ins incrementally across drains.
///
/// The session feeds each per-tick drain into one tracker for the whole
/// run: pending wakeups survive across drain boundaries, so a wakeup at
/// the end of tick N still pairs with a switch-in early in tick N+1.
///
/// Memory is bounded by the thread count, not the event count: at most
/// one pending wakeup per tid (see [`DelayTracker::ingest`]).
#[derive(Debug, Default)]
pub struct DelayTracker {
    /// Earliest still-unanswered wakeup per tid.
    pending: BTreeMap<i32, MonotonicTimestamp>,
}

impl DelayTracker {
    /// An empty tracker: nothing pending, nothing paired.
    pub fn new() -> Self {
        Self::default()
    }

    /// Pair `events` (in capture order) against pending wakeups,
    /// returning the delays completed by this batch.
    ///
    /// Pairing rules, each honest about what the pairing means:
    ///
    /// - First wakeup wins: a task woken twice before running was
    ///   runnable since the first wakeup. The extra wakeup still counts
    ///   toward the wakeup rate — only the delay pairing coalesces.
    /// - A switch-in with no observed wakeup pairs with nothing. That
    ///   is ordinary: the wakeup predates the run, or the switch came
    ///   from a non-wakeup path (preemption return, migration).
    pub fn ingest(&mut self, events: &[SchedulerEvent]) -> Vec<WakeupDelay> {
        let mut delays = Vec::new();
        for event in events {
            match *event {
                SchedulerEvent::WakeupObserved { tid, at } => {
                    self.pending.entry(tid).or_insert(at);
                }
                SchedulerEvent::SwitchIn { tid, at } => {
                    if let Some(wakeup_at) = self.pending.remove(&tid) {
                        delays.push(WakeupDelay {
                            tid,
                            wakeup_at,
                            switch_in_at: at,
                        });
                    }
                }
            }
        }
        delays
    }

    /// Wakeups still awaiting a switch-in. Bounded by distinct tids.
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Take every still-unanswered wakeup, oldest first. The session
    /// calls this once at finalize: a wakeup with no switch-in by run
    /// end is evidence (task still runnable, or exited unwoken), and it
    /// is counted, never silently dropped.
    pub fn drain_unpaired(&mut self) -> Vec<WakeupObserved> {
        let mut unpaired: Vec<WakeupObserved> = self
            .pending
            .iter()
            .map(|(&tid, &at)| WakeupObserved { tid, at })
            .collect();
        self.pending.clear();
        unpaired.sort_by_key(|wakeup| (wakeup.at, wakeup.tid));
        unpaired
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wakeup(tid: i32, nanos: u64) -> SchedulerEvent {
        SchedulerEvent::WakeupObserved {
            tid,
            at: MonotonicTimestamp::from_nanos(nanos),
        }
    }

    fn switch_in(tid: i32, nanos: u64) -> SchedulerEvent {
        SchedulerEvent::SwitchIn {
            tid,
            at: MonotonicTimestamp::from_nanos(nanos),
        }
    }

    /// The basic shape: wakeup at t, switch-in at t+d pairs to delay d.
    #[test]
    fn wakeup_pairs_with_later_switch_in() {
        let mut tracker = DelayTracker::new();
        let delays = tracker.ingest(&[wakeup(7, 1_000), switch_in(7, 1_500)]);
        assert_eq!(delays.len(), 1);
        assert_eq!(delays[0].tid, 7);
        assert_eq!(delays[0].delay(), Duration::from_nanos(500));
        assert_eq!(tracker.pending_count(), 0);
    }

    /// Threads pair independently: a switch-in answers only its own
    /// tid's wakeup, never a neighbor's.
    #[test]
    fn threads_pair_independently() {
        let mut tracker = DelayTracker::new();
        let delays = tracker.ingest(&[
            wakeup(1, 100),
            wakeup(2, 200),
            switch_in(2, 300),
            switch_in(1, 500),
        ]);
        assert_eq!(delays.len(), 2);
        assert_eq!(delays[0].tid, 2);
        assert_eq!(delays[0].delay(), Duration::from_nanos(100));
        assert_eq!(delays[1].tid, 1);
        assert_eq!(delays[1].delay(), Duration::from_nanos(400));
    }

    /// Pairing survives drain boundaries: the pending wakeup from one
    /// batch pairs with a switch-in from a later batch.
    #[test]
    fn pairing_survives_drain_boundaries() {
        let mut tracker = DelayTracker::new();
        assert!(tracker.ingest(&[wakeup(3, 1_000)]).is_empty());
        assert_eq!(tracker.pending_count(), 1);
        let delays = tracker.ingest(&[switch_in(3, 4_000)]);
        assert_eq!(delays.len(), 1);
        assert_eq!(delays[0].delay(), Duration::from_nanos(3_000));
    }

    /// A switch-in with no observed wakeup pairs with nothing: the
    /// wakeup predates the run, or the switch is a preemption return.
    /// Either way it must not invent a delay.
    #[test]
    fn lone_switch_in_pairs_with_nothing() {
        let mut tracker = DelayTracker::new();
        assert!(tracker.ingest(&[switch_in(9, 1_000)]).is_empty());
        assert_eq!(tracker.pending_count(), 0);
    }

    /// First wakeup wins: two wakeups before one switch-in yield one
    /// delay measured from the first (runnable since), not two delays
    /// and not a delay from the second.
    #[test]
    fn first_wakeup_wins_over_repeated_wakeups() {
        let mut tracker = DelayTracker::new();
        let delays = tracker.ingest(&[wakeup(5, 100), wakeup(5, 200), switch_in(5, 500)]);
        assert_eq!(delays.len(), 1);
        assert_eq!(delays[0].delay(), Duration::from_nanos(400));
    }

    /// A backwards stamp pair saturates to zero delay instead of
    /// panicking or wrapping: corrupt input becomes "no measurable
    /// delay", consistent with the timestamp type's contract.
    #[test]
    fn backwards_stamps_saturate_to_zero_delay() {
        let mut tracker = DelayTracker::new();
        let delays = tracker.ingest(&[wakeup(5, 900), switch_in(5, 100)]);
        assert_eq!(delays.len(), 1);
        assert_eq!(delays[0].delay(), Duration::ZERO);
    }

    /// Finalize drains the still-unanswered wakeups oldest-first: they
    /// are counted downstream, never silently dropped.
    #[test]
    fn finalize_drains_unpaired_oldest_first() {
        let mut tracker = DelayTracker::new();
        tracker.ingest(&[wakeup(2, 300), wakeup(1, 100), switch_in(1, 150)]);
        let unpaired = tracker.drain_unpaired();
        assert_eq!(unpaired.len(), 1);
        assert_eq!(unpaired[0].tid, 2);
        assert_eq!(tracker.pending_count(), 0);
        // Draining twice yields nothing the second time.
        assert!(tracker.drain_unpaired().is_empty());
    }

    /// Events serialize for the day a persisted history carries them;
    /// the envelope is a storage decision, the shape is the domain's.
    #[test]
    fn scheduler_events_serde_round_trip() {
        let event = wakeup(11, 22_000);
        let json = serde_json::to_string(&event).expect("serialize");
        let back: SchedulerEvent = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, event);
        let delay = WakeupDelay {
            tid: 11,
            wakeup_at: MonotonicTimestamp::from_nanos(22_000),
            switch_in_at: MonotonicTimestamp::from_nanos(23_000),
        };
        let json = serde_json::to_string(&delay).expect("serialize");
        let back: WakeupDelay = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, delay);
        assert_eq!(back.delay(), Duration::from_nanos(1_000));
    }
}
