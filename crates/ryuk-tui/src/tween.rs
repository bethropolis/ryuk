//! Hand-rolled tweening: values glide, data never does.
//!
//! A [`Tween`] interpolates between two *real* values over a bounded
//! duration with an easing curve. No dependency: at two curves and one
//! struct, a crate would be decoration. What this deliberately cannot do is
//! animate toward a point that does not exist yet — callers feed it old and
//! new measurements, and it snaps when the source goes absent.

use std::time::{Duration, Instant};

/// Fast start, gentle landing: 150 ms of ease-out reads as motion without
/// overshooting into a value that was never measured.
pub fn ease_out(t: f64) -> f64 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(2)
}

/// A number gliding from one real value to another.
#[derive(Debug, Clone)]
pub struct Tween {
    from: f64,
    to: f64,
    started: Instant,
    duration: Duration,
}

impl Tween {
    pub fn new(from: f64, to: f64, duration: Duration) -> Self {
        Self {
            from,
            to,
            started: Instant::now(),
            duration,
        }
    }

    /// Current value at `now`. Clamped to `to` once the duration lapses, so
    /// a stalled frame never leaves a number stranded between realities.
    pub fn value_at(&self, now: Instant) -> f64 {
        if self.duration.is_zero() {
            return self.to;
        }
        let elapsed = now.saturating_duration_since(self.started);
        if elapsed >= self.duration {
            return self.to;
        }
        let t = elapsed.as_secs_f64() / self.duration.as_secs_f64();
        self.from + (self.to - self.from) * ease_out(t)
    }

    /// Whether any motion remains. The event loop's frame-rate choice reads
    /// this: no live tween, no fast polling.
    pub fn active_at(&self, now: Instant) -> bool {
        !self.duration.is_zero() && now.saturating_duration_since(self.started) < self.duration
    }

    pub fn target(&self) -> f64 {
        self.to
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tween_starts_at_from_and_lands_on_to() {
        let start = Instant::now();
        let tween = Tween {
            from: 10.0,
            to: 20.0,
            started: start,
            duration: Duration::from_millis(100),
        };
        assert_eq!(tween.value_at(start), 10.0);
        assert_eq!(
            tween.value_at(start + Duration::from_secs(10)),
            20.0,
            "a lapsed tween is its target, not an extrapolation"
        );
    }

    #[test]
    fn tween_never_leaves_the_interval() {
        let start = Instant::now();
        let tween = Tween {
            from: 20.0,
            to: 10.0,
            started: start,
            duration: Duration::from_millis(150),
        };
        for millis in [0, 10, 75, 149] {
            let value = tween.value_at(start + Duration::from_millis(millis));
            assert!(
                (10.0..=20.0).contains(&value),
                "interpolation must stay between two real values: {value}"
            );
        }
    }

    #[test]
    fn zero_duration_snaps() {
        let tween = Tween::new(1.0, 2.0, Duration::ZERO);
        assert_eq!(tween.value_at(Instant::now()), 2.0);
        assert!(!tween.active_at(Instant::now()));
    }

    #[test]
    fn activity_ends_with_the_duration() {
        let start = Instant::now();
        let tween = Tween {
            from: 0.0,
            to: 1.0,
            started: start,
            duration: Duration::from_millis(150),
        };
        assert!(tween.active_at(start));
        assert!(!tween.active_at(start + Duration::from_millis(150)));
    }
}
