use ryuk_core::sample::RawSample;
use serde::{Deserialize, Serialize};

struct TimelineDeltas {
    cpu_ticks: Option<u64>,
    cpu_percent: Option<f64>,
    context_switch_delta: Option<u64>,
    io_read_delta: Option<u64>,
    io_write_delta: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TimelinePoint {
    pub timestamp: ryuk_core::time::MonotonicTimestamp,
    pub elapsed_nanos: u64,
    pub cpu_ticks: Option<u64>,
    pub cpu_percent: Option<f64>,
    pub rss_bytes: Option<u64>,
    pub pss_bytes: Option<u64>,
    pub context_switch_delta: Option<u64>,
    pub io_read_delta: Option<u64>,
    pub io_write_delta: Option<u64>,
}

pub fn timeline(samples: &[RawSample], clock_ticks_per_second: u64) -> Vec<TimelinePoint> {
    let Some(first) = samples.first() else {
        return Vec::new();
    };
    samples
        .iter()
        .enumerate()
        .map(|(index, sample)| {
            let elapsed = sample.timestamp.saturating_duration_since(first.timestamp);
            let deltas = previous_pair(samples, index, clock_ticks_per_second);
            TimelinePoint {
                timestamp: sample.timestamp,
                elapsed_nanos: elapsed.as_nanos().min(u64::MAX as u128) as u64,
                cpu_ticks: deltas.cpu_ticks,
                cpu_percent: deltas.cpu_percent,
                rss_bytes: sample.rss_bytes,
                pss_bytes: sample.pss_bytes,
                context_switch_delta: deltas.context_switch_delta,
                io_read_delta: deltas.io_read_delta,
                io_write_delta: deltas.io_write_delta,
            }
        })
        .collect()
}

fn previous_pair(
    samples: &[RawSample],
    index: usize,
    clock_ticks_per_second: u64,
) -> TimelineDeltas {
    if index == 0 {
        return TimelineDeltas {
            cpu_ticks: None,
            cpu_percent: None,
            context_switch_delta: None,
            io_read_delta: None,
            io_write_delta: None,
        };
    }
    let previous = &samples[index - 1];
    let sample = &samples[index];
    let elapsed = sample.elapsed_since(previous);
    let cpu_ticks = sample.cpu_ticks_since(previous);
    let cpu_percent = cpu_ticks
        .filter(|_| clock_ticks_per_second > 0 && !elapsed.is_zero())
        .map(|ticks| ticks as f64 / clock_ticks_per_second as f64 / elapsed.as_secs_f64() * 100.0);
    TimelineDeltas {
        cpu_ticks,
        cpu_percent,
        context_switch_delta: sample.ctxsw_since(previous),
        io_read_delta: sample.io_read_since(previous),
        io_write_delta: sample.io_write_since(previous),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryuk_core::time::MonotonicTimestamp;

    fn sample(nanos: u64, cpu: u64, rss: u64, ctxsw: u64, io: u64) -> RawSample {
        RawSample {
            timestamp: MonotonicTimestamp::from_nanos(nanos),
            tick: 0,
            cpu_ticks: Some(cpu),
            rss_bytes: Some(rss),
            pss_bytes: None,
            voluntary_ctxsw: Some(ctxsw),
            nonvoluntary_ctxsw: Some(0),
            io_read_bytes: Some(io),
            io_write_bytes: Some(io),
            io_rchar_bytes: Some(io),
            io_wchar_bytes: Some(io),
        }
    }

    #[test]
    fn derives_rates_from_adjacent_cumulative_samples() {
        let points = timeline(
            &[
                sample(0, 0, 100, 0, 0),
                sample(1_000_000_000, 50, 150, 10, 200),
                sample(2_000_000_000, 150, 150, 20, 500),
            ],
            100,
        );
        assert_eq!(points.len(), 3);
        assert_eq!(points[0].elapsed_nanos, 0);
        assert_eq!(points[0].cpu_percent, None);
        assert_eq!(points[1].cpu_percent, Some(50.0));
        assert_eq!(points[1].context_switch_delta, Some(10));
        assert_eq!(points[1].io_read_delta, Some(200));
        assert_eq!(points[2].elapsed_nanos, 2_000_000_000);
    }

    #[test]
    fn unavailable_and_zero_duration_pairs_stay_unavailable() {
        let mut first = sample(0, 0, 100, 0, 0);
        let mut second = sample(0, 100, 100, 10, 200);
        first.io_read_bytes = None;
        second.io_read_bytes = None;
        let points = timeline(&[first, second], 100);
        assert_eq!(points[1].cpu_percent, None);
        assert_eq!(points[1].io_read_delta, None);
    }

    #[test]
    fn empty_input_has_no_timeline() {
        assert!(timeline(&[], 100).is_empty());
    }
}
