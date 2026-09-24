use std::time::Duration;

use ryuk_core::sample::RawSample;
use ryuk_core::time::MonotonicTimestamp;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowSummary {
    pub first_timestamp: Option<MonotonicTimestamp>,
    pub last_timestamp: Option<MonotonicTimestamp>,
    pub samples: u64,
    pub cpu: Option<CpuSummary>,
    pub memory: MemorySummary,
    pub context_switches: Option<ContextSwitchSummary>,
    pub io: Option<IoSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CpuSummary {
    pub ticks: u64,
    pub elapsed: Duration,
    pub mean_percent: Option<f64>,
    pub peak_percent: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MemoryMetric {
    pub first_bytes: u64,
    pub last_bytes: u64,
    pub growth_bytes: i128,
    pub growth_percent: Option<f64>,
    pub peak_bytes: u64,
    pub mean_bytes: Option<f64>,
    pub p50_bytes: Option<u64>,
    pub p95_bytes: Option<u64>,
    pub p99_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MemorySummary {
    pub rss: Option<MemoryMetric>,
    pub pss: Option<MemoryMetric>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ContextSwitchSummary {
    pub total: u64,
    pub elapsed: Duration,
    pub mean_per_second: Option<f64>,
    pub peak_interval: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CounterSummary {
    pub total: u64,
    pub elapsed: Duration,
    pub bytes_per_second: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct IoSummary {
    pub read_bytes: CounterSummary,
    pub write_bytes: CounterSummary,
    pub rchar_bytes: CounterSummary,
    pub wchar_bytes: CounterSummary,
}

pub fn summarize(samples: &[RawSample], clock_ticks_per_second: u64) -> WindowSummary {
    let first_timestamp = samples.first().map(|sample| sample.timestamp);
    let last_timestamp = samples.last().map(|sample| sample.timestamp);
    WindowSummary {
        first_timestamp,
        last_timestamp,
        samples: samples.len() as u64,
        cpu: cpu_summary(samples, clock_ticks_per_second),
        memory: memory_summary(samples),
        context_switches: context_switch_summary(samples),
        io: io_summary(samples),
    }
}

fn cpu_summary(samples: &[RawSample], clock_ticks_per_second: u64) -> Option<CpuSummary> {
    if clock_ticks_per_second == 0 {
        return None;
    }
    let mut ticks = 0u64;
    let mut elapsed = Duration::ZERO;
    let mut peak_percent = None;
    for pair in samples.windows(2) {
        let Some(delta) = pair[1].cpu_ticks_since(&pair[0]) else {
            continue;
        };
        let duration = pair[1].elapsed_since(&pair[0]);
        if duration.is_zero() {
            continue;
        }
        ticks = ticks.saturating_add(delta);
        elapsed = elapsed.saturating_add(duration);
        let percent = delta as f64 / clock_ticks_per_second as f64 / duration.as_secs_f64() * 100.0;
        peak_percent = Some(peak_percent.map_or(percent, |peak: f64| peak.max(percent)));
    }
    if elapsed.is_zero() {
        return None;
    }
    Some(CpuSummary {
        ticks,
        elapsed,
        mean_percent: Some(
            ticks as f64 / clock_ticks_per_second as f64 / elapsed.as_secs_f64() * 100.0,
        ),
        peak_percent,
    })
}

fn memory_summary(samples: &[RawSample]) -> MemorySummary {
    MemorySummary {
        rss: memory_metric(samples, |sample| sample.rss_bytes),
        pss: memory_metric(samples, |sample| sample.pss_bytes),
    }
}

fn memory_metric(
    samples: &[RawSample],
    metric: fn(&RawSample) -> Option<u64>,
) -> Option<MemoryMetric> {
    let values: Vec<u64> = samples.iter().filter_map(metric).collect();
    let first_bytes = *values.first()?;
    let last_bytes = *values.last()?;
    let growth_bytes = i128::from(last_bytes) - i128::from(first_bytes);
    let mean_bytes =
        Some(values.iter().map(|value| *value as f64).sum::<f64>() / values.len() as f64);
    let mut sorted = values.clone();
    sorted.sort_unstable();
    Some(MemoryMetric {
        first_bytes,
        last_bytes,
        growth_bytes,
        growth_percent: (first_bytes != 0)
            .then(|| growth_bytes as f64 / first_bytes as f64 * 100.0),
        peak_bytes: values.iter().copied().max().unwrap_or(first_bytes),
        mean_bytes,
        p50_bytes: percentile(&sorted, 0.50),
        p95_bytes: percentile(&sorted, 0.95),
        p99_bytes: percentile(&sorted, 0.99),
    })
}

fn percentile(sorted: &[u64], percentile: f64) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = (percentile * sorted.len() as f64).ceil() as usize;
    sorted
        .get(rank.saturating_sub(1).min(sorted.len() - 1))
        .copied()
}

fn context_switch_summary(samples: &[RawSample]) -> Option<ContextSwitchSummary> {
    let mut total = 0u64;
    let mut elapsed = Duration::ZERO;
    let mut peak_interval = 0u64;
    for pair in samples.windows(2) {
        let Some(delta) = pair[1].ctxsw_since(&pair[0]) else {
            continue;
        };
        total = total.saturating_add(delta);
        elapsed = elapsed.saturating_add(pair[1].elapsed_since(&pair[0]));
        peak_interval = peak_interval.max(delta);
    }
    if elapsed.is_zero() {
        return None;
    }
    Some(ContextSwitchSummary {
        total,
        elapsed,
        mean_per_second: Some(total as f64 / elapsed.as_secs_f64()),
        peak_interval,
    })
}

fn io_summary(samples: &[RawSample]) -> Option<IoSummary> {
    let read = counter_summary(
        samples,
        |sample| sample.io_read_bytes,
        |later, earlier| later.io_read_since(earlier),
    )?;
    let write = counter_summary(
        samples,
        |sample| sample.io_write_bytes,
        |later, earlier| later.io_write_since(earlier),
    )?;
    let rchar = counter_summary(
        samples,
        |sample| sample.io_rchar_bytes,
        |later, earlier| later.io_rchar_since(earlier),
    )?;
    let wchar = counter_summary(
        samples,
        |sample| sample.io_wchar_bytes,
        |later, earlier| later.io_wchar_since(earlier),
    )?;
    Some(IoSummary {
        read_bytes: read,
        write_bytes: write,
        rchar_bytes: rchar,
        wchar_bytes: wchar,
    })
}

fn counter_summary(
    samples: &[RawSample],
    value: fn(&RawSample) -> Option<u64>,
    delta: fn(&RawSample, &RawSample) -> Option<u64>,
) -> Option<CounterSummary> {
    let mut total = 0u64;
    let mut elapsed = Duration::ZERO;
    let mut available = false;
    for pair in samples.windows(2) {
        if value(&pair[0]).is_none() || value(&pair[1]).is_none() {
            continue;
        }
        let Some(amount) = delta(&pair[1], &pair[0]) else {
            continue;
        };
        available = true;
        total = total.saturating_add(amount);
        elapsed = elapsed.saturating_add(pair[1].elapsed_since(&pair[0]));
    }
    if !available {
        return None;
    }
    Some(CounterSummary {
        total,
        elapsed,
        bytes_per_second: (!elapsed.is_zero()).then(|| total as f64 / elapsed.as_secs_f64()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(nanos: u64, cpu: u64, rss: u64, io: u64) -> RawSample {
        RawSample {
            timestamp: MonotonicTimestamp::from_nanos(nanos),
            tick: 0,
            cpu_ticks: Some(cpu),
            rss_bytes: Some(rss),
            pss_bytes: None,
            voluntary_ctxsw: Some(0),
            nonvoluntary_ctxsw: Some(0),
            io_read_bytes: Some(io),
            io_write_bytes: Some(io),
            io_rchar_bytes: Some(io),
            io_wchar_bytes: Some(io),
        }
    }

    #[test]
    fn summarizes_collected_values_without_inventing_missing_metrics() {
        let summary = summarize(
            &[sample(0, 0, 100, 0), sample(1_000_000_000, 100, 300, 200)],
            100,
        );
        assert_eq!(summary.samples, 2);
        assert_eq!(summary.cpu.expect("cpu").mean_percent, Some(100.0));
        assert_eq!(summary.memory.rss.expect("rss").growth_bytes, 200);
        assert_eq!(summary.context_switches.expect("ctxsw").total, 0);
        assert_eq!(summary.io.expect("io").read_bytes.total, 200);
    }

    #[test]
    fn missing_values_are_not_zero() {
        let mut absent = sample(0, 0, 100, 0);
        absent.io_read_bytes = None;
        absent.io_write_bytes = None;
        absent.io_rchar_bytes = None;
        absent.io_wchar_bytes = None;
        let summary = summarize(&[absent], 100);
        assert_eq!(summary.cpu, None);
        assert_eq!(summary.context_switches, None);
        assert_eq!(summary.io, None);
    }

    #[test]
    fn a_late_counter_read_does_not_make_the_whole_io_summary_available() {
        let first = sample(0, 0, 100, 0);
        let mut second = sample(1_000_000_000, 100, 100, 200);
        second.io_write_bytes = None;
        let summary = summarize(&[first, second], 100);
        assert_eq!(summary.io, None);
    }

    #[test]
    fn memory_growth_and_peak_are_signed_and_exact() {
        let summary = summarize(
            &[
                sample(0, 0, 200, 0),
                sample(1_000_000_000, 100, 100, 0),
                sample(2_000_000_000, 200, 150, 0),
            ],
            100,
        );
        let rss = summary.memory.rss.expect("rss");
        assert_eq!(rss.growth_bytes, -50);
        assert_eq!(rss.growth_percent, Some(-25.0));
        assert_eq!(rss.peak_bytes, 200);
        assert_eq!(rss.p50_bytes, Some(150));
        assert_eq!(rss.p95_bytes, Some(200));
        assert_eq!(rss.p99_bytes, Some(200));
    }
}
