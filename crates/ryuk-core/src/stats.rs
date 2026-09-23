//! Rolling-window statistics: mean, stddev, and z-score spike detection.

use std::collections::VecDeque;

/// A fixed-capacity trailing window of observations.
///
/// Spike detection (PROJECT_GUIDE §1, key concept 5) is a *trailing*
/// statistical claim: an observation is compared against recent
/// history, never against global stats — otherwise a slow leak would
/// silently raise the "spiking" bar as it grows.
///
/// Usage order in a sampler loop: evaluate `z_score(next)` against the
/// window *before* `push`ing the new value. Pushing first lets a single
/// outlier inflate the window's own stddev enough to hide itself (with
/// `n` samples in the window, the largest possible z of one of them
/// against that window is `√(n−1)`).
///
/// `stddev` is the sample standard deviation (Bessel-corrected, `n−1`).
#[derive(Debug, Clone)]
pub struct RollingStats {
    window: VecDeque<f64>,
    capacity: usize,
}

impl RollingStats {
    /// Create a window holding at most `capacity` observations.
    ///
    /// A `capacity` of 0 is clamped to 1: a window that can never hold
    /// a value is never useful, and clamping keeps every method total.
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            window: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    /// Append `v`, evicting the oldest observation when at capacity.
    pub fn push(&mut self, v: f64) {
        if self.window.len() == self.capacity {
            self.window.pop_front();
        }
        self.window.push_back(v);
    }

    /// Arithmetic mean of the window; `0.0` when empty.
    pub fn mean(&self) -> f64 {
        if self.window.is_empty() {
            return 0.0;
        }
        self.window.iter().sum::<f64>() / self.window.len() as f64
    }

    /// Sample standard deviation (`n−1`); `0.0` for fewer than two
    /// observations or a constant (zero-variance) window.
    pub fn stddev(&self) -> f64 {
        let n = self.window.len();
        if n < 2 {
            return 0.0;
        }
        let mean = self.mean();
        let sum_sq: f64 = self
            .window
            .iter()
            .map(|x| {
                let d = x - mean;
                d * d
            })
            .sum();
        let variance = sum_sq / (n - 1) as f64;
        if variance <= 0.0 {
            0.0
        } else {
            variance.sqrt()
        }
    }

    /// How many standard deviations `v` lies from the window's mean
    /// (signed; positive = above the mean).
    ///
    /// A zero-variance or empty window always yields `0.0` — never
    /// `NaN` or `±inf`. On a constant baseline every observation is
    /// indistinguishable from that baseline, and downstream threshold
    /// checks (`|z| > 3.0`) must fail closed rather than being fed a
    /// `NaN` that compares false silently. The trade-off is deliberate:
    /// a *perfectly* constant process that jumps shows no spike until
    /// the window has any variance at all; real processes always do
    /// (the fixture tests inject jittered baselines for this reason).
    pub fn z_score(&self, v: f64) -> f64 {
        let sd = self.stddev();
        if sd == 0.0 {
            0.0
        } else {
            (v - self.mean()) / sd
        }
    }

    /// Number of observations currently in the window.
    pub fn len(&self) -> usize {
        self.window.len()
    }

    /// Whether the window currently holds no observations.
    pub fn is_empty(&self) -> bool {
        self.window.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checklist: constant sequence → stddev is 0, z_score of any value
    /// in it is 0 (zero-variance rule: 0.0, not NaN/inf).
    #[test]
    fn constant_sequence_has_zero_stddev_and_zero_z() {
        let mut stats = RollingStats::new(8);
        for _ in 0..8 {
            stats.push(400.0);
        }
        assert_eq!(stats.mean(), 400.0);
        assert_eq!(stats.stddev(), 0.0);
        assert_eq!(stats.z_score(400.0), 0.0);
        // The zero-variance rule is unconditional: even a wildly
        // different value must not produce inf/NaN.
        let z = stats.z_score(420.0);
        assert_eq!(z, 0.0);
        assert!(!z.is_nan() && z.is_finite());
    }

    /// Checklist: injected single outlier → z_score exceeds 3.0 for the
    /// outlier only. Baseline carries real jitter — a perfectly
    /// constant baseline is covered by the zero-variance test above.
    /// Evaluated against the window *before* pushing the outlier, per
    /// the trailing-window usage documented on `RollingStats`.
    #[test]
    fn single_outlier_z_exceeds_three_only_for_the_outlier() {
        let baseline = [100.0, 101.0, 99.0, 100.0, 101.0, 99.0, 100.0, 100.0];
        let mut stats = RollingStats::new(64);
        for &v in &baseline {
            stats.push(v);
        }
        for &v in &baseline {
            let z = stats.z_score(v);
            assert!(
                z.abs() <= 3.0,
                "baseline value {v} flagged as spike (z={z})"
            );
        }
        let outlier_z = stats.z_score(110.0);
        assert!(
            outlier_z > 3.0,
            "outlier z={outlier_z} should exceed 3.0 against the jittered baseline"
        );
    }

    /// Checklist: push evicts oldest when at capacity.
    #[test]
    fn push_evicts_oldest_when_at_capacity() {
        let mut stats = RollingStats::new(3);
        stats.push(1.0);
        stats.push(2.0);
        stats.push(3.0);
        stats.push(4.0); // evicts 1.0
        assert_eq!(stats.len(), 3);
        assert_eq!(stats.mean(), (2.0 + 3.0 + 4.0) / 3.0);
    }

    /// All methods must be total on an empty window — the sampler may
    /// call them before the first push.
    #[test]
    fn empty_window_is_total() {
        let stats = RollingStats::new(4);
        assert!(stats.is_empty());
        assert_eq!(stats.mean(), 0.0);
        assert_eq!(stats.stddev(), 0.0);
        assert_eq!(stats.z_score(123.0), 0.0);
    }

    /// Sanity: a linear ramp's mean sits at the center and z-scores are
    /// correctly signed at both ends.
    #[test]
    fn ramp_mean_stddev_and_signed_z() {
        let mut stats = RollingStats::new(5);
        for v in [1.0, 2.0, 3.0, 4.0, 5.0] {
            stats.push(v);
        }
        assert_eq!(stats.mean(), 3.0);
        // sample stddev of 1..=5: sqrt(2.5) ≈ 1.5811
        assert!((stats.stddev() - 2.5f64.sqrt()).abs() < 1e-9);
        assert!(stats.z_score(5.0) > 1.0);
        assert!(stats.z_score(1.0) < -1.0);
    }
}
