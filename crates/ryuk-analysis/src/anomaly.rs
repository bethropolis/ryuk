use ryuk_core::stats::RollingStats;
use ryuk_core::time::MonotonicTimestamp;
use serde::{Deserialize, Serialize};

use crate::summary::{WindowSummary, summarize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AnomalyMetric {
    CpuMeanPercent,
    RssLastBytes,
    ContextSwitchesPerSecond,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceRange {
    pub start: MonotonicTimestamp,
    pub end: MonotonicTimestamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AnomalyMarker {
    pub metric: AnomalyMetric,
    pub range: EvidenceRange,
    pub observed: f64,
    pub expected: f64,
    pub relative_percent: Option<f64>,
    pub z_score: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AnalyzedWindow {
    pub range: EvidenceRange,
    pub summary: WindowSummary,
}

impl AnalyzedWindow {
    pub fn from_samples(
        samples: &[ryuk_core::sample::RawSample],
        clock_ticks_per_second: u64,
    ) -> Option<Self> {
        let first = samples.first()?.timestamp;
        let last = samples.last()?.timestamp;
        Some(Self {
            range: EvidenceRange {
                start: first,
                end: last,
            },
            summary: summarize(samples, clock_ticks_per_second),
        })
    }
}

pub fn detect_baseline_deviations(
    reference: &WindowSummary,
    candidates: &[AnalyzedWindow],
    threshold_percent: f64,
) -> Vec<AnomalyMarker> {
    if !threshold_percent.is_finite() || threshold_percent < 0.0 {
        return Vec::new();
    }
    let mut markers = Vec::new();
    for candidate in candidates {
        compare_metric(
            &mut markers,
            AnomalyMetric::CpuMeanPercent,
            candidate,
            reference.cpu.and_then(|summary| summary.mean_percent),
            candidate
                .summary
                .cpu
                .and_then(|summary| summary.mean_percent),
            threshold_percent,
        );
        compare_metric(
            &mut markers,
            AnomalyMetric::RssLastBytes,
            candidate,
            reference
                .memory
                .rss
                .map(|summary| summary.last_bytes as f64),
            candidate
                .summary
                .memory
                .rss
                .map(|summary| summary.last_bytes as f64),
            threshold_percent,
        );
        compare_metric(
            &mut markers,
            AnomalyMetric::ContextSwitchesPerSecond,
            candidate,
            reference
                .context_switches
                .and_then(|summary| summary.mean_per_second),
            candidate
                .summary
                .context_switches
                .and_then(|summary| summary.mean_per_second),
            threshold_percent,
        );
    }
    markers
}

pub fn detect_z_score_excursions(
    metric: AnomalyMetric,
    values: &[(MonotonicTimestamp, f64)],
    history_len: usize,
    threshold: f64,
) -> Vec<AnomalyMarker> {
    if !threshold.is_finite() || threshold <= 0.0 {
        return Vec::new();
    }
    let mut history = RollingStats::new(history_len);
    let mut markers = Vec::new();
    for (timestamp, observed) in values {
        let z_score = history.z_score(*observed);
        if z_score.abs() >= threshold {
            let expected = history.mean();
            markers.push(AnomalyMarker {
                metric,
                range: EvidenceRange {
                    start: *timestamp,
                    end: *timestamp,
                },
                observed: *observed,
                expected,
                relative_percent: (expected != 0.0)
                    .then_some((observed - expected) / expected * 100.0),
                z_score: Some(z_score),
            });
        }
        history.push(*observed);
    }
    markers
}

fn compare_metric(
    markers: &mut Vec<AnomalyMarker>,
    metric: AnomalyMetric,
    candidate: &AnalyzedWindow,
    expected: Option<f64>,
    observed: Option<f64>,
    threshold_percent: f64,
) {
    let (Some(expected), Some(observed)) = (expected, observed) else {
        return;
    };
    let Some(relative_percent) =
        (expected != 0.0).then_some((observed - expected) / expected * 100.0)
    else {
        return;
    };
    if relative_percent.abs() < threshold_percent {
        return;
    }
    markers.push(AnomalyMarker {
        metric,
        range: candidate.range,
        observed,
        expected,
        relative_percent: Some(relative_percent),
        z_score: None,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryuk_core::sample::RawSample;

    fn sample(nanos: u64, cpu: u64, rss: u64, ctxsw: u64) -> RawSample {
        RawSample {
            timestamp: MonotonicTimestamp::from_nanos(nanos),
            tick: 0,
            cpu_ticks: Some(cpu),
            rss_bytes: Some(rss),
            pss_bytes: None,
            voluntary_ctxsw: Some(ctxsw),
            nonvoluntary_ctxsw: Some(0),
            io_read_bytes: None,
            io_write_bytes: None,
            io_rchar_bytes: None,
            io_wchar_bytes: None,
        }
    }

    #[test]
    fn deviation_points_back_to_the_candidate_range() {
        let reference = AnalyzedWindow::from_samples(
            &[sample(0, 0, 100, 0), sample(1_000_000_000, 50, 100, 10)],
            100,
        )
        .expect("reference");
        let candidate = AnalyzedWindow::from_samples(
            &[
                sample(2_000_000_000, 100, 200, 20),
                sample(3_000_000_000, 200, 200, 20),
            ],
            100,
        )
        .expect("candidate");
        let markers = detect_baseline_deviations(&reference.summary, &[candidate], 10.0);
        assert!(!markers.is_empty());
        assert!(markers.iter().any(|marker| {
            marker.metric == AnomalyMetric::CpuMeanPercent
                && marker.range.start.as_nanos() == 2_000_000_000
                && marker.range.end.as_nanos() == 3_000_000_000
                && marker.relative_percent == Some(100.0)
        }));
    }

    #[test]
    fn unavailable_values_do_not_create_markers() {
        let window = AnalyzedWindow::from_samples(&[sample(0, 0, 0, 0)], 100).expect("window");
        assert!(detect_baseline_deviations(&window.summary, &[window], 0.0).is_empty());
    }

    #[test]
    fn z_score_uses_only_prior_values() {
        let values = [
            (MonotonicTimestamp::from_nanos(0), 10.0),
            (MonotonicTimestamp::from_nanos(1), 11.0),
            (MonotonicTimestamp::from_nanos(2), 12.0),
            (MonotonicTimestamp::from_nanos(3), 100.0),
        ];
        let markers = detect_z_score_excursions(AnomalyMetric::CpuMeanPercent, &values, 8, 3.0);
        assert_eq!(markers.len(), 1);
        assert_eq!(markers[0].range.start.as_nanos(), 3);
        assert!(markers[0].z_score.expect("score") > 3.0);
    }
}
