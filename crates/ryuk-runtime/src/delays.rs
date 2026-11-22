//! Bounded retention of wakeup delays.

use std::collections::VecDeque;

use ryuk_core::scheduler::WakeupDelay;

pub const DEFAULT_DELAY_CAPACITY: usize = 4096;

/// How many recent delays a live scheduler snapshot summarizes.
///
/// Bounded on purpose: publishing every delay a wakeup-heavy target
/// produces would make the cost of watching scale with the target's
/// activity, which is exactly what a profiler must not do.
pub const LIVE_DELAY_WINDOW: usize = 64;

pub(crate) struct DelayAccumulator {
    pub(crate) retained: VecDeque<WakeupDelay>,
    pub(crate) capacity: usize,
    pub(crate) dropped: u64,
}

impl DelayAccumulator {
    pub(crate) fn new() -> Self {
        Self {
            retained: VecDeque::with_capacity(DEFAULT_DELAY_CAPACITY),
            capacity: DEFAULT_DELAY_CAPACITY,
            dropped: 0,
        }
    }

    pub(crate) fn extend(&mut self, delays: impl IntoIterator<Item = WakeupDelay>) {
        for delay in delays {
            if self.retained.len() == self.capacity {
                self.retained.pop_front();
                self.dropped = self.dropped.saturating_add(1);
            }
            self.retained.push_back(delay);
        }
    }

    pub(crate) fn finish(self) -> (Vec<WakeupDelay>, u64) {
        (self.retained.into_iter().collect(), self.dropped)
    }

    /// The most recent `window` delays, for a live snapshot.
    ///
    /// A bounded *recent* window rather than the whole retained run: a
    /// wakeup-heavy target would otherwise make the cost of publishing grow
    /// with how busy it is (AGENTS.md §25 — keep recent detail, aggregate
    /// the rest), and a percentile over the last few hundred delays is the
    /// figure a viewer watching *now* actually wants.
    pub(crate) fn recent(&self, window: usize) -> Vec<WakeupDelay> {
        let skip = self.retained.len().saturating_sub(window);
        self.retained.iter().skip(skip).copied().collect()
    }

    /// How many delays are retained.
    pub(crate) fn len(&self) -> usize {
        self.retained.len()
    }
}
