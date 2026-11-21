//! Comparing a run against a pinned baseline.
//!
//! Two bases, because two questions.
//!
//! **Two complete runs** are compared over the same *fraction* of each
//! run's own span. Runs rarely share a duration, so "the first quarter
//! of each run" is the stretch that corresponds — the first quarter of a
//! ten-minute run and the first quarter of an hour-long run are the same
//! phase of the same workload.
//!
//! **A live run** cannot be compared that way. Its span is not its life:
//! it is however long the viewer has been watching, it grows every
//! second, and the run has not ended, so its total length is not yet a
//! fact. A live run is therefore compared over the *elapsed stretch of
//! run time both sides covered* — the live run's minute five against the
//! baseline's minute five.
//!
//! The comparison says which basis it used and how much of each run it
//! actually looked at, because "the baseline diverged here" means
//! something different when the comparison only looked at a third of the
//! baseline's life.

use ryuk_analysis::comparability::{Comparability, assess};
use ryuk_analysis::{
    DivergenceRegion, MeasurementDelta, NoSharedWindow, RunSide, TimelinePoint, WindowComparison,
    align, compare_window, detect_divergence, detect_window_divergence,
};
use ryuk_storage::SessionMeta;

/// Which stretch of each run the comparison covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Basis {
    /// The same fraction of each run's own span. For two complete runs.
    Proportional,
    /// The elapsed stretch of run time both sides observed. For a run
    /// that is still going, or that the viewer joined late.
    ElapsedWindow,
}

impl Basis {
    /// One line naming the basis, for the reader.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Proportional => "same fraction of each run's own span",
            Self::ElapsedWindow => "elapsed run time both sides covered",
        }
    }
}

/// One metric's difference between the two sides.
#[derive(Debug, Clone, Copy)]
pub struct MetricDelta {
    /// What the metric is.
    pub name: &'static str,
    /// The difference, when both sides have the metric. `None` means one
    /// side never collected it, which is not the same as a zero.
    pub delta: Option<MeasurementDelta>,
}

/// The comparison of a run against a pinned baseline.
#[derive(Debug, Clone)]
pub struct Comparison {
    /// Which stretch of each run the comparison covers.
    pub basis: Basis,
    /// Human label of the baseline run.
    pub baseline_label: String,
    /// Human label of the compared run.
    pub current_label: String,
    /// Whether the compared run is still recording.
    pub current_is_live: bool,
    /// The stretch of run time the comparison covered, in nanoseconds
    /// from the compared run's own start.
    pub window_start_nanos: u64,
    /// The end of that stretch.
    pub window_end_nanos: u64,
    /// The compared run's own start, on the compared run's clock.
    pub current_origin_nanos: u64,
    /// Fraction of the baseline's life the comparison covered.
    pub baseline_coverage: f64,
    /// Fraction of the compared run's life the comparison covered.
    pub current_coverage: f64,
    /// Per-metric differences over the compared stretch.
    pub metrics: Vec<MetricDelta>,
    /// Regions of divergence, largest first.
    pub regions: Vec<DivergenceRegion>,
    /// How trustworthy the comparison is, and why.
    pub comparability: Comparability,
}

impl Comparison {
    /// The index in `points` where a region begins.
    ///
    /// The two bases place a region differently: a proportional region
    /// is a fraction of the run's points, while an elapsed-window
    /// region names a moment in the run's own clock. Both land on an
    /// observed point — never on an interpolated one.
    pub fn region_index(
        &self,
        points: &[TimelinePoint],
        region: &DivergenceRegion,
    ) -> Option<usize> {
        if points.is_empty() {
            return None;
        }
        match self.basis {
            Basis::Proportional => {
                let last = points.len() - 1;
                Some(((region.frac_start.clamp(0.0, 1.0) * last as f64).round() as usize).min(last))
            }
            Basis::ElapsedWindow => {
                let target = self.region_start_nanos(region);
                // The points carry absolute timestamps, so the run-relative
                // moment is found against the run's own origin rather
                // than against the window's first point.
                let at = points.partition_point(|point| {
                    point
                        .timestamp
                        .as_nanos()
                        .saturating_sub(self.current_origin_nanos)
                        < target
                });
                if at >= points.len() {
                    return Some(points.len() - 1);
                }
                if at > 0 {
                    let before = points[at - 1]
                        .timestamp
                        .as_nanos()
                        .saturating_sub(self.current_origin_nanos);
                    let after = points[at]
                        .timestamp
                        .as_nanos()
                        .saturating_sub(self.current_origin_nanos);
                    if target.saturating_sub(before) < after.saturating_sub(target) {
                        return Some(at - 1);
                    }
                }
                Some(at)
            }
        }
    }

    /// How long the compared stretch is.
    pub fn window_span_nanos(&self) -> u64 {
        self.window_end_nanos
            .saturating_sub(self.window_start_nanos)
    }

    /// The run-relative moment at which a region begins.
    ///
    /// A region's fraction is a fraction of the compared stretch, and
    /// the stretch sits on the compared run's clock, so the fraction
    /// names a moment in it.
    pub fn region_start_nanos(&self, region: &DivergenceRegion) -> u64 {
        self.window_start_nanos
            .saturating_add((region.frac_start * self.window_span_nanos() as f64) as u64)
    }

    /// The run-relative moment at which a region ends.
    pub fn region_end_nanos(&self, region: &DivergenceRegion) -> u64 {
        self.window_start_nanos
            .saturating_add((region.frac_end * self.window_span_nanos() as f64) as u64)
    }
}

/// Compare a live run against a stored baseline, over the stretch of
/// run time both sides observed.
///
/// `Err` when the two sides have nothing in common to compare — an
/// empty side, or two runs whose observed lives do not meet. That is
/// reported rather than papered over with an empty comparison that
/// would read as "they are the same".
pub fn compare_live(
    baseline: &RunSide,
    current: &RunSide,
    baseline_meta: &SessionMeta,
    current_meta: &SessionMeta,
) -> Result<Comparison, NoSharedWindow> {
    let aligned = align(baseline, current)?;
    let divergence = detect_window_divergence(
        &aligned.baseline,
        &aligned.comparison,
        aligned.window.start_nanos,
        aligned.window.end_nanos,
    );
    let metrics = compare_window(&aligned.baseline, &aligned.comparison);
    Ok(Comparison {
        basis: Basis::ElapsedWindow,
        baseline_label: baseline_meta.label(),
        current_label: current_meta.label(),
        current_is_live: current_meta.monotonic_end_nanos.is_none(),
        window_start_nanos: aligned.window.start_nanos,
        window_end_nanos: aligned.window.end_nanos,
        current_origin_nanos: current.origin_nanos,
        baseline_coverage: aligned.baseline_coverage,
        current_coverage: aligned.comparison_coverage,
        metrics: window_metrics(&metrics),
        regions: divergence.regions,
        comparability: assess(baseline_meta, current_meta),
    })
}

/// Compare two complete runs over the same fraction of each run's span.
///
/// This is the basis the CLI's `diff` uses, so the two surfaces say the
/// same thing about the same pair.
pub fn compare_stored(
    baseline_points: &[TimelinePoint],
    current_points: &[TimelinePoint],
    baseline_meta: &SessionMeta,
    current_meta: &SessionMeta,
) -> Comparison {
    let divergence = detect_divergence(baseline_points, current_points);
    let metrics = compare_window(baseline_points, current_points);
    let span = current_points
        .last()
        .map(|point| point.elapsed_nanos)
        .unwrap_or(0);
    Comparison {
        basis: Basis::Proportional,
        baseline_label: baseline_meta.label(),
        current_label: current_meta.label(),
        current_is_live: current_meta.monotonic_end_nanos.is_none(),
        window_start_nanos: 0,
        window_end_nanos: span,
        current_origin_nanos: 0,
        baseline_coverage: 1.0,
        current_coverage: 1.0,
        metrics: window_metrics(&metrics),
        regions: divergence.map(|report| report.regions).unwrap_or_default(),
        comparability: assess(baseline_meta, current_meta),
    }
}

/// The window's per-metric differences, named for the reader.
fn window_metrics(metrics: &WindowComparison) -> Vec<MetricDelta> {
    vec![
        MetricDelta {
            name: "CPU mean",
            delta: metrics.cpu_mean_percent,
        },
        MetricDelta {
            name: "RSS mean",
            delta: metrics.rss_mean_bytes,
        },
        MetricDelta {
            name: "Ctx switch",
            delta: metrics.ctxsw_per_second,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryuk_core::time::MonotonicTimestamp;

    fn point(nanos: u64, cpu: f64) -> TimelinePoint {
        TimelinePoint {
            timestamp: MonotonicTimestamp::from_nanos(nanos),
            elapsed_nanos: nanos,
            cpu_ticks: None,
            cpu_percent: Some(cpu),
            rss_bytes: Some(1024),
            pss_bytes: None,
            context_switch_delta: Some(1),
            io_read_delta: None,
            io_write_delta: None,
        }
    }

    fn meta(pid: i32) -> SessionMeta {
        SessionMeta::provisional(pid, 0, "worker", "worker", None, 1_000, 0)
    }

    fn empty_region(frac_start: f64) -> DivergenceRegion {
        let none = MeasurementDelta {
            baseline: None,
            comparison: None,
            absolute: None,
            relative_percent: None,
        };
        DivergenceRegion {
            frac_start,
            frac_end: frac_start,
            baseline: ryuk_analysis::divergence::BucketMetricSummary {
                cpu_percent: None,
                rss_bytes: None,
                ctxsw_per_second: None,
            },
            comparison: ryuk_analysis::divergence::BucketMetricSummary {
                cpu_percent: None,
                rss_bytes: None,
                ctxsw_per_second: None,
            },
            cpu: none,
            rss: none,
            ctxsw: none,
            score: 1.0,
        }
    }

    #[test]
    fn a_live_run_compares_over_the_stretch_both_sides_observed() {
        // The baseline ran for two hours; the live run has been going for
        // one, and the viewer joined a minute in. The comparable stretch
        // is the minute both sides have seen.
        let baseline = RunSide::new(
            (0..7_200).map(|i| point(i * 1_000_000_000, 10.0)).collect(),
            0,
        );
        let live = RunSide::new(
            (60..120).map(|i| point(i * 1_000_000_000, 20.0)).collect(),
            0,
        );
        let comparison = compare_live(&baseline, &live, &meta(1), &meta(2)).expect("overlap");
        assert_eq!(comparison.basis, Basis::ElapsedWindow);
        assert_eq!(comparison.window_start_nanos, 60_000_000_000);
        assert_eq!(comparison.window_end_nanos, 119_000_000_000);
        // The baseline is only partly covered; the live run has been
        // going for two minutes but the viewer only saw the last one, so
        // its coverage says half rather than claiming the whole run.
        assert!(comparison.baseline_coverage < 0.1);
        assert!((comparison.current_coverage - 59.0 / 119.0).abs() < 1e-6);
        // The CPU differs across the whole window, so it shows up.
        let cpu = comparison.metrics[0].delta.expect("cpu on both sides");
        assert!(cpu.absolute.expect("absolute") > 5.0);
    }

    #[test]
    fn a_baseline_shorter_than_the_live_run_compares_over_its_whole_life() {
        // The baseline ran for a minute; the live run has been going for
        // two. Only the first minute of each can be compared, and the
        // coverage says so rather than implying the whole live run was.
        let baseline = RunSide::new((0..60).map(|i| point(i * 1_000_000_000, 10.0)).collect(), 0);
        let live = RunSide::new(
            (0..120).map(|i| point(i * 1_000_000_000, 20.0)).collect(),
            0,
        );
        let comparison = compare_live(&baseline, &live, &meta(1), &meta(2)).expect("overlap");
        assert_eq!(comparison.window_start_nanos, 0);
        assert_eq!(comparison.window_end_nanos, 59_000_000_000);
        assert!((comparison.baseline_coverage - 1.0).abs() < 1e-9);
        assert!(comparison.current_coverage < 0.55);
    }

    #[test]
    fn runs_with_nothing_in_common_do_not_compare() {
        let baseline = RunSide::new((0..10).map(|i| point(i, 10.0)).collect(), 0);
        let live = RunSide::new((100..110).map(|i| point(i, 10.0)).collect(), 0);
        assert!(matches!(
            compare_live(&baseline, &live, &meta(1), &meta(2)),
            Err(NoSharedWindow::NoOverlap)
        ));
    }

    #[test]
    fn two_complete_runs_compare_proportionally() {
        let baseline: Vec<_> = (0..40).map(|i| point(i * 1_000_000_000, 10.0)).collect();
        let current: Vec<_> = (0..40).map(|i| point(i * 1_000_000_000, 10.0)).collect();
        let comparison = compare_stored(&baseline, &current, &meta(1), &meta(2));
        assert_eq!(comparison.basis, Basis::Proportional);
        assert!(comparison.regions.is_empty());
    }

    #[test]
    fn a_proportional_region_lands_on_an_observed_point() {
        let points: Vec<_> = (0..10).map(|i| point(i * 1_000_000_000, 10.0)).collect();
        let comparison = compare_stored(&points, &points, &meta(1), &meta(2));
        // A region at 20% of a ten-point run lands between points two
        // and three; the nearer observed point wins.
        let region = empty_region(0.2);
        assert_eq!(comparison.region_index(&points, &region), Some(2));
    }

    #[test]
    fn an_elapsed_region_lands_on_the_point_at_its_moment() {
        let points: Vec<_> = (0..10).map(|i| point(i * 1_000_000_000, 10.0)).collect();
        let mut comparison = compare_stored(&points, &points, &meta(1), &meta(2));
        comparison.basis = Basis::ElapsedWindow;
        comparison.window_start_nanos = 0;
        comparison.window_end_nanos = 9_000_000_000;
        comparison.current_origin_nanos = 0;
        // A region at 45% of a nine-second window names the fourth
        // second, and the point observed there is the one it lands on.
        let region = empty_region(0.45);
        assert_eq!(comparison.region_index(&points, &region), Some(4));
    }
}
