//! Divergence regions: where two runs materially part ways.
//!
//! Whole-run means can hide a story — two runs with identical average CPU
//! may differ wildly in the middle third. This module buckets both runs
//! over *run-relative* time (fraction of each run's own span, since runs
//! rarely share a duration), scores each bucket by how far the comparison
//! drifts from the baseline, and groups hot neighbors into regions.
//!
//! The basis is stated, not hidden: "12%→28% of run" compares the same
//! stretch of each run's life, not the same wall-clock minute. Regions
//! carry their evidence (per-side offsets and per-metric deltas) so the
//! UI can jump straight to them. Language stays observational —
//! "diverged", never "caused".

use crate::comparison::MeasurementDelta;
use crate::timeline::TimelinePoint;

/// Points read per side before bucketing. Region analysis is a glance,
/// not a re-scan: long histories are strided down before they arrive.
pub const MAX_DIVERGENCE_POINTS: usize = 4_096;

/// Buckets across the run. Enough to localize, few enough that each
/// bucket of a short run still holds several samples.
pub const DIVERGENCE_BUCKETS: usize = 48;

/// Combined score that marks a bucket hot. A region must move at least
/// one metric by a fifth of its run-wide scale to deserve attention —
/// below that is texture, not divergence.
pub const DIVERGENCE_THRESHOLD: f64 = 0.2;

/// How many regions the report names. Ranked, not flooded.
pub const MAX_DIVERGENCE_REGIONS: usize = 3;

/// One metric's behavior inside a bucket: means, so buckets of different
/// widths stay comparable.
#[derive(Debug, Clone, Copy, PartialEq)]
struct BucketMetric {
    cpu_percent: Option<f64>,
    rss_bytes: Option<f64>,
    ctxsw_per_second: Option<f64>,
}

/// A bucket's drift from baseline, per metric, normalized by each
/// metric's run-wide scale — so a 5-point CPU swing and a 50 MiB RSS
/// swing can share one ranking without sharing a unit.
#[derive(Debug, Clone, Copy, PartialEq)]
struct BucketScore {
    cpu: f64,
    rss: f64,
    ctxsw: f64,
}

impl BucketScore {
    fn combined(self) -> f64 {
        self.cpu.max(self.rss).max(self.ctxsw)
    }
}

/// Where the runs part ways, with the evidence to go look.
#[derive(Debug, Clone, PartialEq)]
pub struct DivergenceRegion {
    /// Fraction of each run's own span, shared by both sides.
    pub frac_start: f64,
    /// Fraction of each run's own span, shared by both sides.
    pub frac_end: f64,
    /// Metric means inside the region, baseline side.
    pub baseline: BucketMetricSummary,
    /// Metric means inside the region, comparison side.
    pub comparison: BucketMetricSummary,
    /// CPU delta, percentage points.
    pub cpu: MeasurementDelta,
    /// RSS delta, bytes.
    pub rss: MeasurementDelta,
    /// Context-switch rate delta, per second.
    pub ctxsw: MeasurementDelta,
    /// Highest bucket score inside the region.
    pub score: f64,
}

/// Mean metric values on one side of a region.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BucketMetricSummary {
    pub cpu_percent: Option<f64>,
    pub rss_bytes: Option<f64>,
    pub ctxsw_per_second: Option<f64>,
}

/// The outcome: ranked regions, plus what the ranking assumed.
#[derive(Debug, Clone, PartialEq)]
pub struct DivergenceReport {
    pub regions: Vec<DivergenceRegion>,
    /// Buckets actually used (fewer than [`DIVERGENCE_BUCKETS`] on short runs).
    pub buckets: usize,
    /// Points per side after striding.
    pub points_per_side: usize,
}

/// Why there is no region analysis. Absent input is not an empty result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DivergenceUnavailable {
    /// Either side has fewer than this many usable points.
    TooFewSamples { baseline: usize, comparison: usize },
}

pub fn detect_divergence(
    baseline: &[TimelinePoint],
    comparison: &[TimelinePoint],
) -> Result<DivergenceReport, DivergenceUnavailable> {
    const MIN_POINTS: usize = 8;
    let baseline = stride(baseline);
    let comparison = stride(comparison);
    if baseline.len() < MIN_POINTS || comparison.len() < MIN_POINTS {
        return Err(DivergenceUnavailable::TooFewSamples {
            baseline: baseline.len(),
            comparison: comparison.len(),
        });
    }
    let buckets = (baseline.len().min(comparison.len()) / 4).clamp(3, DIVERGENCE_BUCKETS);
    let base_buckets = bucket(&baseline, buckets);
    let other_buckets = bucket(&comparison, buckets);
    let scales = scales(&base_buckets, &other_buckets);
    let scores: Vec<f64> = base_buckets
        .iter()
        .zip(other_buckets.iter())
        .map(|(base, other)| score_bucket(*base, *other, scales).combined())
        .collect();
    let mut regions = Vec::new();
    let mut start = None;
    for (index, score) in scores.iter().enumerate() {
        if *score >= DIVERGENCE_THRESHOLD && start.is_none() {
            start = Some(index);
        }
        if (*score < DIVERGENCE_THRESHOLD || index + 1 == scores.len())
            && let Some(first) = start.take()
        {
            let last = if *score >= DIVERGENCE_THRESHOLD {
                index
            } else {
                index - 1
            };
            regions.push(region(
                &base_buckets[first..=last],
                &other_buckets[first..=last],
                &scores[first..=last],
                first,
                last,
                buckets,
            ));
        }
    }
    regions.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    regions.truncate(MAX_DIVERGENCE_REGIONS);
    Ok(DivergenceReport {
        regions,
        buckets,
        points_per_side: baseline.len().min(comparison.len()),
    })
}

/// Even stride down to [`MAX_DIVERGENCE_POINTS`]. Striding keeps temporal
/// order and full-span coverage — unlike truncation, it cannot hide a
/// divergence hiding at the end of a long run.
fn stride(points: &[TimelinePoint]) -> Vec<TimelinePoint> {
    stride_points(points)
}

/// Even stride down to a bounded point count.
///
/// Striding keeps temporal order and full-span coverage — unlike
/// truncation, it cannot hide a divergence hiding at the end of a long
/// run. Exposed so a caller that keeps a long history resident can
/// bound it the same way the analysis does.
pub fn stride_points(points: &[TimelinePoint]) -> Vec<TimelinePoint> {
    if points.len() <= MAX_DIVERGENCE_POINTS {
        return points.to_vec();
    }
    let step = points.len().div_ceil(MAX_DIVERGENCE_POINTS);
    points.iter().step_by(step).cloned().collect()
}

/// Means per bucket over run-relative time. The last bucket absorbs the
/// remainder, so every point belongs to exactly one bucket.
fn bucket(points: &[TimelinePoint], buckets: usize) -> Vec<BucketMetric> {
    let mut out = Vec::with_capacity(buckets);
    let mut index = 0;
    for bucket in 0..buckets {
        let end = if bucket + 1 == buckets {
            points.len()
        } else {
            points.len() * (bucket + 1) / buckets
        };
        let mut cpu = 0.0;
        let mut cpu_count = 0_usize;
        let mut rss = 0.0;
        let mut rss_count = 0_usize;
        let mut ctxsw = 0.0;
        let mut ctxsw_count = 0_usize;
        // Rates need the bucket's own time span, not the run's. A delta
        // belongs to the interval *before* its point, so the first point's
        // delta is excluded: it is paid for by the previous bucket's span.
        // Counting N deltas against N-1 intervals inflated every rate.
        // Missing values are excluded, never counted as zero (§3.5).
        let first_elapsed = points[index].elapsed_nanos;
        let mut first_in_bucket = true;
        while index < end {
            let point = &points[index];
            if let Some(value) = point.cpu_percent {
                cpu += value;
                cpu_count += 1;
            }
            if let Some(value) = point.rss_bytes {
                rss += value as f64;
                rss_count += 1;
            }
            if !first_in_bucket && let Some(value) = point.context_switch_delta {
                ctxsw += value as f64;
                ctxsw_count += 1;
            }
            first_in_bucket = false;
            index += 1;
        }
        let span_nanos = points[end - 1].elapsed_nanos.saturating_sub(first_elapsed);
        let span_secs = span_nanos as f64 / 1_000_000_000.0;
        out.push(BucketMetric {
            cpu_percent: (cpu_count > 0).then(|| cpu / cpu_count as f64),
            rss_bytes: (rss_count > 0).then(|| rss / rss_count as f64),
            // A zero-length bucket has no rate to report, not an infinite
            // one (REVIEW §4).
            ctxsw_per_second: (ctxsw_count > 0 && span_nanos > 0).then(|| ctxsw / span_secs),
        });
    }
    out
}

/// Run-wide mean per metric over both sides: the scale every bucket is
/// measured against. A zero scale (idle counters everywhere) would divide
/// by nothing, so it floors at a whisper above zero and the scores come
/// out near zero with it — idle-vs-idle is not divergence.
fn scales(base: &[BucketMetric], other: &[BucketMetric]) -> BucketMetric {
    let mean = |pick: fn(&BucketMetric) -> Option<f64>| {
        let values = base
            .iter()
            .chain(other.iter())
            .filter_map(pick)
            .collect::<Vec<_>>();
        let average = values.iter().sum::<f64>() / values.len().max(1) as f64;
        average.max(1e-9)
    };
    BucketMetric {
        cpu_percent: Some(mean(|bucket| bucket.cpu_percent)),
        rss_bytes: Some(mean(|bucket| bucket.rss_bytes)),
        ctxsw_per_second: Some(mean(|bucket| bucket.ctxsw_per_second)),
    }
}

fn score_bucket(base: BucketMetric, other: BucketMetric, scales: BucketMetric) -> BucketScore {
    // A metric uncollected on either side has no drift to score. Treating
    // absence as zero would rank a collection change as behavior change.
    let score = |before: Option<f64>, after: Option<f64>, scale: Option<f64>| {
        before
            .zip(after)
            .zip(scale)
            .map_or(0.0, |((before, after), scale)| {
                (after - before).abs() / scale
            })
    };
    BucketScore {
        cpu: score(base.cpu_percent, other.cpu_percent, scales.cpu_percent),
        rss: score(base.rss_bytes, other.rss_bytes, scales.rss_bytes),
        ctxsw: score(
            base.ctxsw_per_second,
            other.ctxsw_per_second,
            scales.ctxsw_per_second,
        ),
    }
}

fn region(
    base: &[BucketMetric],
    other: &[BucketMetric],
    scores: &[f64],
    first: usize,
    last: usize,
    buckets: usize,
) -> DivergenceRegion {
    let mean = |pick: fn(&BucketMetric) -> Option<f64>| {
        let values = base.iter().filter_map(pick).collect::<Vec<_>>();
        (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
    };
    let mean_other = |pick: fn(&BucketMetric) -> Option<f64>| {
        let values = other.iter().filter_map(pick).collect::<Vec<_>>();
        (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
    };
    let baseline = BucketMetricSummary {
        cpu_percent: mean(|bucket| bucket.cpu_percent),
        rss_bytes: mean(|bucket| bucket.rss_bytes),
        ctxsw_per_second: mean(|bucket| bucket.ctxsw_per_second),
    };
    let compared = BucketMetricSummary {
        cpu_percent: mean_other(|bucket| bucket.cpu_percent),
        rss_bytes: mean_other(|bucket| bucket.rss_bytes),
        ctxsw_per_second: mean_other(|bucket| bucket.ctxsw_per_second),
    };
    DivergenceRegion {
        frac_start: first as f64 / buckets as f64,
        frac_end: (last + 1) as f64 / buckets as f64,
        baseline,
        comparison: compared,
        // CPU means are already percentages, so the absolute delta reads
        // in percentage points and the relative one divides by the base.
        cpu: delta(baseline.cpu_percent, compared.cpu_percent),
        rss: delta(baseline.rss_bytes, compared.rss_bytes),
        ctxsw: delta(baseline.ctxsw_per_second, compared.ctxsw_per_second),
        score: scores.iter().cloned().fold(0.0, f64::max),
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

#[cfg(test)]
mod tests {
    use super::*;
    use ryuk_core::time::MonotonicTimestamp;

    fn point(elapsed_secs: u64, cpu: f64, rss: u64) -> TimelinePoint {
        TimelinePoint {
            timestamp: MonotonicTimestamp::from_nanos(elapsed_secs * 1_000_000_000),
            elapsed_nanos: elapsed_secs * 1_000_000_000,
            cpu_ticks: None,
            cpu_percent: Some(cpu),
            rss_bytes: Some(rss),
            pss_bytes: None,
            context_switch_delta: Some(10),
            io_read_delta: None,
            io_write_delta: None,
        }
    }

    fn flat_run(cpu: f64, rss: u64, seconds: u64) -> Vec<TimelinePoint> {
        (0..seconds).map(|sec| point(sec, cpu, rss)).collect()
    }

    #[test]
    fn identical_runs_have_no_divergence() {
        let base = flat_run(10.0, 100_000_000, 60);
        let other = flat_run(10.0, 100_000_000, 60);
        let report = detect_divergence(&base, &other).expect("analysis");
        assert!(report.regions.is_empty());
    }

    #[test]
    fn a_middle_excursion_is_found_and_bounded() {
        let base = flat_run(10.0, 100_000_000, 60);
        let mut other = flat_run(10.0, 100_000_000, 60);
        // A 12-second CPU excursion in the middle third.
        for point in other.iter_mut().skip(24).take(12) {
            point.cpu_percent = Some(50.0);
        }
        let report = detect_divergence(&base, &other).expect("analysis");
        assert_eq!(report.regions.len(), 1);
        let region = &report.regions[0];
        // 24–36s of 60s: the region must cover the excursion's home.
        assert!(region.frac_start <= 24.0 / 60.0, "{}", region.frac_start);
        assert!(region.frac_end >= 36.0 / 60.0, "{}", region.frac_end);
        assert!(region.cpu.absolute.unwrap() > 0.0);
        assert!(region.cpu.relative_percent.unwrap() > 100.0);
        // RSS never moved: its delta stays near zero.
        assert!(region.rss.absolute.unwrap().abs() < 1.0);
    }

    #[test]
    fn different_durations_compare_by_fraction() {
        // Twice as long, same shape: no divergence, because the basis is
        // run-relative rather than wall-clock.
        let base = flat_run(10.0, 100_000_000, 60);
        let other = flat_run(10.0, 100_000_000, 120);
        let report = detect_divergence(&base, &other).expect("analysis");
        assert!(report.regions.is_empty());
    }

    #[test]
    fn short_runs_are_unavailable_not_empty() {
        let base = flat_run(10.0, 100_000_000, 4);
        let other = flat_run(50.0, 100_000_000, 4);
        assert_eq!(
            detect_divergence(&base, &other),
            Err(DivergenceUnavailable::TooFewSamples {
                baseline: 4,
                comparison: 4,
            })
        );
    }

    /// The first point of a run has no CPU delta. Counting it as 0 used to
    /// dilute every bucket mean, and an uncollected metric on one side was
    /// scored as 0.0 against a real value on the other (REVIEW §4).
    #[test]
    fn absent_values_are_excluded_not_zero_filled() {
        let mut base = flat_run(10.0, 100_000_000, 60);
        let mut other = flat_run(10.0, 100_000_000, 60);
        base[0].cpu_percent = None;
        other[0].cpu_percent = None;
        for point in &mut other {
            point.context_switch_delta = None;
        }
        let buckets = bucket(&base, 3);
        assert_eq!(buckets[0].cpu_percent, Some(10.0));
        assert_eq!(buckets[0].ctxsw_per_second, Some(10.0));
        assert_eq!(bucket(&other, 3)[0].ctxsw_per_second, None);
        let report = detect_divergence(&base, &other).expect("analysis");
        assert!(
            report.regions.is_empty(),
            "a collection difference is not a behavior difference"
        );
    }

    #[test]
    fn an_absent_side_has_no_delta() {
        let empty = delta(None, Some(2.0));
        assert_eq!(empty.baseline, None);
        assert_eq!(empty.comparison, Some(2.0));
        assert_eq!(empty.absolute, None);
        assert_eq!(empty.relative_percent, None);
    }

    #[test]
    fn idle_against_idle_is_not_divergence() {
        // Zero scales floor rather than divide: two flat-idle runs agree.
        let base = flat_run(0.0, 0, 60);
        let other = flat_run(0.0, 0, 60);
        // RSS zero everywhere would also zero the PSS-less path; ctxsw
        // deltas are constant 10 on both sides.
        let report = detect_divergence(&base, &other).expect("analysis");
        assert!(report.regions.is_empty());
    }
}
