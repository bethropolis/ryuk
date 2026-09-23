//! Sample data types shared across ryuk's crates.

use serde::{Deserialize, Serialize};

use crate::time::MonotonicTimestamp;

/// One raw observation of the target at a moment in time.
///
/// Counter fields (`cpu_ticks`, `voluntary_ctxsw`, `nonvoluntary_ctxsw`)
/// are *cumulative lifetime totals* as reported by the kernel, not
/// per-interval deltas (PLAN.md §4, task 0.2; AGENTS.md §6). Rates and
/// deltas are derived later from consecutive observations, so any time
/// range — including one that spans a changed sampling interval —
/// yields a correct answer.
///
/// Gauge fields (`rss_bytes`, `pss_bytes`) are absolute values at
/// `timestamp`. `pss_bytes` is `None` when the kernel does not expose
/// `smaps_rollup` (older kernels), the sampler lacks permission, or
/// the collection plan skips it on this tick — any absence of data,
/// never an error.
///
/// `timestamp` is the real monotonic capture time. `tick` survives only
/// as an ordinal for debugging and ordering; it is never a substitute
/// for time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawSample {
    /// `CLOCK_MONOTONIC` capture time of this observation.
    pub timestamp: MonotonicTimestamp,
    /// Ordinal sample counter (0, 1, 2, …), for debugging/ordering only.
    pub tick: u64,
    /// Cumulative CPU time consumed over the process lifetime, in clock
    /// ticks (kernel `utime + stime` total; divide a delta by `CLK_TCK`
    /// for seconds). `None` when the plan disables CPU — "not
    /// collected", never zero.
    pub cpu_ticks: Option<u64>,
    /// Resident set size in bytes at sample time. `None` when the plan
    /// disables memory.
    pub rss_bytes: Option<u64>,
    /// Proportional set size in bytes at sample time, if available.
    pub pss_bytes: Option<u64>,
    /// Cumulative voluntary context-switch total (a contextual proxy —
    /// see [`MetricKind::ContextSwitches`]; never an exact wakeup count).
    /// `None` when the plan disables context switches.
    pub voluntary_ctxsw: Option<u64>,
    /// Cumulative involuntary context-switch total (same proxy caveat).
    /// `None` when the plan disables context switches.
    pub nonvoluntary_ctxsw: Option<u64>,
}

impl RawSample {
    /// CPU ticks consumed between `earlier` and `self`, saturating at
    /// zero when the counter went backwards (corrupt input or a counter
    /// reset must not become a huge CPU% or a panic downstream).
    ///
    /// `None` when either side was not collected: unknown is not zero,
    /// and callers must skip the interval rather than divide by nothing.
    pub fn cpu_ticks_since(&self, earlier: &RawSample) -> Option<u64> {
        match (self.cpu_ticks, earlier.cpu_ticks) {
            (Some(now), Some(then)) => Some(now.saturating_sub(then)),
            _ => None,
        }
    }

    /// Context-switch delta between two cumulative observations:
    /// voluntary + involuntary then, versus now. Saturates instead of
    /// wrapping when a counter resets underneath the run; `None` when
    /// either side was not collected.
    pub fn ctxsw_since(&self, earlier: &RawSample) -> Option<u64> {
        match (
            self.voluntary_ctxsw,
            self.nonvoluntary_ctxsw,
            earlier.voluntary_ctxsw,
            earlier.nonvoluntary_ctxsw,
        ) {
            (Some(v1), Some(n1), Some(v0), Some(n0)) => {
                Some(v1.saturating_add(n1).saturating_sub(v0.saturating_add(n0)))
            }
            _ => None,
        }
    }

    /// Elapsed monotonic time between `earlier` and `self`, saturating
    /// at zero for backwards timestamps (see
    /// [`MonotonicTimestamp::saturating_duration_since`]).
    pub fn elapsed_since(&self, earlier: &RawSample) -> std::time::Duration {
        self.timestamp.saturating_duration_since(earlier.timestamp)
    }
}

/// The metric families ryuk tracks.
///
/// Context switches are exposed under their honest name: they are a
/// useful contextual proxy, but they are *not* wakeups (PLAN.md §4,
/// task 0.3; AGENTS.md §8). A real `Wakeups` metric arrives only with
/// the scheduler/event backend, as a separate variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MetricKind {
    /// CPU time consumed (`cpu_ticks`, derived CPU%).
    Cpu,
    /// Memory in use (`rss_bytes`, `pss_bytes`).
    Memory,
    /// Context-switch counters (`voluntary_ctxsw + nonvoluntary_ctxsw`).
    ///
    /// Proxy only: useful context, never an exact wakeup count.
    ContextSwitches,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checklist: `RawSample` serializes/deserializes via serde round-trip.
    #[test]
    fn raw_sample_serde_round_trip() {
        let sample = RawSample {
            timestamp: MonotonicTimestamp::from_nanos(42_000),
            tick: 42,
            cpu_ticks: Some(7),
            rss_bytes: Some(12_345),
            pss_bytes: Some(9_999),
            voluntary_ctxsw: Some(3),
            nonvoluntary_ctxsw: Some(1),
        };
        let json = serde_json::to_string(&sample).expect("serialize");
        let back: RawSample = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, sample);
    }

    /// PSS absence must survive the round trip as `None`, not vanish or
    /// become 0 — "no data" and "0 bytes" are different claims.
    #[test]
    fn raw_sample_round_trips_absent_pss() {
        let sample = RawSample {
            timestamp: MonotonicTimestamp::from_nanos(0),
            tick: 0,
            cpu_ticks: Some(0),
            rss_bytes: Some(1),
            pss_bytes: None,
            voluntary_ctxsw: Some(0),
            nonvoluntary_ctxsw: Some(0),
        };
        let json = serde_json::to_string(&sample).expect("serialize");
        let back: RawSample = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back.pss_bytes, None);
    }

    #[test]
    fn metric_kind_serde_round_trip() {
        for kind in [
            MetricKind::Cpu,
            MetricKind::Memory,
            MetricKind::ContextSwitches,
        ] {
            let json = serde_json::to_string(&kind).expect("serialize");
            let back: MetricKind = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, kind);
        }
    }

    /// Deltas derive from cumulative pairs: 100 ticks over 1s at 100 Hz.
    #[test]
    fn cpu_delta_derives_from_cumulative_pair() {
        let earlier = RawSample {
            timestamp: MonotonicTimestamp::from_nanos(0),
            tick: 0,
            cpu_ticks: Some(1_000),
            rss_bytes: Some(1),
            pss_bytes: None,
            voluntary_ctxsw: Some(10),
            nonvoluntary_ctxsw: Some(2),
        };
        let later = RawSample {
            timestamp: MonotonicTimestamp::from_nanos(1_000_000_000),
            tick: 1,
            cpu_ticks: Some(1_100),
            rss_bytes: Some(1),
            pss_bytes: None,
            voluntary_ctxsw: Some(14),
            nonvoluntary_ctxsw: Some(3),
        };
        assert_eq!(later.cpu_ticks_since(&earlier), Some(100));
        assert_eq!(later.ctxsw_since(&earlier), Some(5));
        assert_eq!(
            later.elapsed_since(&earlier),
            std::time::Duration::from_secs(1)
        );
    }

    /// Backwards counters/timestamps saturate instead of panicking:
    /// corrupt or reset input becomes "no time elapsed", never a panic
    /// or a wrap-around duration of centuries.
    #[test]
    fn backwards_pair_saturates_to_zero() {
        let earlier = RawSample {
            timestamp: MonotonicTimestamp::from_nanos(2_000),
            tick: 1,
            cpu_ticks: Some(1_100),
            rss_bytes: Some(1),
            pss_bytes: None,
            voluntary_ctxsw: Some(0),
            nonvoluntary_ctxsw: Some(0),
        };
        let later = RawSample {
            timestamp: MonotonicTimestamp::from_nanos(1_000),
            tick: 2,
            cpu_ticks: Some(1_000),
            rss_bytes: Some(1),
            pss_bytes: None,
            voluntary_ctxsw: Some(0),
            nonvoluntary_ctxsw: Some(0),
        };
        assert_eq!(later.cpu_ticks_since(&earlier), Some(0));
        assert_eq!(later.elapsed_since(&earlier), std::time::Duration::ZERO);
    }

    /// A missing counter on either side is unknown, not zero: the pair
    /// yields `None` so callers skip the interval.
    #[test]
    fn uncollected_side_yields_none_delta() {
        let collected = RawSample {
            timestamp: MonotonicTimestamp::from_nanos(1_000),
            tick: 1,
            cpu_ticks: Some(100),
            rss_bytes: Some(1),
            pss_bytes: None,
            voluntary_ctxsw: Some(4),
            nonvoluntary_ctxsw: Some(1),
        };
        let uncollected = RawSample {
            cpu_ticks: None,
            voluntary_ctxsw: None,
            nonvoluntary_ctxsw: None,
            ..collected
        };
        assert_eq!(collected.cpu_ticks_since(&uncollected), None);
        assert_eq!(uncollected.cpu_ticks_since(&collected), None);
        assert_eq!(collected.ctxsw_since(&uncollected), None);
        assert_eq!(uncollected.ctxsw_since(&collected), None);
    }
}
