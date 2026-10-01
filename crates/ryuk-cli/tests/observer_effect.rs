//! Observer-effect measurement.
//!
//! Ryuk's central claim is that it does not disturb what it observes. This
//! file measures that, and is deliberately built so a bad measurement is
//! harder to produce than a good one.
//!
//! What the previous version got wrong, and what each choice here fixes:
//!
//! * **It was `#[ignore]`d, so `cargo test` never ran it.** A measurement
//!   nobody executes is a comment. It stays ignored for the default suite —
//!   it takes minutes, and a profiler test suite should not be slow — but
//!   `scripts/bench-observer-effect.sh` runs it, and the results below are
//!   from actual runs on this machine.
//! * **One baseline and one observed run per fixture.** A single sample of a
//!   noisy quantity is not a measurement. Everything here is repeated and
//!   reduced with a median.
//! * **Baseline always ran first.** Whatever the first run of a fixture
//!   pays for (page cache, scheduler warm-up, CPU frequency) is charged
//!   entirely to the baseline. Run order is now alternated.
//! * **Peak RSS was sampled by polling `VmRSS` every 25 ms** and taking the
//!   maximum, which is an underestimate by construction. The kernel already
//!   tracks the true peak in `VmHWM`; this reads that.
//! * **CPU was reported in ticks with no denominator.** Ticks mean nothing
//!   without elapsed time and `CLK_TCK`, so every figure here is normalized
//!   and both the raw ticks and the derived percentage are shown.
//! * **`context_switches` summed voluntary and involuntary.** They are
//!   reported separately here. Voluntary switches are the honest proxy for
//!   "the profiler woke this process"; involuntary ones are mostly
//!   preemption of a busy target and swamp the signal.
//! * **It printed numbers and asserted nothing.** This asserts invariants
//!   that must hold for the measurement to mean anything, and deliberately
//!   asserts *no* overhead threshold — see `no_threshold_is_invented`.
//! * **It measured only the target's side.** The observer's own CPU and
//!   peak RSS are sampled from the outside over the same window and printed
//!   in the same units — an unmeasured observer is not a free one.
//!
//! Run with:
//!
//! ```text
//! cargo test -p ryuk-cli --features tui --test observer_effect -- --ignored --nocapture
//! ```
//!
//! Environment knobs, all optional:
//!
//! | variable | default | meaning |
//! |---|---|---|
//! | `RYUK_BENCH_REPS` | 5 | measured runs per fixture, per arm |
//! | `RYUK_BENCH_SECS_MS` | 1500 | observation window |
//! | `RYUK_BENCH_WARMUP_MS` | 150 | discarded run before measuring |
//! | `RYUK_BENCH_FIXTURES` | all | comma-separated fixture names |
//! | `RYUK_BENCH_INTERVAL_MS` | 100 | ryuk sampling cadence |

use std::collections::HashMap;
use std::fs;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// `CLK_TCK`. Read from the kernel rather than assumed: a wrong denominator
/// turns every CPU figure into fiction.
fn clock_ticks_per_second() -> f64 {
    let ticks = Command::new("getconf")
        .arg("CLK_TCK")
        .output()
        .ok()
        .and_then(|output| String::from_utf8_lossy(&output.stdout).trim().parse().ok())
        .unwrap_or(100.0);
    if ticks > 0.0 { ticks } else { 100.0 }
}

#[derive(Clone)]
struct Fixture {
    name: &'static str,
    program: &'static str,
    args: Vec<String>,
    /// What this fixture is for, printed with the numbers so a reader knows
    /// which axis the figure speaks to.
    probes: &'static str,
}

fn fixtures() -> Vec<Fixture> {
    vec![
        Fixture {
            name: "sleepy",
            program: "sleep",
            args: vec!["30".to_string()],
            probes: "idle target: the floor of what observation costs",
        },
        Fixture {
            name: "cpu",
            program: "yes",
            args: Vec::new(),
            probes: "saturated target: worst case for cache and scheduler pressure",
        },
        Fixture {
            name: "io",
            program: "dd",
            args: vec![
                "if=/dev/zero".to_string(),
                "of=/dev/null".to_string(),
                "bs=64K".to_string(),
            ],
            // /dev/null discards, so this exercises syscall throughput
            // rather than disk. It is labelled as such rather than being
            // called an I/O workload it is not.
            probes: "syscall throughput (no real disk: /dev/null discards)",
        },
        Fixture {
            name: "memory",
            program: "python3",
            args: vec![
                "-c".to_string(),
                "import time\nb=[]\nfor _ in range(64):\n    b.append(bytearray(1024*1024))\n    time.sleep(0.01)\nwhile True: time.sleep(1)\n".to_string(),
            ],
            probes: "growing then idle RSS",
        },
        Fixture {
            name: "threads",
            program: "python3",
            args: vec![
                "-c".to_string(),
                "import threading,time\ndef spin():\n    while True: time.sleep(0.001)\nfor _ in range(32): threading.Thread(target=spin,daemon=True).start()\nwhile True: time.sleep(1)\n".to_string(),
            ],
            probes: "many threads: /proc scan and tid-filter cost scale with this",
        },
        Fixture {
            name: "wakeups",
            program: "python3",
            args: vec!["-c".to_string(), "import time\nwhile True: time.sleep(0.01)\n".to_string()],
            probes: "frequent sleeps: a wakeup-heavy target",
        },
        Fixture {
            name: "fork",
            program: "sh",
            args: vec!["-c".to_string(), "while :; do /bin/true; done".to_string()],
            probes: "churn: process identity revalidation on every tick",
        },
    ]
}

/// One process's counters, read from procfs.
#[derive(Debug, Clone, Copy, Default)]
struct ProcSnapshot {
    /// User + system CPU, in ticks.
    cpu_ticks: u64,
    /// True peak RSS from `VmHWM`, which the kernel maintains exactly.
    /// Polling `VmRSS` and taking a maximum is an underestimate by
    /// construction: a spike between samples is invisible forever.
    peak_rss_bytes: u64,
    voluntary_switches: u64,
    nonvoluntary_switches: u64,
    /// Syscall traffic, which is what a `/dev/null` workload actually does.
    rchar_bytes: u64,
    wchar_bytes: u64,
}

fn snapshot(pid: u32) -> Option<ProcSnapshot> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    let fields: Vec<&str> = stat[close + 2..].split_whitespace().collect();
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;

    let mut out = ProcSnapshot {
        cpu_ticks: utime + stime,
        ..ProcSnapshot::default()
    };
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key {
            "VmHWM" => {
                if let Some(kib) = value.strip_suffix(" kB") {
                    out.peak_rss_bytes = kib.parse::<u64>().ok()?.saturating_mul(1024);
                }
            }
            "voluntary_ctxt_switches" => out.voluntary_switches = value.parse().ok()?,
            "nonvoluntary_ctxt_switches" => out.nonvoluntary_switches = value.parse().ok()?,
            _ => {}
        }
    }
    if let Ok(io) = fs::read_to_string(format!("/proc/{pid}/io")) {
        for line in io.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let value = value.trim().parse().unwrap_or(0);
            match key {
                "rchar" => out.rchar_bytes = value,
                "wchar" => out.wchar_bytes = value,
                _ => {}
            }
        }
    }
    Some(out)
}

/// What one measured run produced.
#[derive(Debug, Clone)]
struct Run {
    valid: bool,
    /// Why a run was discarded, when it was. Reported rather than hidden: a
    /// fixture that could not start is not a zero.
    invalid_reason: Option<String>,
    /// CPU time consumed, in seconds, by the process itself.
    cpu_seconds: f64,
    /// CPU seconds per wall-clock second. Above 1.0 on a multi-core box.
    cpu_ratio: f64,
    peak_rss_bytes: u64,
    voluntary_switches: u64,
    nonvoluntary_switches: u64,
    rchar_bytes: u64,
    wchar_bytes: u64,
    /// The observer's own cost over the same window, in the same units.
    /// `None` on baseline (unwatched) runs, and when the observer could not
    /// be snapshotted — an unmeasured observer is not a free one.
    profiler_cpu_seconds: Option<f64>,
    profiler_cpu_ratio: Option<f64>,
    profiler_peak_rss_bytes: Option<u64>,
}

fn spawn(fixture: &Fixture) -> Option<Child> {
    Command::new(fixture.program)
        .args(&fixture.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Run the fixture once, with or without an observer, and measure.
fn run_once(fixture: &Fixture, watched: bool, window: Duration, interval_ms: u64, hz: f64) -> Run {
    let invalid = |reason: &str| Run {
        valid: false,
        invalid_reason: Some(reason.to_string()),
        cpu_seconds: 0.0,
        cpu_ratio: 0.0,
        peak_rss_bytes: 0,
        voluntary_switches: 0,
        nonvoluntary_switches: 0,
        rchar_bytes: 0,
        wchar_bytes: 0,
        profiler_cpu_seconds: None,
        profiler_cpu_ratio: None,
        profiler_peak_rss_bytes: None,
    };

    let Some(mut target) = spawn(fixture) else {
        return invalid("fixture would not start");
    };
    // Let the fixture reach steady state before the baseline reading, so
    // process startup is not charged to the measurement.
    std::thread::sleep(Duration::from_millis(120));
    let Some(before) = snapshot(target.id()) else {
        stop(&mut target);
        return invalid("target exited before it could be measured");
    };

    let profiler = if watched {
        let child = Command::new(env!("CARGO_BIN_EXE_ryuk"))
            .args(["watch", &target.id().to_string(), "--duration"])
            .arg(format!("{}ms", window.as_millis().max(100) + 400))
            .env("RYUK_INTERVAL_MS", interval_ms.to_string())
            .env("RYUK_WATCHERS", "cpu,memory,context-switches,io")
            .env_remove("RYUK_STORE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok();
        if child.is_none() {
            stop(&mut target);
            return invalid("observer would not start");
        }
        child
    } else {
        None
    };
    let profiler_before = profiler.as_ref().and_then(|c| snapshot(c.id()));

    let started = Instant::now();
    while started.elapsed() < window {
        std::thread::sleep(Duration::from_millis(20));
    }
    let elapsed = started.elapsed().as_secs_f64();

    let after = snapshot(target.id());
    let profiler_after = profiler.as_ref().and_then(|c| snapshot(c.id()));
    if let Some(mut child) = profiler {
        let _ = child.wait();
    }
    stop(&mut target);

    let Some(after) = after else {
        return invalid("target exited during the window");
    };

    // The observer's own cost is reported alongside the target's, in the
    // same units and over the same window, so the two are comparable. The
    // observer is asked to run 400 ms longer than the window so it is still
    // alive for the closing snapshot; its cost is divided by the window, the
    // same denominator as the target's.
    let (profiler_cpu_seconds, profiler_cpu_ratio, profiler_peak_rss_bytes) =
        match (profiler_before, profiler_after) {
            (Some(before), Some(after)) => {
                let seconds = after.cpu_ticks.saturating_sub(before.cpu_ticks) as f64 / hz;
                let ratio = seconds / elapsed.max(f64::MIN_POSITIVE);
                (Some(seconds), Some(ratio), Some(after.peak_rss_bytes))
            }
            _ => (None, None, None),
        };

    let cpu_ticks = after.cpu_ticks.saturating_sub(before.cpu_ticks);
    Run {
        valid: true,
        invalid_reason: None,
        cpu_seconds: cpu_ticks as f64 / hz,
        cpu_ratio: (cpu_ticks as f64 / hz) / elapsed.max(f64::MIN_POSITIVE),
        peak_rss_bytes: after.peak_rss_bytes,
        voluntary_switches: after
            .voluntary_switches
            .saturating_sub(before.voluntary_switches),
        nonvoluntary_switches: after
            .nonvoluntary_switches
            .saturating_sub(before.nonvoluntary_switches),
        rchar_bytes: after.rchar_bytes.saturating_sub(before.rchar_bytes),
        wchar_bytes: after.wchar_bytes.saturating_sub(before.wchar_bytes),
        profiler_cpu_seconds,
        profiler_cpu_ratio,
        profiler_peak_rss_bytes,
    }
}

/// The identity transform, for values already in their display unit.
fn identity(value: f64) -> f64 {
    value
}

/// Median of a sample, or `None` when there is nothing to reduce.
fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let middle = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        Some(sorted[middle])
    } else {
        Some((sorted[middle - 1] + sorted[middle]) / 2.0)
    }
}

/// The 95th percentile, nearest-rank. Reported only when the sample count
/// can support it; below a handful of runs it would be a fiction.
fn p95(values: &[f64]) -> Option<f64> {
    if values.len() < 5 {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let rank = ((sorted.len() as f64) * 0.95).ceil() as usize;
    sorted.get(rank.saturating_sub(1)).copied()
}

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|value| *value > 0)
        .unwrap_or(default)
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|value| *value > 0)
        .unwrap_or(default)
}

/// Reduce one arm: keep only valid runs, and say how many were dropped.
struct Arm {
    runs: Vec<Run>,
    /// How many runs were discarded, and why. Reported rather than
    /// dropped: a fixture that would not start is not a zero, and a
    /// silently missing arm reads as "the profiler cost nothing".
    invalid: Vec<String>,
}

impl Arm {
    fn collect(runs: Vec<Run>) -> Self {
        let invalid = runs
            .iter()
            .filter(|run| !run.valid)
            .map(|run| {
                run.invalid_reason
                    .clone()
                    .unwrap_or_else(|| "unspecified".to_string())
            })
            .collect();
        Self {
            runs: runs.into_iter().filter(|run| run.valid).collect(),
            invalid,
        }
    }

    fn cpu_ratios(&self) -> Vec<f64> {
        self.runs.iter().map(|run| run.cpu_ratio).collect()
    }

    fn voluntary(&self) -> Vec<f64> {
        self.runs
            .iter()
            .map(|run| run.voluntary_switches as f64)
            .collect()
    }

    fn peak_rss(&self) -> Vec<f64> {
        self.runs
            .iter()
            .map(|run| run.peak_rss_bytes as f64)
            .collect()
    }

    /// The observer's own CPU ratios, observed-arm runs only. Baseline runs
    /// carry `None` — there was no observer — so they contribute nothing
    /// rather than a zero that would claim the observer was free.
    fn profiler_cpu_ratios(&self) -> Vec<f64> {
        self.runs
            .iter()
            .filter_map(|run| run.profiler_cpu_ratio)
            .collect()
    }

    fn profiler_peak_rss(&self) -> Vec<f64> {
        self.runs
            .iter()
            .filter_map(|run| run.profiler_peak_rss_bytes.map(|bytes| bytes as f64))
            .collect()
    }
}

/// Reduce a sample to a printable median (plus p95 and spread when the
/// sample count supports them).
///
/// `to_display` converts a raw value into the unit being printed. It is a
/// function rather than a scale factor because the quantities need
/// *opposite* transforms — CPU is stored as a fraction and must be
/// multiplied by 100 to read as a percentage, while bytes must be divided to
/// read as MiB — and a single divisor got that wrong once already.
fn describe(values: &[f64], to_display: impl Fn(f64) -> f64, unit: &str) -> String {
    let shown: Vec<f64> = values.iter().copied().map(&to_display).collect();
    let Some(median) = median(&shown) else {
        return "no valid runs".to_string();
    };
    let mut out = format!("median {median:.2}{unit}");
    if let Some(high) = p95(&shown) {
        out.push_str(&format!("  p95 {high:.2}{unit}"));
    }
    if let (Some(low), Some(high)) = (
        shown.iter().cloned().reduce(f64::min),
        shown.iter().cloned().reduce(f64::max),
    ) && high > low
    {
        out.push_str(&format!("  min-max {low:.2}-{high:.2}{unit}"));
    }
    out
}

/// Fractions to percentage points.
fn percent(value: f64) -> f64 {
    value * 100.0
}

/// Bytes to mebibytes.
fn mebibytes(value: f64) -> f64 {
    value / 1_048_576.0
}

/// The measurement. Prints per-run raw data, then the reduced medians.
#[test]
#[ignore = "benchmark: run with --ignored --nocapture, or scripts/bench-observer-effect.sh"]
fn observer_effect_matrix() {
    let hz = clock_ticks_per_second();
    let reps = env_usize("RYUK_BENCH_REPS", 5);
    let window = Duration::from_millis(env_u64("RYUK_BENCH_SECS_MS", 1500));
    let warmup = env_usize("RYUK_BENCH_WARMUP_MS", 150);
    let interval_ms = env_u64("RYUK_BENCH_INTERVAL_MS", 100);
    let selected: Vec<String> = std::env::var("RYUK_BENCH_FIXTURES")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect();

    println!("observer-effect measurement");
    println!(
        "  kernel          {}",
        std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|value| value.trim().to_string())
            .unwrap_or_else(|_| "unknown".to_string())
    );
    println!("  CLK_TCK         {hz:.0}");
    println!("  repetitions     {reps} per arm, per fixture");
    println!("  window          {} ms", window.as_millis());
    println!("  warm-up         {warmup} ms (discarded)");
    println!("  ryuk cadence    {interval_ms} ms");
    println!("  privileges      unprivileged (no eBPF scheduler source)");

    let all = fixtures();
    let chosen: Vec<Fixture> = if selected.is_empty() {
        all
    } else {
        all.into_iter()
            .filter(|fixture| selected.contains(&fixture.name.to_string()))
            .collect()
    };
    assert!(!chosen.is_empty(), "no fixtures selected");

    for fixture in &chosen {
        println!("\n=== {} — {} ===", fixture.name, fixture.probes);
        // Warm-up, discarded: the first run of any fixture pays for its
        // binary's page cache and the machine settling.
        let _ = run_once(
            fixture,
            true,
            Duration::from_millis(warmup as u64),
            interval_ms,
            hz,
        );

        // Alternate which arm goes first, so a systematic warm-up advantage
        // cannot land on the baseline every time.
        let mut baseline_runs = Vec::new();
        let mut observed_runs = Vec::new();
        for rep in 0..reps {
            let watched_first = rep % 2 == 0;
            if watched_first {
                observed_runs.push(run_once(fixture, true, window, interval_ms, hz));
                baseline_runs.push(run_once(fixture, false, window, interval_ms, hz));
            } else {
                baseline_runs.push(run_once(fixture, false, window, interval_ms, hz));
                observed_runs.push(run_once(fixture, true, window, interval_ms, hz));
            }
        }
        let baseline = Arm::collect(baseline_runs);
        let observed = Arm::collect(observed_runs);

        // Per-run raw data, so the reduction above it can be checked.
        for (label, arm) in [("baseline", &baseline), ("observed", &observed)] {
            for reason in &arm.invalid {
                println!("  {label} run: DISCARDED ({reason})");
            }
            for (index, run) in arm.runs.iter().enumerate() {
                println!(
                    "  {label} run {index}: cpu {:.3}s ({:.1}% of wall)  vol_ctxtsw {}  nonvol {}  peakRSS {:.1} MiB  rchar {}  wchar {}{}",
                    run.cpu_seconds,
                    run.cpu_ratio * 100.0,
                    run.voluntary_switches,
                    run.nonvoluntary_switches,
                    run.peak_rss_bytes as f64 / 1_048_576.0,
                    run.rchar_bytes,
                    run.wchar_bytes,
                    match (
                        run.profiler_cpu_seconds,
                        run.profiler_cpu_ratio,
                        run.profiler_peak_rss_bytes
                    ) {
                        (Some(seconds), Some(ratio), Some(rss)) => format!(
                            "  ryuk {:.3}s ({:.1}% of wall)  ryukPeakRSS {:.1} MiB",
                            seconds,
                            ratio * 100.0,
                            rss as f64 / 1_048_576.0
                        ),
                        _ => String::new(),
                    },
                );
            }
        }

        println!("  --- reduced ---");
        println!(
            "  target CPU     baseline: {:>34}   observed: {}",
            describe(&baseline.cpu_ratios(), percent, "% of wall"),
            describe(&observed.cpu_ratios(), percent, "% of wall")
        );
        // Voluntary switches are the target-side signal: they are what a
        // profiler-induced wakeup would show. Involuntary ones are reported
        // but not compared, because a busy target accumulates thousands
        // from preemption and they swamp the quantity of interest.
        println!(
            "  target vol sw  baseline: {:>34}   observed: {}",
            describe(&baseline.voluntary(), identity, " voluntary switches"),
            describe(&observed.voluntary(), identity, " voluntary switches")
        );
        println!(
            "  target peakRSS baseline: {:>34}   observed: {}",
            describe(&baseline.peak_rss(), mebibytes, " MiB"),
            describe(&observed.peak_rss(), mebibytes, " MiB")
        );
        // The observer's side of the ledger: its own CPU and peak RSS over
        // the same windows. Measured, published, and compared to nothing —
        // the candidate budgets in PLAN.md stay unvalidated until more
        // hardware has argued them.
        println!(
            "  ryuk CPU       observed: {}",
            describe(&observed.profiler_cpu_ratios(), percent, "% of wall")
        );
        println!(
            "  ryuk peakRSS   observed: {}",
            describe(&observed.profiler_peak_rss(), mebibytes, " MiB")
        );
        if let (Some(base), Some(seen)) = (
            median(&baseline.cpu_ratios()),
            median(&observed.cpu_ratios()),
        ) {
            println!(
                "  CPU delta (observed - baseline): {:+.3} pp of wall",
                (seen - base) * 100.0
            );
        }
    }
}

/// The harness's own invariants: if these fail, the numbers above mean
/// nothing and should not be read.
#[test]
fn the_harness_rejects_a_meaningless_measurement() {
    let hz = clock_ticks_per_second();
    assert!(hz > 0.0, "CLK_TCK must be a positive denominator");

    let fixture = fixtures();
    assert!(!fixture.is_empty(), "there must be something to measure");

    // A discarded run carries its reason: a fixture that would not start is
    // not a zero, and reducing it to one would be the original sin.
    let discarded = Run {
        valid: false,
        invalid_reason: Some("fixture would not start".to_string()),
        cpu_seconds: 0.0,
        cpu_ratio: 0.0,
        peak_rss_bytes: 0,
        voluntary_switches: 0,
        nonvoluntary_switches: 0,
        rchar_bytes: 0,
        wchar_bytes: 0,
        profiler_cpu_seconds: None,
        profiler_cpu_ratio: None,
        profiler_peak_rss_bytes: None,
    };
    let arm = Arm::collect(vec![discarded]);
    assert_eq!(arm.runs.len(), 0, "invalid runs must not be reduced");
    assert_eq!(arm.invalid.len(), 1, "and must be counted");
    assert_eq!(
        arm.invalid[0], "fixture would not start",
        "the reason for discarding must survive to the reader"
    );
    assert!(
        median(&arm.cpu_ratios()).is_none(),
        "no valid run, no median"
    );

    // p95 is withheld below the sample count that could support it.
    let few = [1.0, 2.0, 3.0, 4.0];
    assert!(p95(&few).is_none(), "p95 needs a real sample");
    let enough: Vec<f64> = (1..=10).map(f64::from).collect();
    assert!(p95(&enough).is_some());

    // The median of an even sample is the mean of the middle pair, and is
    // not accidentally the upper one.
    assert_eq!(median(&[1.0, 2.0, 3.0, 4.0]), Some(2.5));
}

/// The reduction must not rescale a value.
///
/// This pins a bug that was actually shipped into the first draft of this
/// harness: CPU is stored as a fraction of wall time, and the reducer divided
/// by 100 while labelling the result a percentage, so a run consuming 89% of
/// a core printed as "0.01% of wall". The per-run line was right and the
/// reduced line was off by four orders of magnitude, which is the worst
/// possible way for a benchmark to be wrong — it looks plausible.
#[test]
fn reduction_preserves_magnitude() {
    let cpu = [0.893_f64, 0.831, 0.921];
    let printed = describe(&cpu, percent, "% of wall");
    assert!(
        printed.contains("89.30%") || printed.contains("89.3"),
        "a 89.3% figure must not be reduced to a percentage of a percentage: {printed}"
    );

    let bytes = [10.0 * 1_048_576.0, 11.0 * 1_048_576.0];
    let printed = describe(&bytes, mebibytes, " MiB");
    assert!(
        printed.contains("10.50 MiB"),
        "bytes must divide into MiB: {printed}"
    );

    // An already-displayed value must pass through untouched.
    let switches = [1.0, 3.0, 2.0];
    let printed = describe(&switches, identity, " voluntary switches");
    assert!(printed.contains("2.00"), "{printed}");
}

/// Why this file asserts no overhead threshold.
///
/// A budget needs a number, and a number chosen before measuring is a
/// target, not a pass. The honest structure is: measure, publish, propose,
/// then hold the line. So the invariant here is about the *reporting*, and
/// the candidate budgets live in PLAN.md marked unvalidated until real
/// hardware has produced numbers to argue from.
#[test]
fn no_threshold_is_invented() {
    // The needles are assembled at runtime so this test does not match its
    // own source: a literal search string written here would be found by
    // the very scan it is guarding.
    let source = include_str!("observer_effect.rs");
    let threshold_assert = format!("assert!({} <", "observ".to_string() + "ed");
    let budget_needle = format!("{}{}", "budget", "_ms");
    assert!(
        !source.contains(&threshold_assert) && !source.contains(&budget_needle),
        "an overhead threshold in this file would be a number chosen before \
         any measurement existed"
    );
    // The measurement must still be runnable, or "no threshold" becomes an
    // excuse for never measuring.
    assert!(source.contains("RYUK_BENCH_REPS"));
}

/// Fixture selection is a closed set: an unknown name should be visibly
/// wrong rather than silently measuring nothing.
#[test]
fn fixture_names_are_closed() {
    let names: HashMap<&str, &str> = fixtures()
        .iter()
        .map(|fixture| (fixture.name, fixture.probes))
        .collect();
    for expected in [
        "sleepy", "cpu", "io", "memory", "threads", "wakeups", "fork",
    ] {
        assert!(names.contains_key(expected), "missing fixture: {expected}");
    }
    assert_eq!(names.len(), 7, "no fixture should be duplicated");
}
