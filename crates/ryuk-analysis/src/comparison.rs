use serde::{Deserialize, Serialize};

use crate::summary::WindowSummary;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MeasurementDelta {
    pub baseline: Option<f64>,
    pub comparison: Option<f64>,
    pub absolute: Option<f64>,
    pub relative_percent: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SummaryComparison {
    pub cpu_mean_percent: MeasurementDelta,
    pub rss_last_bytes: MeasurementDelta,
    pub pss_last_bytes: MeasurementDelta,
    pub context_switches_mean_per_second: MeasurementDelta,
    pub io_read_bytes_per_second: MeasurementDelta,
    pub io_write_bytes_per_second: MeasurementDelta,
    pub io_rchar_bytes_per_second: MeasurementDelta,
    pub io_wchar_bytes_per_second: MeasurementDelta,
}

pub fn compare_summaries(
    baseline: &WindowSummary,
    comparison: &WindowSummary,
) -> SummaryComparison {
    SummaryComparison {
        cpu_mean_percent: delta(
            baseline.cpu.and_then(|summary| summary.mean_percent),
            comparison.cpu.and_then(|summary| summary.mean_percent),
        ),
        rss_last_bytes: delta(
            baseline.memory.rss.map(|summary| summary.last_bytes as f64),
            comparison
                .memory
                .rss
                .map(|summary| summary.last_bytes as f64),
        ),
        pss_last_bytes: delta(
            baseline.memory.pss.map(|summary| summary.last_bytes as f64),
            comparison
                .memory
                .pss
                .map(|summary| summary.last_bytes as f64),
        ),
        context_switches_mean_per_second: delta(
            baseline
                .context_switches
                .and_then(|summary| summary.mean_per_second),
            comparison
                .context_switches
                .and_then(|summary| summary.mean_per_second),
        ),
        io_read_bytes_per_second: delta(
            baseline
                .io
                .and_then(|summary| summary.read_bytes.bytes_per_second),
            comparison
                .io
                .and_then(|summary| summary.read_bytes.bytes_per_second),
        ),
        io_write_bytes_per_second: delta(
            baseline
                .io
                .and_then(|summary| summary.write_bytes.bytes_per_second),
            comparison
                .io
                .and_then(|summary| summary.write_bytes.bytes_per_second),
        ),
        io_rchar_bytes_per_second: delta(
            baseline
                .io
                .and_then(|summary| summary.rchar_bytes.bytes_per_second),
            comparison
                .io
                .and_then(|summary| summary.rchar_bytes.bytes_per_second),
        ),
        io_wchar_bytes_per_second: delta(
            baseline
                .io
                .and_then(|summary| summary.wchar_bytes.bytes_per_second),
            comparison
                .io
                .and_then(|summary| summary.wchar_bytes.bytes_per_second),
        ),
    }
}

fn delta(baseline: Option<f64>, comparison: Option<f64>) -> MeasurementDelta {
    let absolute = baseline
        .zip(comparison)
        .map(|(before, after)| after - before);
    let relative_percent = baseline
        .zip(comparison)
        .and_then(|(before, after)| (before != 0.0).then(|| (after - before) / before * 100.0));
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
    use crate::summary::summarize;
    use ryuk_core::sample::RawSample;
    use ryuk_core::time::MonotonicTimestamp;

    fn sample(nanos: u64, cpu: u64, rss: u64) -> RawSample {
        RawSample {
            timestamp: MonotonicTimestamp::from_nanos(nanos),
            tick: 0,
            cpu_ticks: Some(cpu),
            rss_bytes: Some(rss),
            pss_bytes: None,
            voluntary_ctxsw: Some(0),
            nonvoluntary_ctxsw: Some(0),
            io_read_bytes: None,
            io_write_bytes: None,
            io_rchar_bytes: None,
            io_wchar_bytes: None,
        }
    }

    #[test]
    fn compares_available_measurements_as_signed_values() {
        let baseline = summarize(&[sample(0, 0, 100), sample(1_000_000_000, 50, 100)], 100);
        let comparison = summarize(&[sample(0, 0, 150), sample(1_000_000_000, 60, 150)], 100);
        let result = compare_summaries(&baseline, &comparison);
        assert_eq!(result.cpu_mean_percent.baseline, Some(50.0));
        assert_eq!(result.cpu_mean_percent.comparison, Some(60.0));
        assert_eq!(result.cpu_mean_percent.absolute, Some(10.0));
        assert_eq!(result.cpu_mean_percent.relative_percent, Some(20.0));
        assert_eq!(result.rss_last_bytes.relative_percent, Some(50.0));
    }

    #[test]
    fn zero_baseline_has_absolute_change_but_no_percentage() {
        let baseline = summarize(&[sample(0, 0, 0), sample(1_000_000_000, 0, 0)], 100);
        let comparison = summarize(&[sample(0, 0, 0), sample(1_000_000_000, 0, 10)], 100);
        let result = compare_summaries(&baseline, &comparison);
        assert_eq!(result.rss_last_bytes.absolute, Some(10.0));
        assert_eq!(result.rss_last_bytes.relative_percent, None);
    }

    #[test]
    fn unavailable_metric_stays_unavailable() {
        let baseline = summarize(&[], 100);
        let comparison = summarize(&[], 100);
        let result = compare_summaries(&baseline, &comparison);
        assert_eq!(
            result.pss_last_bytes,
            MeasurementDelta {
                baseline: None,
                comparison: None,
                absolute: None,
                relative_percent: None,
            }
        );
    }
}
