//! Monotonic timestamps for observations.
//!
//! A [`MonotonicTimestamp`] is nanoseconds from `CLOCK_MONOTONIC` —
//! elapsed-time data, not wall-clock time. It is the only notion of time
//! that may reach persistence or drive duration/rate math (PLAN.md §4,
//! task 0.1; AGENTS.md §5).
//!
//! Consequences of that choice:
//!
//! - Differences between two timestamps are durations; the absolute
//!   value is meaningless across boots and must never be rendered as a
//!   clock time. Human-facing reports keep wall-clock separately, at
//!   display time only.
//! - `CLOCK_MONOTONIC` does not advance while the machine is suspended
//!   (unlike `CLOCK_BOOTTIME`). A suspend/resume gap therefore shows up
//!   as *missing* time, which is a lifecycle/gap concern for the runtime
//!   to represent explicitly — never a reason to substitute wall time
//!   as the primary timestamp.
//! - Arithmetic saturates rather than wrapping or panicking: a
//!   backwards timestamp is corrupt input, and corrupt input must not
//!   become a huge duration or a panic in the data path.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Which boot a measurement belongs to.
///
/// `CLOCK_MONOTONIC` restarts at zero on every boot, so its readings are
/// only comparable *within* one boot. Two sessions that both start at
/// monotonic 5s — one before a reboot, one after — would otherwise share a
/// position on what looks like a single timeline: their chunks would collide
/// on the same key, a read of one range would return the other's samples,
/// and age-based retention would compute a negative age that saturates to
/// zero, making pre-reboot history immortal.
///
/// This names the boot so those comparisons can be refused rather than
/// silently wrong. It is an opaque string in the domain: the collector
/// supplies it (the kernel's per-boot `boot_id`, falling back to `btime`),
/// and storage keys chunks by it.
///
/// A *newtype over a non-empty string* rather than an enum on purpose. Boot
/// identity is a property of history, not a behaviour we want to switch on,
/// and an unknown boot has to be storable rather than unrepresentable —
/// pre-namespacing records simply carry `None` in their session metadata.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BootId(String);

impl BootId {
    /// Wrap a boot identifier, rejecting the empty string.
    ///
    /// An empty identifier would collide with every other empty one, which
    /// is the exact failure this type exists to prevent, so it is refused
    /// at the boundary rather than stored.
    pub fn new(raw: impl Into<String>) -> Option<Self> {
        let raw = raw.into();
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then(|| Self(trimmed.to_string()))
    }

    /// The identifier as stored.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for BootId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Render a latency in nanoseconds at a scale a human reads: `840 ns`,
/// `8.9 µs`, `4.2 ms`, `1.5 s`.
///
/// One implementation, because the same number was being rendered three ways.
/// `ryuk report` showed `8µs` at integer-microsecond precision, `ryuk watch`
/// showed `8.876µs` (it was formatting a `Duration` with `{:?}` rather than
/// choosing a scale at all), and the TUI KPI card showed `8 μs` with a
/// *different Unicode codepoint* for the micro sign. A reader moving between
/// two surfaces saw the same latency as three different numbers, which is
/// the presentation equivalent of a unit bug (AGENTS.md §36).
///
/// Choices, so they are not re-litigated per call site:
///
/// * a space before the unit, matching the CLI byte formatter's `16.7 MiB`
///   (`16.7 MiB`);
/// * U+00B5 MICRO SIGN, which is what the unit actually is and what `std`
///   uses;
/// * one decimal, with whole values unadorned — `25 µs`, not `25.0 µs`,
///   because they are the same claim and the column is fixed-width;
/// * sub-microsecond stays in nanoseconds rather than rounding to `0 µs`,
///   which would report a measurable delay as none (AGENTS.md §3.5).
pub fn fmt_latency(nanos: u64) -> String {
    const NS_PER_US: f64 = 1_000.0;
    const NS_PER_MS: f64 = 1_000_000.0;
    const NS_PER_S: f64 = 1_000_000_000.0;

    let nanos = nanos as f64;
    let (value, unit) = if nanos < NS_PER_US {
        (nanos, "ns")
    } else if nanos < NS_PER_MS {
        (nanos / NS_PER_US, "\u{b5}s")
    } else if nanos < NS_PER_S {
        (nanos / NS_PER_MS, "ms")
    } else {
        (nanos / NS_PER_S, "s")
    };
    let text = if (value - value.round()).abs() < 1e-9 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    };
    format!("{text} {unit}")
}

/// Nanoseconds per second, for `timespec` conversion at the capture site.
pub const NANOS_PER_SEC: u64 = 1_000_000_000;

/// A `CLOCK_MONOTONIC` reading in nanoseconds.
///
/// Pure data: this crate never captures time itself (zero-I/O invariant).
/// The collector captures it (via `rustix::time::clock_gettime`) and stamps every
/// observation. Ordering derives are meaningful — later sorts after
/// earlier — but the absolute value is opaque.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct MonotonicTimestamp(u64);

impl MonotonicTimestamp {
    /// Wrap a raw `CLOCK_MONOTONIC` nanosecond reading.
    pub fn from_nanos(nanos: u64) -> Self {
        Self(nanos)
    }

    /// The raw nanosecond reading.
    pub fn as_nanos(self) -> u64 {
        self.0
    }

    /// The reading as seconds (fractional), for rate math.
    pub fn as_secs_f64(self) -> f64 {
        self.0 as f64 / NANOS_PER_SEC as f64
    }

    /// `self - earlier`, or zero when `earlier` is later than `self`.
    ///
    /// Saturates instead of panicking: a backwards timestamp indicates
    /// corrupt or cross-origin input, and the data path must turn that
    /// into "no time elapsed" rather than a panic or a wrap-around
    /// duration of centuries.
    pub fn saturating_duration_since(self, earlier: Self) -> Duration {
        Duration::from_nanos(self.0.saturating_sub(earlier.0))
    }
}

#[cfg(test)]
mod tests {
    use super::fmt_latency;
    use super::*;

    #[test]
    fn ordering_follows_capture_order() {
        let earlier = MonotonicTimestamp::from_nanos(1_000);
        let later = MonotonicTimestamp::from_nanos(2_000);
        assert!(later > earlier);
        assert_eq!(
            later.saturating_duration_since(earlier),
            Duration::from_nanos(1_000)
        );
    }

    #[test]
    fn backwards_timestamps_saturate_to_zero() {
        let earlier = MonotonicTimestamp::from_nanos(2_000);
        let later = MonotonicTimestamp::from_nanos(1_000);
        assert_eq!(later.saturating_duration_since(earlier), Duration::ZERO);
    }

    #[test]
    fn as_secs_f64_converts_nanos() {
        let ts = MonotonicTimestamp::from_nanos(1_500_000_000);
        assert!((ts.as_secs_f64() - 1.5).abs() < 1e-9);
    }

    #[test]
    fn serde_round_trip() {
        let ts = MonotonicTimestamp::from_nanos(42_000);
        let json = serde_json::to_string(&ts).expect("serialize");
        let back: MonotonicTimestamp = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, ts);
    }

    /// The scale boundaries, which is where a hand-rolled formatter usually
    /// goes wrong: a value just below a boundary must not render as if it
    /// were the next unit up.
    #[test]
    fn latency_renders_at_a_human_scale() {
        assert_eq!(fmt_latency(0), "0 ns");
        assert_eq!(fmt_latency(840), "840 ns");
        assert_eq!(fmt_latency(999), "999 ns");
        assert_eq!(fmt_latency(1_000), "1 \u{b5}s");
        assert_eq!(fmt_latency(8_876), "8.9 \u{b5}s");
        assert_eq!(fmt_latency(25_000), "25 \u{b5}s");
        assert_eq!(fmt_latency(1_000_000), "1 ms");
        assert_eq!(fmt_latency(4_200_000), "4.2 ms");
        assert_eq!(fmt_latency(1_500_000_000), "1.5 s");
    }

    /// A sub-microsecond delay is a real measurement and must not round away
    /// to `0 \u{b5}s`, which would read as no delay at all (AGENTS.md 3.5).
    #[test]
    fn sub_microsecond_delays_stay_visible() {
        assert_eq!(fmt_latency(400), "400 ns");
    }

    /// Whole values carry no decimal they do not need: the same claim, and
    /// it keeps a fixed-width column honest.
    #[test]
    fn whole_values_are_unadorned() {
        assert!(!fmt_latency(25_000).contains(".0"));
        assert!(!fmt_latency(3_000_000).contains(".0"));
    }

    /// The micro sign is U+00B5 MICRO SIGN, not the visually identical
    /// Greek small letter mu. Two codepoints that render the same are still
    /// two different characters to grep, to a test, and to a terminal.
    #[test]
    fn the_micro_sign_is_one_codepoint() {
        let rendered = fmt_latency(1_000);
        assert!(
            rendered.contains('\u{b5}'),
            "expected U+00B5 in {rendered:?}"
        );
        assert!(
            !rendered.contains('\u{3bc}'),
            "U+03BC is a Greek letter, not a unit sign: {rendered:?}"
        );
    }
}
