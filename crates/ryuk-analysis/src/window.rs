//! Divergence over a shared window, bucketed by elapsed time.
//!
//! The run-relative analysis in [`crate::divergence`] buckets each side by
//! *index* fraction of its own history. That is a reasonable default for
//! two finished runs of similar shape, but it quietly assumes both sides
//! were sampled at the same rate: bucket 12 of a 1 Hz run covers ten
//! seconds, and bucket 12 of a 10 Hz run covers one. Comparing the two
//! would report a divergence that is only a difference in sampling.
//!
//! This module buckets by *elapsed time* instead. The window is divided
//! into equal spans of wall duration, and each side contributes the
//! observations it actually made inside each span. A side with no
//! observation in a span has no value there — the span is not comparable
//! and is not scored, rather than being treated as zero.
//!
//! The output reuses [`DivergenceRegion`] so a reader sees one shape of
//! region regardless of which analysis produced it.

use serde::{Deserialize, Serialize};

use crate::comparison::MeasurementDelta;
use crate::divergence::BucketMetricSummary;
use crate::timeline::TimelinePoint;

/// Buckets across the shared window. Enough to localize, few enough that
/// each bucket of a short window still holds several observations.
pub const WINDOW_BUCKETS: usize = 48;

/// Combined score that marks a bucket hot. The same bar as the
/// run-relative analysis: a region must move at least one metric by a
/// fifth of its scale to deserve attention.
pub const WINDOW_THRESHOLD: f64 = crate::divergence::DIVERGENCE_THRESHOLD;

/// How many regions the report names. Ranked, not flooded.
pub const MAX_WINDOW_REGIONS: usize = crate::divergence::MAX_DIVERGENCE_REGIONS;

/// Points read per side before bucketing. A window comparison over a
/// long history is still a glance.
pub const MAX_WINDOW_POINTS: usize = crate::divergence::MAX_DIVERGENCE_POINTS;

/// One metric's behavior inside a bucket: means, so buckets of different
/// widths stay comparable.
#[derive(Debug, Clone, Copy, PartialEq)]
struct BucketMetric {
    cpu_percent: Option<f64>,
    rss_bytes: Option<f64>,
    ctxsw_per_second: Option<f64>,
}

/// What a window comparison found.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowDivergence {
    /// The regions, largest first.
    pub regions: Vec<crate::divergence::DivergenceRegion>,
    /// Buckets the window was divided into.
    pub buckets: usize,
    /// Buckets where both sides had something to say. Buckets with a
    /// missing side are not comparable and are not scored.
    pub comparable_buckets: usize,
}

/// Compare two aligned sides over a shared window.
///
/// `start_nanos` and `end_nanos` bound the window in run-relative time —
/// the same axis both sides' `elapsed_nanos` are measured on. Buckets are
/// equal spans of that duration, and each side contributes only the
/// observations it made inside them.
pub fn detect_window_divergence(
    baseline: &[TimelinePoint],
    comparison: &[TimelinePoint],
    start_nanos: u64,
    end_nanos: u64,
) -> WindowDivergence {
    let span = end_nanos.saturating_sub(start_nanos);
    if span == 0 || baseline.is_empty() || comparison.is_empty() {
        return WindowDivergence {
            regions: Vec::new(),
            buckets: 0,
            comparable_buckets: 0,
        };
    }
    let baseline = stride(baseline);
    let comparison = stride(comparison);
    let buckets = ((baseline.len().min(comparison.len())) / 4)
        .clamp(3, WINDOW_BUCKETS)
        .min(WINDOW_BUCKETS);
    let base = fill(&baseline, buckets, start_nanos, span);
    let other = fill(&comparison, buckets, start_nanos, span);
    let scales = scales(&base, &other);
    let scores: Vec<Option<f64>> = base
        .iter()
        .zip(other.iter())
        .map(|(base, other)| score_bucket(*base, *other, scales))
        .collect();
    let comparable = scores.iter().filter(|score| score.is_some()).count();
    let mut regions = Vec::new();
    let mut start = None;
    for (index, score) in scores.iter().enumerate() {
        let hot = score.is_some_and(|score| score >= WINDOW_THRESHOLD);
        if hot && start.is_none() {
            start = Some(index);
        }
        if (!hot || index + 1 == scores.len())
            && let Some(first) = start.take()
        {
            let last = if hot { index } else { index - 1 };
            regions.push(region(&base, &other, &scores, first, last, buckets));
        }
    }
    regions.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    regions.truncate(MAX_WINDOW_REGIONS);
    WindowDivergence {
        regions,
        buckets,
        comparable_buckets: comparable,
    }
}

/// Even stride down to [`MAX_WINDOW_POINTS`]. Region analysis is a
/// glance, not a re-scan: a long history is strided down before it is
/// bucketed, and striding keeps temporal order and full-span coverage.
fn stride(points: &[TimelinePoint]) -> Vec<TimelinePoint> {
    if points.len() <= MAX_WINDOW_POINTS {
        return points.to_vec();
    }
    let step = points.len().div_ceil(MAX_WINDOW_POINTS);
    points.iter().step_by(step).cloned().collect()
}

/// Accumulate each side's observations into equal spans of the window.
fn fill(
    points: &[TimelinePoint],
    buckets: usize,
    start_nanos: u64,
    span: u64,
) -> Vec<BucketMetric> {
    let mut cpu_sum = vec![0.0_f64; buckets];
    let mut cpu_count = vec![0_usize; buckets];
    let mut rss_sum = vec![0.0_f64; buckets];
    let mut rss_count = vec![0_usize; buckets];
    let mut ctxsw_sum = vec![0.0_f64; buckets];
    let mut point_count = vec![0_usize; buckets];
    for point in points {
        let elapsed = point.elapsed_nanos;
        if elapsed < start_nanos || elapsed >= start_nanos.saturating_add(span) {
            continue;
        }
        let offset = elapsed - start_nanos;
        let index = ((offset as u128 * buckets as u128) / span as u128) as usize;
        let index = index.min(buckets - 1);
        if let Some(cpu) = point.cpu_percent {
            cpu_sum[index] += cpu;
            cpu_count[index] += 1;
        }
        if let Some(rss) = point.rss_bytes {
            rss_sum[index] += rss as f64;
            rss_count[index] += 1;
        }
        if let Some(ctxsw) = point.context_switch_delta {
            ctxsw_sum[index] += ctxsw as f64;
        }
        point_count[index] += 1;
    }
    let bucket_nanos = span as f64 / buckets as f64;
    (0..buckets)
        .map(|index| BucketMetric {
            cpu_percent: mean(cpu_sum[index], cpu_count[index]),
            rss_bytes: mean(rss_sum[index], rss_count[index]),
            // A rate needs the bucket's own time span, and observations to
            // count. A bucket with no observations has no rate.
            ctxsw_per_second: if point_count[index] == 0 {
                None
            } else {
                Some(ctxsw_sum[index] / (bucket_nanos / 1_000_000_000.0))
            },
        })
        .collect()
}

fn mean(sum: f64, count: usize) -> Option<f64> {
    (count > 0).then(|| sum / count as f64)
}

/// Run-wide mean per metric over the comparable buckets: the scale every
/// bucket is measured against. A zero scale (idle counters everywhere)
/// would divide by nothing, so it floors just above zero and the scores
/// come out near zero with it.
fn scales(base: &[BucketMetric], other: &[BucketMetric]) -> BucketMetric {
    let mean_of = |pick: fn(&BucketMetric) -> Option<f64>| {
        let mut sum = 0.0;
        let mut count = 0_usize;
        for bucket in base.iter().chain(other.iter()) {
            if let Some(value) = pick(bucket) {
                sum += value;
                count += 1;
            }
        }
        if count == 0 {
            1e-9
        } else {
            (sum / count as f64).max(1e-9)
        }
    };
    BucketMetric {
        cpu_percent: Some(mean_of(|bucket| bucket.cpu_percent)),
        rss_bytes: Some(mean_of(|bucket| bucket.rss_bytes)),
        ctxsw_per_second: Some(mean_of(|bucket| bucket.ctxsw_per_second)),
    }
}

/// How far one bucket drifted from its baseline, normalized by each
/// metric's window-wide scale. `None` when the bucket is not comparable:
/// a metric missing on one side has no drift to measure.
fn score_bucket(base: BucketMetric, other: BucketMetric, scales: BucketMetric) -> Option<f64> {
    let mut worst: Option<f64> = None;
    let mut consider = |drift: Option<f64>| {
        if let Some(drift) = drift
            && let Some(current) = worst
        {
            worst = Some(current.max(drift));
        } else if drift.is_some() {
            worst = drift;
        }
    };
    consider(zip_score(
        base.cpu_percent,
        other.cpu_percent,
        scales.cpu_percent?,
    ));
    consider(zip_score(
        base.rss_bytes,
        other.rss_bytes,
        scales.rss_bytes?,
    ));
    consider(zip_score(
        base.ctxsw_per_second,
        other.ctxsw_per_second,
        scales.ctxsw_per_second?,
    ));
    worst
}

/// The drift of one metric between two buckets, or `None` when either
/// side is missing it.
fn zip_score(base: Option<f64>, other: Option<f64>, scale: f64) -> Option<f64> {
    match (base, other) {
        (Some(base), Some(other)) => Some((other - base).abs() / scale),
        _ => None,
    }
}

/// Summarize a run of hot buckets as one region.
fn region(
    base: &[BucketMetric],
    other: &[BucketMetric],
    scores: &[Option<f64>],
    first: usize,
    last: usize,
    buckets: usize,
) -> crate::divergence::DivergenceRegion {
    let average = |pick: fn(&BucketMetric) -> Option<f64>| {
        let mut sum = 0.0;
        let mut count = 0_usize;
        for bucket in &base[first..=last] {
            if let Some(value) = pick(bucket) {
                sum += value;
                count += 1;
            }
        }
        (count > 0).then(|| sum / count as f64)
    };
    let average_other = |pick: fn(&BucketMetric) -> Option<f64>| {
        let mut sum = 0.0;
        let mut count = 0_usize;
        for bucket in &other[first..=last] {
            if let Some(value) = pick(bucket) {
                sum += value;
                count += 1;
            }
        }
        (count > 0).then(|| sum / count as f64)
    };
    // An absent metric stays absent; `Some(0.0)` would claim the collector
    // measured nothing when it actually collected nothing (REVIEW §4).
    let baseline = BucketMetricSummary {
        cpu_percent: average(|bucket| bucket.cpu_percent),
        rss_bytes: average(|bucket| bucket.rss_bytes),
        ctxsw_per_second: average(|bucket| bucket.ctxsw_per_second),
    };
    let compared = BucketMetricSummary {
        cpu_percent: average_other(|bucket| bucket.cpu_percent),
        rss_bytes: average_other(|bucket| bucket.rss_bytes),
        ctxsw_per_second: average_other(|bucket| bucket.ctxsw_per_second),
    };
    crate::divergence::DivergenceRegion {
        frac_start: first as f64 / buckets as f64,
        frac_end: (last + 1) as f64 / buckets as f64,
        baseline,
        comparison: compared,
        cpu: delta(baseline.cpu_percent, compared.cpu_percent),
        rss: delta(baseline.rss_bytes, compared.rss_bytes),
        ctxsw: delta(baseline.ctxsw_per_second, compared.ctxsw_per_second),
        score: scores[first..=last]
            .iter()
            .filter_map(|score| *score)
            .fold(0.0_f64, f64::max),
    }
}

/// A delta with the zero-baseline guard in one place: a baseline of zero
/// has no relative change, and callers must not divide by it.
fn delta(baseline: Option<f64>, comparison: Option<f64>) -> MeasurementDelta {
    let absolute = baseline.zip(comparison).map(|(base, now)| now - base);
    let relative_percent = baseline
        .zip(comparison)
        .and_then(|(base, now)| (base != 0.0).then(|| (now - base) / base * 100.0));
    MeasurementDelta {
        baseline,
        comparison,
        absolute,
        relative_percent,
    }
}

/// Per-metric comparison of two aligned sides over a shared window.
///
/// Every metric is optional: a metric one side never collected has no
/// value to compare, and that absence is reported as absence rather than
/// as a zero.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowComparison {
    /// Mean CPU over the window, in percent.
    pub cpu_mean_percent: Option<MeasurementDelta>,
    /// Mean RSS over the window, in bytes.
    pub rss_mean_bytes: Option<MeasurementDelta>,
    /// Context-switch rate over the window, per second.
    pub ctxsw_per_second: Option<MeasurementDelta>,
}

/// Compare two aligned sides over the window they share.
pub fn compare_window(
    baseline: &[TimelinePoint],
    comparison: &[TimelinePoint],
) -> WindowComparison {
    WindowComparison {
        cpu_mean_percent: compare_metric(baseline, comparison, |point| point.cpu_percent),
        rss_mean_bytes: compare_metric(baseline, comparison, |point| {
            point.rss_bytes.map(|bytes| bytes as f64)
        }),
        ctxsw_per_second: compare_metric(baseline, comparison, |point| {
            point.context_switch_delta.map(|delta| delta as f64)
        }),
    }
}

/// Compare one metric's mean over the window on both sides.
fn compare_metric(
    baseline: &[TimelinePoint],
    comparison: &[TimelinePoint],
    pick: fn(&TimelinePoint) -> Option<f64>,
) -> Option<MeasurementDelta> {
    let base = mean_of(baseline, pick);
    let other = mean_of(comparison, pick);
    match (base, other) {
        (Some(base), Some(other)) => Some(MeasurementDelta {
            baseline: Some(base),
            comparison: Some(other),
            absolute: Some(other - base),
            relative_percent: if base != 0.0 {
                Some((other - base) / base * 100.0)
            } else {
                None
            },
        }),
        _ => None,
    }
}

fn mean_of(points: &[TimelinePoint], pick: fn(&TimelinePoint) -> Option<f64>) -> Option<f64> {
    let mut sum = 0.0;
    let mut count = 0_usize;
    for point in points {
        if let Some(value) = pick(point) {
            sum += value;
            count += 1;
        }
    }
    (count > 0).then(|| sum / count as f64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryuk_core::time::MonotonicTimestamp;

    fn point(nanos: u64, cpu: f64, rss: u64) -> TimelinePoint {
        TimelinePoint {
            timestamp: MonotonicTimestamp::from_nanos(nanos),
            elapsed_nanos: nanos,
            cpu_ticks: None,
            cpu_percent: Some(cpu),
            rss_bytes: Some(rss),
            pss_bytes: None,
            context_switch_delta: Some(1),
            io_read_delta: None,
            io_write_delta: None,
        }
    }

    #[test]
    fn a_flat_comparison_finds_no_regions() {
        let base: Vec<_> = (0..40)
            .map(|i| point(i * 1_000_000_000, 10.0, 100))
            .collect();
        let other: Vec<_> = (0..40)
            .map(|i| point(i * 1_000_000_000, 10.0, 100))
            .collect();
        let report = detect_window_divergence(&base, &other, 0, 40_000_000_000);
        assert!(report.regions.is_empty(), "{:?}", report.regions);
        assert!(report.comparable_buckets > 0);
    }

    #[test]
    fn a_divergent_stretch_is_localized_by_elapsed_time() {
        let base: Vec<_> = (0..40)
            .map(|i| point(i * 1_000_000_000, 10.0, 100))
            .collect();
        // The second half of the comparison run is four times as hot.
        let mut other: Vec<_> = (0..40)
            .map(|i| point(i * 1_000_000_000, 10.0, 100))
            .collect();
        for point in other.iter_mut().take(20).skip(10) {
            point.cpu_percent = Some(90.0);
        }
        let report = detect_window_divergence(&base, &other, 0, 40_000_000_000);
        assert!(!report.regions.is_empty());
        let region = &report.regions[0];
        assert!(region.frac_start >= 0.2, "{region:?}");
        assert!(region.frac_end <= 0.6, "{region:?}");
        assert!(region.cpu.absolute.unwrap() > 50.0);
    }

    #[test]
    fn a_metric_missing_on_one_side_is_absent_not_zero() {
        let base: Vec<_> = (0..10).map(|i| point(i, 10.0, 100)).collect();
        let mut other: Vec<_> = (0..10).map(|i| point(i, 10.0, 100)).collect();
        for point in other.iter_mut() {
            point.cpu_percent = None;
        }
        let comparison = compare_window(&base, &other);
        assert!(comparison.cpu_mean_percent.is_none());
        assert!(comparison.rss_mean_bytes.is_some());
    }

    #[test]
    fn an_empty_window_finds_nothing() {
        let report = detect_window_divergence(&[], &[], 0, 0);
        assert!(report.regions.is_empty());
        assert_eq!(report.buckets, 0);
    }
}
