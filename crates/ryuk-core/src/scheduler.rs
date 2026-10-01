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

/// Which of the six fixed delay buckets a latency falls in.
///
/// The boundaries are shared vocabulary: the store persists them, the live
/// broadcaster fills them, and the viewer draws them. Six buckets, so a
/// wakeup-heavy target produces a shape, not a flood.
pub fn delay_bucket(nanos: u64) -> usize {
    match nanos {
        n if n < 50_000 => 0,
        n if n < 100_000 => 1,
        n if n < 500_000 => 2,
        n if n < 1_000_000 => 3,
        n if n < 5_000_000 => 4,
        _ => 5,
    }
}

/// Bucket labels in the units the shared latency formatter would use, with
/// the same U+00B5 micro sign. Ranges, not points: bucket 1 holds 50–100µs,
/// and a label reading "100µs" would claim otherwise.
pub const DELAY_BUCKET_LABELS: [&str; 6] = [
    "<50 µs",
    "50–100µs",
    "100–500µs",
    "0.5–1ms",
    "1–5 ms",
    ">5 ms",
];
///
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

/// How much of the target's thread group the scheduler telemetry covers.
///
/// A source that filters on a kernel-side tid set is only ever as complete
/// as that set. A target with more threads than the filter can hold, a
/// thread whose insertion was refused, or a `/proc` read that only partly
/// succeeded all mean events are being missed — and a summary that says
/// "source attached" alone would present a partial filter as a whole one.
///
/// The numbers are kept distinct on purpose: `discovered` is what the
/// process said it has, `registered` is what the kernel confirmed, and the
/// gap between them is the honest measure of what is not being observed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulerCoverage {
    /// Threads the process reported on the last complete scan.
    pub discovered: u32,
    /// Threads the filter confirmed it holds.
    pub registered: u32,
    /// Threads discovered but not (yet) filtered: their events are being
    /// missed right now.
    pub unregistered: u32,
    /// Filter entries believed removed but not confirmed gone. While
    /// non-zero, a retired thread id may still be matching.
    pub stale: u32,
    /// Threads that exceeded the filter's capacity.
    pub capacity_exhausted: u32,
    /// The last thread scan was partial or failed, so `discovered` is a
    /// lower bound and no removals were performed.
    pub scan_incomplete: bool,
}

impl SchedulerCoverage {
    /// Whether every discovered thread is filtered.
    ///
    /// Strict by construction: an incomplete scan, an unregistered thread,
    /// or a stale entry all mean coverage is not whole. There is no
    /// "close enough", because a partial filter described as complete is a
    /// measurement that silently omits threads.
    pub fn is_complete(&self) -> bool {
        !self.scan_incomplete
            && self.unregistered == 0
            && self.stale == 0
            && self.capacity_exhausted == 0
            && self.discovered == self.registered
    }

    /// One line naming what is missing, or `None` when coverage is whole.
    pub fn limitation(&self) -> Option<String> {
        if self.is_complete() {
            return None;
        }
        let mut reasons = Vec::new();
        if self.scan_incomplete {
            reasons.push("thread scan incomplete".to_string());
        }
        if self.capacity_exhausted > 0 {
            reasons.push(format!(
                "{} thread(s) exceeded the filter capacity",
                self.capacity_exhausted
            ));
        }
        if self.unregistered > 0 {
            reasons.push(format!(
                "{} thread(s) not yet in the filter",
                self.unregistered
            ));
        }
        if self.stale > 0 {
            reasons.push(format!("{} stale filter entr(ies) not removed", self.stale));
        }
        Some(reasons.join("; "))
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

    /// Full coverage is the only state that claims completeness.
    #[test]
    fn coverage_is_complete_only_when_nothing_is_missing() {
        let whole = SchedulerCoverage {
            discovered: 8,
            registered: 8,
            ..SchedulerCoverage::default()
        };
        assert!(whole.is_complete());
        assert_eq!(whole.limitation(), None);
    }

    /// A single unregistered thread is enough to make the coverage partial.
    /// "Attached" and "watching everything" are different claims.
    #[test]
    fn one_unregistered_thread_makes_coverage_partial() {
        let partial = SchedulerCoverage {
            discovered: 8,
            registered: 7,
            unregistered: 1,
            ..SchedulerCoverage::default()
        };
        assert!(!partial.is_complete());
        let limitation = partial.limitation().expect("a limitation must be named");
        assert!(limitation.contains("not yet in the filter"), "{limitation}");
    }

    /// An unverifiable scan is not a complete filter. Claiming otherwise
    /// would let a transient `/proc` failure read as full coverage.
    #[test]
    fn an_incomplete_scan_is_never_complete() {
        let unverifiable = SchedulerCoverage {
            discovered: 8,
            registered: 8,
            scan_incomplete: true,
            ..SchedulerCoverage::default()
        };
        assert!(!unverifiable.is_complete());
        assert!(
            unverifiable
                .limitation()
                .expect("limitation")
                .contains("scan"),
            "the reason must name the scan"
        );
    }

    /// Exhausted capacity and stale entries are each their own limitation,
    /// because they need different fixes.
    #[test]
    fn capacity_and_stale_entries_are_distinguished() {
        let exhausted = SchedulerCoverage {
            discovered: 10,
            registered: 4,
            capacity_exhausted: 6,
            ..SchedulerCoverage::default()
        };
        assert!(
            exhausted
                .limitation()
                .expect("limitation")
                .contains("capacity")
        );
        let stale = SchedulerCoverage {
            discovered: 4,
            registered: 4,
            stale: 1,
            ..SchedulerCoverage::default()
        };
        assert!(stale.limitation().expect("limitation").contains("stale"));
    }

    /// Coverage is persisted with a session, so it round-trips.
    #[test]
    fn coverage_serde_round_trips() {
        let coverage = SchedulerCoverage {
            discovered: 12,
            registered: 10,
            unregistered: 1,
            stale: 1,
            capacity_exhausted: 1,
            scan_incomplete: true,
        };
        let json = serde_json::to_string(&coverage).expect("serialize");
        let back: SchedulerCoverage = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, coverage);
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

    /// Bucket boundaries are shared vocabulary with the store and the live
    /// broadcaster: a delay on a boundary belongs to exactly one bucket, and
    /// the viewer's markers must agree with the persisted histogram.
    #[test]
    fn delay_buckets_match_the_shared_boundaries() {
        assert_eq!(delay_bucket(0), 0);
        assert_eq!(delay_bucket(49_999), 0);
        assert_eq!(delay_bucket(50_000), 1);
        assert_eq!(delay_bucket(99_999), 1);
        assert_eq!(delay_bucket(100_000), 2);
        assert_eq!(delay_bucket(499_999), 2);
        assert_eq!(delay_bucket(500_000), 3);
        assert_eq!(delay_bucket(999_999), 3);
        assert_eq!(delay_bucket(1_000_000), 4);
        assert_eq!(delay_bucket(4_999_999), 4);
        assert_eq!(delay_bucket(5_000_000), 5);
        assert_eq!(delay_bucket(u64::MAX), 5);
    }

    /// Six buckets, six labels, and the micro sign is U+00B5 everywhere —
    /// the same glyph the shared latency formatter uses.
    #[test]
    fn delay_bucket_labels_cover_every_bucket() {
        assert_eq!(DELAY_BUCKET_LABELS.len(), 6);
        for label in DELAY_BUCKET_LABELS {
            assert!(
                !label.contains('\u{3bc}'),
                "U+03BC is a Greek letter, not a unit sign: {label:?}"
            );
        }
    }
}
