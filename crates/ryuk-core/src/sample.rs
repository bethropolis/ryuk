//! Sample data types shared across ryuk's crates.

use serde::{Deserialize, Serialize};

/// One raw observation from a single sampler tick.
///
/// Counter fields (`cpu_ticks`, `voluntary_ctxsw`, `nonvoluntary_ctxsw`)
/// are *deltas accumulated over the sampling interval that just ended*,
/// not lifetime totals, so each field is already a per-tick rate and
/// lifetime totals are just their sums. The collector seeds its
/// baseline when it attaches, so the very first sample already covers
/// only the interval since attach — pre-attach history is never
/// smeared across the run.
///
/// Gauge fields (`rss_bytes`, `pss_bytes`) are absolute values at the
/// moment of sampling. `pss_bytes` is `None` when the kernel does not
/// expose `smaps_rollup` (older kernels) or the sampler lacks
/// permission — an absence of data, never an error.
///
/// `tick` is the watcher's monotonic sample counter (0, 1, 2, …), never
/// a wall-clock timestamp: bucket boundaries and drift math must not be
/// affected by NTP jumps or suspend/resume (PROJECT_GUIDE §1, "Clock
/// jumps").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawSample {
    /// Monotonic per-watcher sample counter, starting at 0.
    pub tick: u64,
    /// CPU time consumed during this interval, in clock ticks
    /// (kernel `utime + stime` delta; divide by `CLK_TCK` for seconds).
    pub cpu_ticks: u64,
    /// Resident set size in bytes at sample time.
    pub rss_bytes: u64,
    /// Proportional set size in bytes at sample time, if available.
    pub pss_bytes: Option<u64>,
    /// Voluntary context switches during this interval (wake-up proxy).
    pub voluntary_ctxsw: u64,
    /// Involuntary context switches during this interval (wake-up proxy).
    pub nonvoluntary_ctxsw: u64,
}

/// The metric families ryuk tracks.
///
/// Wake-ups are counted via the context-switch proxy until Phase 4's
/// eBPF backend lands; the metric identity does not change when the
/// source does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MetricKind {
    /// CPU time consumed (`cpu_ticks`, derived CPU%).
    Cpu,
    /// Memory in use (`rss_bytes`, `pss_bytes`).
    Memory,
    /// Wake-up events (`voluntary_ctxsw + nonvoluntary_ctxsw`).
    Wakeups,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checklist: `RawSample` serializes/deserializes via serde round-trip.
    #[test]
    fn raw_sample_serde_round_trip() {
        let sample = RawSample {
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
        for kind in [MetricKind::Cpu, MetricKind::Memory, MetricKind::Wakeups] {
            let json = serde_json::to_string(&kind).expect("serialize");
            let back: MetricKind = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, kind);
        }
    }
}
