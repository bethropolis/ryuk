//! Scheduler aggregates persisted with a session record.

use ryuk_core::scheduler::WakeupDelay;
use serde::{Deserialize, Serialize};

/// One thread's evidence within a run. Deliberately *paired* delays only:
/// unpaired wakeups cannot claim a latency, and inventing one would turn
/// "we do not know yet" into a number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SchedulerThreadSummary {
    /// Thread id.
    pub tid: i32,
    /// Paired wakeup→switch-in delays, in nanoseconds.
    pub delays_nanos: Vec<u64>,
    /// Paired delays contributing to this thread (same count as the
    /// vector above, but cheap for sorting/ordering before the vector is
    /// rebuilt on read).
    pub paired_delays: u64,
    /// Greatest single delay in nanoseconds, if any.
    pub max_nanos: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SchedulerSummary {
    /// Per-thread evidence, sorted by max delay descending then tid.
    #[serde(default)]
    pub threads: Vec<SchedulerThreadSummary>,
    pub source_attached: bool,
    /// How much of the target's thread group the source actually covered.
    ///
    /// `None` for a source with no thread filter (the synthetic one) and
    /// for records written before coverage was tracked, which is why it is
    /// optional rather than defaulted to "complete". `source_attached`
    /// alone cannot distinguish "watching every thread" from "watching most
    /// of them".
    #[serde(default)]
    pub coverage: Option<ryuk_core::scheduler::SchedulerCoverage>,
    pub wakeups: u64,
    pub paired_delays: u64,
    pub unpaired: u64,
    pub lost_events: u64,
    pub delays_dropped: u64,
    pub p50_nanos: Option<u64>,
    pub p99_nanos: Option<u64>,
    pub histogram: [u64; 6],
}

impl SchedulerSummary {
    pub fn from_delays(
        source_attached: bool,
        wakeups: u64,
        delays: &[WakeupDelay],
        unpaired: u64,
        lost_events: u64,
        delays_dropped: u64,
    ) -> Option<Self> {
        Self::from_delays_with_coverage(
            source_attached,
            wakeups,
            delays,
            unpaired,
            lost_events,
            delays_dropped,
            None,
        )
    }

    /// As [`Self::from_delays`], plus how much of the target's thread group
    /// the source actually covered.
    ///
    /// Coverage travels with the summary because a percentile computed over
    /// a partial filter is not the same measurement as one computed over
    /// every thread, and a reader cannot tell them apart without it.
    #[allow(clippy::too_many_arguments)]
    pub fn from_delays_with_coverage(
        source_attached: bool,
        wakeups: u64,
        delays: &[WakeupDelay],
        unpaired: u64,
        lost_events: u64,
        delays_dropped: u64,
        coverage: Option<ryuk_core::scheduler::SchedulerCoverage>,
    ) -> Option<Self> {
        if !source_attached {
            return None;
        }
        let mut sorted = delays
            .iter()
            .map(|delay| delay.delay().as_nanos().min(u64::MAX as u128) as u64)
            .collect::<Vec<_>>();
        sorted.sort_unstable();
        let mut histogram = [0u64; 6];
        for nanos in &sorted {
            // One classifier for stored, live, and viewer histograms.
            histogram[ryuk_core::scheduler::delay_bucket(*nanos)] += 1;
        }
        // Per-thread evidence: only paired delays can honestly claim a
        // delay. Grouped by tid so the UI can name a responsible thread
        // rather than averaging all of them into one meaningless number.
        let mut thread_map: std::collections::BTreeMap<i32, Vec<u64>> = Default::default();
        for delay in delays {
            thread_map
                .entry(delay.tid)
                .or_default()
                .push(delay.delay().as_nanos().min(u64::MAX as u128) as u64);
        }
        let mut threads: Vec<SchedulerThreadSummary> = thread_map
            .into_iter()
            .map(|(tid, mut delays)| {
                delays.sort_unstable();
                SchedulerThreadSummary {
                    tid,
                    paired_delays: delays.len() as u64,
                    max_nanos: delays.last().copied(),
                    delays_nanos: delays,
                }
            })
            .collect();
        threads.sort_by(|left, right| {
            right
                .max_nanos
                .cmp(&left.max_nanos)
                .then(left.tid.cmp(&right.tid))
        });
        Some(Self {
            source_attached,
            threads,
            coverage,
            wakeups,
            paired_delays: sorted.len() as u64,
            unpaired,
            lost_events,
            delays_dropped,
            p50_nanos: ryuk_core::stats::percentile_sorted(&sorted, 50.0),
            p99_nanos: ryuk_core::stats::percentile_sorted(&sorted, 99.0),
            histogram,
        })
    }
}
