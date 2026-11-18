//! An explicit policy for streaming anomaly detection, and the detector
//! that applies it to observations as they arrive.
//!
//! The offline analysis in [`crate::anomaly`] compares whole windows after
//! a run has ended. An adaptive observer has to decide while the run is
//! still going, from a single sample at a time. This module does that, and
//! keeps three rules that the offline path cannot enforce for it:
//!
//! 1. **Every threshold is explicit.** There are no constants buried in
//!    the detector. A caller picks a policy (or writes its own), so the
//!    cost of a false positive is a decision, not an accident.
//! 2. **Absence is not zero.** A sample with no CPU ticks contributes no
//!    CPU observation; a detector never invents a value to keep its
//!    history full (AGENTS.md §3.5).
//! 3. **A constant baseline is still a baseline.** `RollingStats::z_score`
//!    is zero for a zero-variance window — correct for a spike score, but
//!    it would hide a step change from an otherwise flat process. When
//!    there is no variance to divide by, the detector reports a relative
//!    jump with no z-score rather than silently scoring zero.
//!
//! The detector emits [`AnomalyMarker`]s; it does not change collection.
//! Preservation and cadence decisions belong to later stages and must
//! consume these markers, not duplicate the detection.

use ryuk_core::sample::RawSample;
use ryuk_core::stats::RollingStats;
use ryuk_core::time::MonotonicTimestamp;
use serde::{Deserialize, Serialize};

use crate::anomaly::{AnomalyMarker, AnomalyMetric, EvidenceRange};

/// The thresholds a streaming detector applies.
///
/// Named fields, all public: a policy is a value the operator can inspect
/// and record, not a private constant in the sampling loop.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AnomalyPolicy {
    /// How many prior observations the rolling baseline holds.
    pub history_len: usize,
    /// Minimum baseline size before the detector may fire. A run's first
    /// few ticks are not evidence of what is normal for it.
    pub min_history: usize,
    /// Absolute z-score at or above which a metric is an excursion.
    pub z_threshold: f64,
    /// Relative change, in percent, that counts as a step when the
    /// baseline has zero variance and no z-score can be computed.
    pub constant_jump_percent: f64,
    /// Seconds of history before an excursion to keep when its evidence
    /// range is recorded. The range is metadata; no extra samples are
    /// collected here.
    pub preserve_before_secs: f64,
    /// Seconds after an excursion to keep in its evidence range.
    pub preserve_after_secs: f64,
}

impl AnomalyPolicy {
    /// A documented, conservative starting policy.
    ///
    /// This is a *named choice*, not a hidden default inside the detector:
    /// a caller selects it, and every value is visible and overridable.
    pub fn balanced() -> Self {
        Self {
            history_len: 60,
            min_history: 8,
            z_threshold: 3.0,
            constant_jump_percent: 25.0,
            preserve_before_secs: 5.0,
            preserve_after_secs: 5.0,
        }
    }

    /// Whether the policy is usable. An unusable policy makes the
    /// detector emit nothing rather than panic or guess.
    pub fn is_valid(&self) -> bool {
        self.history_len >= 2
            && self.min_history >= 2
            && self.z_threshold.is_finite()
            && self.z_threshold > 0.0
            && self.constant_jump_percent.is_finite()
            && self.constant_jump_percent > 0.0
            && self.preserve_before_secs.is_finite()
            && self.preserve_before_secs >= 0.0
            && self.preserve_after_secs.is_finite()
            && self.preserve_after_secs >= 0.0
    }
}

/// Stateful detector fed one observation at a time.
#[derive(Debug, Clone)]
pub struct StreamingDetector {
    policy: AnomalyPolicy,
    clock_ticks_per_second: u64,
    previous: Option<RawSample>,
    cpu: RollingStats,
    rss: RollingStats,
    ctxsw: RollingStats,
}

impl StreamingDetector {
    /// Start a detector with `policy`.
    ///
    /// `clock_ticks_per_second` is the producer's `CLK_TCK`, not the
    /// viewer's: a viewer on another machine must not reinterpret the
    /// target's counters.
    pub fn new(policy: AnomalyPolicy, clock_ticks_per_second: u64) -> Self {
        let capacity = policy.history_len.max(1);
        Self {
            policy,
            clock_ticks_per_second,
            previous: None,
            cpu: RollingStats::new(capacity),
            rss: RollingStats::new(capacity),
            ctxsw: RollingStats::new(capacity),
        }
    }

    /// The policy in force, for reporting alongside any marker.
    pub fn policy(&self) -> AnomalyPolicy {
        self.policy
    }

    /// Observe one sample and return any excursions it produced.
    ///
    /// A metric is evaluated against the history *before* this value is
    /// added, so one outlier cannot inflate its own baseline (see
    /// [`RollingStats`]'s ordering rule).
    pub fn observe(&mut self, sample: &RawSample) -> Vec<AnomalyMarker> {
        let mut markers = Vec::new();
        if !self.policy.is_valid() || self.clock_ticks_per_second == 0 {
            self.previous = Some(*sample);
            return markers;
        }

        let mut observed_cpu = None;
        let mut observed_ctxsw = None;
        if let Some(previous) = self.previous {
            let elapsed = sample
                .timestamp
                .as_nanos()
                .saturating_sub(previous.timestamp.as_nanos());
            if elapsed > 0 {
                if let (Some(now), Some(before)) = (sample.cpu_ticks, previous.cpu_ticks) {
                    let ticks = now.saturating_sub(before) as f64;
                    let secs = elapsed as f64 / 1_000_000_000.0;
                    let percent = ticks / self.clock_ticks_per_second as f64 / secs * 100.0;
                    if percent.is_finite() && percent >= 0.0 {
                        observed_cpu = Some(percent);
                    }
                }
                let switches = |value: &RawSample| -> Option<u64> {
                    value
                        .voluntary_ctxsw?
                        .checked_add(value.nonvoluntary_ctxsw?)
                };
                if let (Some(now), Some(before)) = (switches(sample), switches(&previous)) {
                    let delta = now.saturating_sub(before) as f64;
                    let secs = elapsed as f64 / 1_000_000_000.0;
                    let rate = delta / secs;
                    if rate.is_finite() && rate >= 0.0 {
                        observed_ctxsw = Some(rate);
                    }
                }
            }
        }
        let observed_rss = sample.rss_bytes.map(|bytes| bytes as f64);

        if let Some(value) = observed_cpu {
            self.evaluate(
                &mut markers,
                AnomalyMetric::CpuMeanPercent,
                value,
                sample.timestamp,
                &self.cpu,
            );
            self.cpu.push(value);
        }
        if let Some(value) = observed_rss {
            self.evaluate(
                &mut markers,
                AnomalyMetric::RssLastBytes,
                value,
                sample.timestamp,
                &self.rss,
            );
            self.rss.push(value);
        }
        if let Some(value) = observed_ctxsw {
            self.evaluate(
                &mut markers,
                AnomalyMetric::ContextSwitchesPerSecond,
                value,
                sample.timestamp,
                &self.ctxsw,
            );
            self.ctxsw.push(value);
        }

        self.previous = Some(*sample);
        markers
    }

    /// Evaluate one metric against its pre-observation history.
    fn evaluate(
        &self,
        markers: &mut Vec<AnomalyMarker>,
        metric: AnomalyMetric,
        observed: f64,
        timestamp: MonotonicTimestamp,
        history: &RollingStats,
    ) {
        if !observed.is_finite() || history.len() < self.policy.min_history {
            return;
        }
        let expected = history.mean();
        let relative = (expected != 0.0)
            .then_some((observed - expected) / expected * 100.0)
            .filter(|value| value.is_finite());

        let z_score = if history.stddev() == 0.0 {
            // No variance means no score. A step away from a constant
            // baseline is still worth reporting, but it is honestly
            // reported as a relative jump, not as a fabricated sigma.
            let jumped = (observed - expected).abs() > f64::EPSILON
                && relative.is_some_and(|value| value.abs() >= self.policy.constant_jump_percent);
            if jumped {
                markers.push(AnomalyMarker {
                    metric,
                    range: EvidenceRange {
                        start: timestamp,
                        end: timestamp,
                    },
                    observed,
                    expected,
                    relative_percent: relative,
                    z_score: None,
                });
            }
            return;
        } else {
            Some(history.z_score(observed))
        };

        if z_score.is_some_and(|score| score.abs() >= self.policy.z_threshold) {
            markers.push(AnomalyMarker {
                metric,
                range: EvidenceRange {
                    start: timestamp,
                    end: timestamp,
                },
                observed,
                expected,
                relative_percent: relative,
                z_score,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(nanos: u64, cpu: Option<u64>, rss: Option<u64>, ctxsw: Option<u64>) -> RawSample {
        RawSample {
            timestamp: MonotonicTimestamp::from_nanos(nanos),
            tick: 0,
            cpu_ticks: cpu,
            rss_bytes: rss,
            pss_bytes: None,
            voluntary_ctxsw: ctxsw,
            nonvoluntary_ctxsw: ctxsw.map(|_| 0),
            io_read_bytes: None,
            io_write_bytes: None,
            io_rchar_bytes: None,
            io_wchar_bytes: None,
        }
    }

    fn policy() -> AnomalyPolicy {
        AnomalyPolicy {
            history_len: 8,
            min_history: 3,
            z_threshold: 2.0,
            constant_jump_percent: 25.0,
            preserve_before_secs: 0.0,
            preserve_after_secs: 0.0,
        }
    }

    #[test]
    fn a_spike_after_a_stable_baseline_is_detected() {
        let mut detector = StreamingDetector::new(policy(), 100);
        let mut markers = Vec::new();
        // At CLK_TCK=100, one tick per 100ms is a 10% baseline.
        for i in 0..10 {
            markers.extend(detector.observe(&sample(
                i * 100_000_000,
                Some(i),
                Some(1_000),
                Some(0),
            )));
        }
        assert!(markers.is_empty(), "a flat run must not fire: {markers:?}");
        // Ten ticks in 100ms is a CPU-bound step to 100%.
        markers.extend(detector.observe(&sample(10 * 100_000_000, Some(19), Some(1_000), Some(0))));
        assert!(
            markers
                .iter()
                .any(|m| m.metric == AnomalyMetric::CpuMeanPercent),
            "a CPU jump must be reported: {markers:?}"
        );
    }

    #[test]
    fn absent_metrics_are_never_treated_as_zero() {
        let mut detector = StreamingDetector::new(policy(), 100);
        let mut markers = Vec::new();
        // No CPU ticks on any sample: no CPU observation can be derived,
        // so no CPU marker may be invented.
        for i in 0..12 {
            markers.extend(detector.observe(&sample(i * 100_000_000, None, Some(1_000 + i), None)));
        }
        assert!(
            markers
                .iter()
                .all(|m| m.metric != AnomalyMetric::CpuMeanPercent),
            "absent CPU must not become a zero baseline: {markers:?}"
        );
        assert!(
            markers
                .iter()
                .all(|m| m.metric != AnomalyMetric::ContextSwitchesPerSecond),
            "absent context switches must not become a zero baseline: {markers:?}"
        );
    }

    #[test]
    fn a_step_from_a_constant_baseline_has_no_fabricated_z_score() {
        let mut detector = StreamingDetector::new(policy(), 100);
        let mut markers = Vec::new();
        for i in 0..6 {
            markers.extend(detector.observe(&sample(
                i * 100_000_000,
                Some(i * 10),
                Some(1_000),
                Some(0),
            )));
        }
        assert!(markers.is_empty(), "{markers:?}");
        // RSS jumps from a perfectly flat 1000 to 5000: there is no
        // variance to compute a z-score from, but it is a real step.
        markers.extend(detector.observe(&sample(6 * 100_000_000, Some(60), Some(5_000), Some(0))));
        let rss = markers
            .iter()
            .find(|m| m.metric == AnomalyMetric::RssLastBytes)
            .expect("a step from a flat baseline must be reported");
        assert_eq!(rss.z_score, None, "no variance means no sigma");
        assert!(rss.relative_percent.is_some_and(|value| value > 100.0));
    }

    #[test]
    fn the_detector_waits_for_enough_history() {
        let mut detector = StreamingDetector::new(policy(), 100);
        let markers = detector.observe(&sample(100_000_000, Some(1_000), Some(9_000), Some(1)));
        assert!(
            markers.is_empty(),
            "a wild first observation is not yet an anomaly: {markers:?}"
        );
        assert_eq!(detector.policy(), policy());
    }

    #[test]
    fn an_invalid_policy_never_fires() {
        let mut invalid = policy();
        invalid.z_threshold = 0.0;
        let mut detector = StreamingDetector::new(invalid, 100);
        let mut markers = Vec::new();
        for i in 0..20 {
            markers.extend(detector.observe(&sample(
                i * 100_000_000,
                Some(i * 10),
                Some(1_000),
                Some(0),
            )));
        }
        assert!(markers.is_empty(), "an unusable policy fails closed");
    }
}
