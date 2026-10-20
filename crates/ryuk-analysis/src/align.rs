//! Aligning two runs over the stretch of run-relative time they share.
//!
//! A comparison between two finished runs buckets each side over its own
//! span, so "12%→28% of run" means the same *fraction* of each run's life.
//! That is a defensible default — but it breaks down the moment one side
//! is a live session, because a live run's life is not finished and the
//! viewer's window does not start at the beginning of it.
//!
//! Two things shorten a live side's coverage:
//!
//! - The viewer connects *mid-run*. Everything before the connection is
//!   history the viewer never saw.
//! - The window is bounded. Once it fills, the oldest samples are
//!   evicted, and the count of what was dropped is evidence about the
//!   viewer, not about the run.
//!
//! Comparing that partial window against a whole stored run without
//! saying so would align the live run's *start* with the baseline's
//! start and call it the same stretch of life — a comparison of two
//! different stretches, presented as one. This module makes the overlap
//! explicit instead: both sides are cut to the run-relative interval
//! they both observed, and the interval is reported so the caller can
//! state what it covered.
//!
//! The alignment axis is *elapsed time since each run's own start*, not
//! wall-clock time. Two runs on different boots share no wall clock, and
//! two runs on the same machine rarely start together; elapsed-since-start
//! is the one axis that means the same thing on both sides.

use std::ops::Range;

use crate::timeline::TimelinePoint;

/// One side of a run-relative comparison.
#[derive(Debug, Clone, PartialEq)]
pub struct RunSide {
    /// The run's points, in capture order.
    pub points: Vec<TimelinePoint>,
    /// The run's start on its own monotonic clock: the origin every
    /// run-relative time on this side is measured from.
    ///
    /// Each side carries its own origin, so two runs recorded on
    /// different boots — whose absolute timestamps have nothing to do
    /// with each other — still line up on "how far into the run was
    /// this".
    pub origin_nanos: u64,
}

impl RunSide {
    /// A side whose points are measured from the given origin.
    pub fn new(points: Vec<TimelinePoint>, origin_nanos: u64) -> Self {
        Self {
            points,
            origin_nanos,
        }
    }

    /// Run-relative elapsed time of a point, in nanoseconds.
    fn elapsed(&self, point: &TimelinePoint) -> u64 {
        point.timestamp.as_nanos().saturating_sub(self.origin_nanos)
    }

    /// Run-relative time of the first observation held.
    ///
    /// Nonzero when the observer joined late or the window dropped
    /// earlier samples: the run's life is longer than these points show,
    /// and the difference is the viewer's, not the run's.
    pub fn observed_from_nanos(&self) -> Option<u64> {
        self.points.first().map(|point| self.elapsed(point))
    }

    /// Run-relative time of the last observation held.
    pub fn observed_to_nanos(&self) -> Option<u64> {
        self.points.last().map(|point| self.elapsed(point))
    }

    /// How much run-relative time the held observations span.
    pub fn observed_span_nanos(&self) -> u64 {
        match (self.observed_from_nanos(), self.observed_to_nanos()) {
            (Some(from), Some(to)) => to.saturating_sub(from),
            _ => 0,
        }
    }

    /// How much of the run is known: from the run's start to the last
    /// observation held.
    ///
    /// This is the run's *life so far*, not the window in view. A live
    /// viewer that connected ten minutes into a run knows ten minutes of
    /// it; the rest existed but was never seen. Coverage is stated
    /// against this number, so the reader can tell "we compared a
    /// tenth of the run" from "we compared all of it".
    pub fn known_span_nanos(&self) -> u64 {
        self.observed_to_nanos().unwrap_or(0)
    }
}

/// The stretch of run-relative time two sides both observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SharedWindow {
    /// Nanoseconds from the run's start.
    pub start_nanos: u64,
    /// Nanoseconds from the run's start, exclusive.
    pub end_nanos: u64,
}

impl SharedWindow {
    /// How long the shared stretch is.
    pub fn duration_nanos(&self) -> u64 {
        self.end_nanos.saturating_sub(self.start_nanos)
    }
}

/// Why two sides cannot be compared over a shared window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoSharedWindow {
    /// One side has no points at all.
    Empty,
    /// The sides' observed lives do not overlap.
    NoOverlap,
}

/// Two sides cut to the interval they both observed.
#[derive(Debug, Clone, PartialEq)]
pub struct Aligned {
    /// The baseline's points inside the window, with `elapsed_nanos`
    /// rebased onto the baseline's own start.
    pub baseline: Vec<TimelinePoint>,
    /// The comparison side's points inside the window, with
    /// `elapsed_nanos` rebased onto that run's own start.
    pub comparison: Vec<TimelinePoint>,
    /// The interval both sides cover.
    pub window: SharedWindow,
    /// Index range into the baseline's original points that the window
    /// covers, so a caller can map back to what it showed.
    pub baseline_range: Range<usize>,
    /// Index range into the comparison side's original points.
    pub comparison_range: Range<usize>,
    /// Fraction of the baseline's life the window covers.
    pub baseline_coverage: f64,
    /// Fraction of the comparison side's life the window covers.
    pub comparison_coverage: f64,
}

/// Cut both sides to the run-relative interval they both observed.
///
/// The window is the overlap of the two observed lives, so it starts
/// wherever the later observer joined and ends wherever the earlier
/// observation stopped. Both sides keep only points inside it, and their
/// `elapsed_nanos` are rebased onto each run's own start so that a rate
/// computed over them is a rate over that run.
///
/// `Err` when there is nothing to compare: an empty side, or two runs
/// whose observed lives do not meet. Absence is reported, never papered
/// over with a zero-length comparison.
pub fn align(baseline: &RunSide, comparison: &RunSide) -> Result<Aligned, NoSharedWindow> {
    if baseline.points.is_empty() || comparison.points.is_empty() {
        return Err(NoSharedWindow::Empty);
    }
    let base_from = baseline.observed_from_nanos().unwrap_or(0);
    let base_to = baseline.observed_to_nanos().unwrap_or(0);
    let cmp_from = comparison.observed_from_nanos().unwrap_or(0);
    let cmp_to = comparison.observed_to_nanos().unwrap_or(0);
    let start = base_from.max(cmp_from);
    let end = base_to.min(cmp_to);
    if end <= start {
        return Err(NoSharedWindow::NoOverlap);
    }
    let (base_slice, base_range) = slice(baseline, start, end);
    let (cmp_slice, cmp_range) = slice(comparison, start, end);
    if base_slice.is_empty() || cmp_slice.is_empty() {
        return Err(NoSharedWindow::NoOverlap);
    }
    let duration = end - start;
    Ok(Aligned {
        baseline: base_slice,
        comparison: cmp_slice,
        window: SharedWindow {
            start_nanos: start,
            end_nanos: end,
        },
        baseline_range: base_range,
        comparison_range: cmp_range,
        baseline_coverage: coverage(duration, baseline.known_span_nanos()),
        comparison_coverage: coverage(duration, comparison.known_span_nanos()),
    })
}

fn coverage(window: u64, observed: u64) -> f64 {
    if observed == 0 {
        0.0
    } else {
        window as f64 / observed as f64
    }
}

/// Keep the points inside `[start, end)`, rebased onto the run's start.
fn slice(side: &RunSide, start: u64, end: u64) -> (Vec<TimelinePoint>, Range<usize>) {
    let mut kept = Vec::new();
    let mut range = 0..0;
    for (index, point) in side.points.iter().enumerate() {
        let elapsed = side.elapsed(point);
        if elapsed < start || elapsed >= end {
            continue;
        }
        if kept.is_empty() {
            range.start = index;
        }
        range.end = index + 1;
        let mut rebased = *point;
        rebased.elapsed_nanos = elapsed;
        kept.push(rebased);
    }
    (kept, range)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryuk_core::time::MonotonicTimestamp;

    fn point(nanos: u64) -> TimelinePoint {
        TimelinePoint {
            timestamp: MonotonicTimestamp::from_nanos(nanos),
            elapsed_nanos: nanos,
            cpu_ticks: None,
            cpu_percent: Some(1.0),
            rss_bytes: Some(10),
            pss_bytes: None,
            context_switch_delta: None,
            io_read_delta: None,
            io_write_delta: None,
        }
    }

    /// A run observed from its own start.
    fn side(count: u64) -> RunSide {
        RunSide::new((0..count).map(point).collect(), 0)
    }

    /// A run whose first observation is `age` nanoseconds in.
    fn window(count: u64, age: u64) -> RunSide {
        RunSide::new((age..age + count).map(point).collect(), 0)
    }

    #[test]
    fn a_late_observer_aligns_to_the_overlap_not_to_the_start() {
        let baseline = side(10);
        // The live viewer joined after five seconds had already passed.
        let live = window(5, 5);
        let aligned = align(&baseline, &live).expect("the sides overlap");
        assert_eq!(aligned.window.start_nanos, 5);
        assert_eq!(aligned.window.end_nanos, 9);
        assert_eq!(aligned.baseline.len(), 4);
        assert_eq!(aligned.comparison.len(), 4);
        // The baseline's points keep their own run-relative time.
        assert_eq!(aligned.baseline[0].elapsed_nanos, 5);
        // The index ranges map back to what each side showed.
        assert_eq!(aligned.baseline_range, 5..9);
        assert_eq!(aligned.comparison_range, 0..4);
    }

    #[test]
    fn the_window_ends_where_the_shorter_observation_stopped() {
        let baseline = side(20);
        let live = window(8, 0);
        let aligned = align(&baseline, &live).expect("the sides overlap");
        assert_eq!(aligned.window.end_nanos, 7);
        assert_eq!(aligned.baseline.len(), 7);
        assert_eq!(aligned.comparison.len(), 7);
        // The baseline is only partly covered by the comparison.
        assert!((aligned.baseline_coverage - 7.0 / 19.0).abs() < 1e-9);
        assert!((aligned.comparison_coverage - 1.0).abs() < 1e-9);
    }

    #[test]
    fn coverage_is_stated_against_the_life_not_against_the_window() {
        // The viewer joined ten minutes into a run and has seen three
        // minutes of it. The comparison covers three minutes of a
        // thirteen-minute life — the ten minutes before the viewer
        // arrived were never seen, and coverage must say so.
        let baseline = side(100);
        let live = window(3, 10);
        let aligned = align(&baseline, &live).expect("the sides overlap");
        assert_eq!(aligned.window.start_nanos, 10);
        assert_eq!(aligned.window.end_nanos, 12);
        assert!((aligned.comparison_coverage - 2.0 / 12.0).abs() < 1e-9);
    }

    #[test]
    fn sides_that_never_meet_are_reported_not_compared() {
        let baseline = side(5);
        let live = window(5, 10);
        assert_eq!(align(&baseline, &live), Err(NoSharedWindow::NoOverlap));
    }

    #[test]
    fn an_empty_side_has_no_comparison() {
        let baseline = side(5);
        let empty = RunSide::new(Vec::new(), 0);
        assert_eq!(align(&baseline, &empty), Err(NoSharedWindow::Empty));
        assert_eq!(align(&empty, &baseline), Err(NoSharedWindow::Empty));
    }

    #[test]
    fn runs_on_different_origins_still_line_up() {
        // Two runs whose absolute timestamps share nothing: the second
        // starts on a different clock base entirely.
        let baseline = RunSide::new((1_000..1_010).map(point).collect(), 1_000);
        let live = RunSide::new((500_000..500_005).map(point).collect(), 500_000);
        let aligned = align(&baseline, &live).expect("the sides overlap");
        assert_eq!(aligned.window.start_nanos, 0);
        assert_eq!(aligned.window.end_nanos, 4);
    }
}
