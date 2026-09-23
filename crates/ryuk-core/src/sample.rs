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
/// `smaps_rollup` (older kernels) or the sampler lacks permission — an
/// absence of data, never an error.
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
    /// for seconds).
    pub cpu_ticks: u64,
    /// Resident set size in bytes at sample time.
    pub rss_bytes: u64,
    /// Proportional set size in bytes at sample time, if available.
    pub pss_bytes: Option<u64>,
    /// Cumulative voluntary context-switch total (a contextual proxy —
    /// see [`MetricKind::ContextSwitches`]; never an exact wakeup count).
    pub voluntary_ctxsw: u64,
    /// Cumulative involuntary context-switch total (same proxy caveat).
    pub nonvoluntary_ctxsw: u64,
}

impl RawSample {
    /// CPU ticks consumed between `earlier` and `self`, saturating at
    /// zero when the counter went backwards (corrupt input or a counter
    /// reset must not become a huge CPU% or a panic downstream).
    pub fn cpu_ticks_since(&self, earlier: &RawSample) -> u64 {
        self.cpu_ticks.saturating_sub(earlier.cpu_ticks)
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
            cpu_ticks: 7,
            rss_bytes: 12_345,
            pss_bytes: Some(9_999),
            voluntary_ctxsw: 3,
            nonvoluntary_ctxsw: 1,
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
            cpu_ticks: 0,
            rss_bytes: 1,
            pss_bytes: None,
            voluntary_ctxsw: 0,
            nonvoluntary_ctxsw: 0,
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
            cpu_ticks: 1_000,
            rss_bytes: 1,
            pss_bytes: None,
            voluntary_ctxsw: 10,
            nonvoluntary_ctxsw: 2,
        };
        let later = RawSample {
            timestamp: MonotonicTimestamp::from_nanos(1_000_000_000),
            tick: 1,
            cpu_ticks: 1_100,
            rss_bytes: 1,
            pss_bytes: None,
            voluntary_ctxsw: 14,
            nonvoluntary_ctxsw: 3,
        };
        assert_eq!(later.cpu_ticks_since(&earlier), 100);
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
            cpu_ticks: 1_100,
            rss_bytes: 1,
            pss_bytes: None,
            voluntary_ctxsw: 0,
            nonvoluntary_ctxsw: 0,
        };
        let later = RawSample {
            timestamp: MonotonicTimestamp::from_nanos(1_000),
            tick: 2,
            cpu_ticks: 1_000,
            rss_bytes: 1,
            pss_bytes: None,
            voluntary_ctxsw: 0,
            nonvoluntary_ctxsw: 0,
        };
        assert_eq!(later.cpu_ticks_since(&earlier), 0);
        assert_eq!(later.elapsed_since(&earlier), std::time::Duration::ZERO);
    }
}
