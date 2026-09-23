//! `ryuk watch` — the core sampler loop (PROJECT_GUIDE §1, Runtime Flow).
//!
//! Every timing decision is anchored on `Instant` deadlines derived from
//! the previous *absolute* deadline. A loop that sleeps for `interval`
//! each iteration accumulates drift; over hours that becomes bucket
//! boundaries that lie by minutes.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use ryuk_collect::{CollectError, ProcfsWatcher, clock_ticks_per_second};
use ryuk_core::plan::{ObservationPlan, WATCHER_CONTEXT_SWITCHES, WATCHER_CPU, WATCHER_MEMORY};
use ryuk_core::sample::RawSample;
use usage::{Args, RunWith};

use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_USAGE};
use crate::settings::Settings;

/// Bytes in a kibibyte, for IEC byte formatting in the report.
const BYTES_PER_KIB: f64 = 1024.0;
/// Percent conversion factor for CPU ratios.
const PERCENT: f64 = 100.0;
/// The watcher names this phase knows. Validated so a typo in
/// `watchers` fails loudly instead of silently reporting nothing.
const KNOWN_WATCHERS: [&str; 3] = [WATCHER_CPU, WATCHER_MEMORY, WATCHER_CONTEXT_SWITCHES];

/// A process to watch, given on the command line as a numeric PID.
///
/// Later phases accept other target forms (spawning a command); Phase 1
/// watches a process that already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetSpec {
    /// The numeric process id.
    pub pid: i32,
}

/// Why a command-line word could not be read as a target process.
#[derive(Debug)]
pub struct TargetSpecError(String);

impl std::fmt::Display for TargetSpecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TargetSpecError {}

impl std::str::FromStr for TargetSpec {
    type Err = TargetSpecError;

    fn from_str(word: &str) -> Result<Self, Self::Err> {
        match word.parse::<i32>() {
            Ok(pid) if pid > 0 => Ok(TargetSpec { pid }),
            _ => Err(TargetSpecError(format!(
                "'{word}' is not a process id (a numeric PID is required)"
            ))),
        }
    }
}

/// Watch one process and print a plain-text report when the run ends.
#[derive(Args, Debug)]
pub struct Watch {
    /// PID of the process to watch.
    pub target: TargetSpec,

    /// How long to watch, e.g. "10s", "5m", "1h30m". Overrides
    /// `duration` from settings; one of the two is required.
    #[usage(long)]
    pub duration: Option<String>,

    /// Milliseconds between samples, overriding `interval_ms` from
    /// settings for this run.
    #[usage(long, setting = "interval_ms")]
    pub interval_ms: Option<u64>,
}

impl<'a> RunWith<&'a Settings> for Watch {
    type Output = ExitCode;

    fn run_with(self, settings: &'a Settings) -> Self::Output {
        run(self, settings)
    }
}

/// How a run ended — printed as the closing line of the report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunOutcome {
    /// The requested duration elapsed with the target still alive.
    DurationElapsed,
    /// The target exited mid-run, after the given sample index.
    TargetExited { tick: u64 },
    /// The PID came back as a different process (kernel PID reuse).
    IdentityChanged { tick: u64 },
}

impl RunOutcome {
    fn describe(self) -> String {
        match self {
            RunOutcome::DurationElapsed => "target still running at duration end".to_string(),
            RunOutcome::TargetExited { tick } => format!("target exited after tick {tick}"),
            RunOutcome::IdentityChanged { tick } => {
                format!("pid reused by a different process after tick {tick}")
            }
        }
    }
}

/// Run one watch: resolve the duration, attach, sample on absolute
/// deadlines, then print the plain report (theming is Phase 5).
fn run(args: Watch, settings: &Settings) -> ExitCode {
    // The flag wins over the resolved setting for this run (the CLI layer
    // is part of the same resolution, but the flag is per-invocation).
    let interval_ms = args.interval_ms.unwrap_or(settings.interval_ms);
    if interval_ms == 0 {
        eprintln!("ryuk: `interval_ms` must be at least 1");
        return ExitCode::from(EXIT_USAGE);
    }
    let interval = Duration::from_millis(interval_ms);

    let duration_text = args.duration.as_deref().or(settings.duration.as_deref());
    let Some(duration_text) = duration_text else {
        eprintln!(
            "ryuk: no duration given — pass --duration (e.g. --duration 10s) \
             or set `duration` in ryuk.toml"
        );
        return ExitCode::from(EXIT_USAGE);
    };
    let duration = match parse_duration(duration_text) {
        Ok(duration) => duration,
        Err(message) => {
            eprintln!("ryuk: {message}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    if let Err(message) = validate_watchers(settings) {
        eprintln!("ryuk: {message}");
        return ExitCode::from(EXIT_USAGE);
    }

    let pid = args.target.pid;
    let watcher = match ProcfsWatcher::attach(pid) {
        Ok(watcher) => watcher,
        // Target missing *at start* is a usage error (exit 1): the
        // command line named something that is not there.
        Err(CollectError::NoSuchProcess(_)) => {
            eprintln!("ryuk: no process with pid {pid}");
            return ExitCode::from(EXIT_USAGE);
        }
        Err(error) => {
            eprintln!("ryuk: cannot attach to pid {pid}: {error}");
            return ExitCode::from(EXIT_RUN_FAILED);
        }
    };
    tracing::info!(pid, start_time = watcher.start_time(), "watching process");

    let hz = clock_ticks_per_second();
    let started = Instant::now();
    let end = started + duration;
    let mut next_deadline = started;
    let plan = ObservationPlan::from_watchers(&settings.watchers, settings.pss_every_n_ticks);
    let mut samples: Vec<RawSample> = Vec::new();
    let mut last_sample_at = started;

    let outcome = loop {
        // The sample *is* the liveness check: a dead target surfaces as
        // NoSuchProcess here, and a recycled PID as ProcessIdentityChanged.
        match watcher.sample_with_plan(&plan) {
            Ok(sample) => {
                samples.push(sample);
                last_sample_at = Instant::now();
            }
            Err(CollectError::NoSuchProcess(_)) => {
                break RunOutcome::TargetExited {
                    tick: samples.len() as u64,
                };
            }
            Err(CollectError::ProcessIdentityChanged(_)) => {
                break RunOutcome::IdentityChanged {
                    tick: samples.len() as u64,
                };
            }
            Err(error) => {
                eprintln!("ryuk: sampling failed: {error}");
                return ExitCode::from(EXIT_RUN_FAILED);
            }
        }

        // Absolute deadlines, never `sleep(interval)` per iteration: the
        // next deadline derives from the previous one, so wake-up jitter
        // cannot accumulate into drift over a long run.
        next_deadline += interval;
        if Instant::now() >= end {
            break RunOutcome::DurationElapsed;
        }
        // Wake at the earlier of the next tick and the end of the run.
        let wake = next_deadline.min(end);
        let now = Instant::now();
        if wake > now {
            std::thread::sleep(wake - now);
        }
    };

    let elapsed = last_sample_at
        .saturating_duration_since(started)
        .as_secs_f64();
    tracing::info!(samples = samples.len(), outcome = %outcome.describe(), "run finalized");

    Report {
        pid,
        start_time: watcher.start_time(),
        interval,
        elapsed_secs: elapsed,
        samples: &samples,
        outcome,
        hz,
        settings,
    }
    .print();

    ExitCode::from(EXIT_OK)
}

/// Everything the plain report needs, computed once at finalize.
struct Report<'a> {
    pid: i32,
    start_time: u64,
    /// The configured sampling interval. Display-only context for the
    /// header line: every rate divides cumulative deltas by per-pair
    /// monotonic elapsed time, never by this value.
    interval: Duration,
    /// Wall-clock time the run lasted. Display-only, like `interval`.
    elapsed_secs: f64,
    samples: &'a [RawSample],
    outcome: RunOutcome,
    hz: u64,
    settings: &'a Settings,
}

impl Report<'_> {
    /// Print the unstyled report.
    ///
    /// Content is deliberately flavorless here: Death Note framing lives
    /// in `ryuk-report` (Phase 5) and never in the data path.
    fn print(&self) {
        let n = self.samples.len();
        println!("ryuk watch — plain report");
        println!(
            "  target      pid {} (kernel start tick {})",
            self.pid, self.start_time
        );
        println!(
            "  run         {n} sample(s) over {:.1}s, interval {} ms",
            self.elapsed_secs,
            self.interval.as_millis()
        );
        println!("  outcome     {}", self.outcome.describe());

        if watcher_enabled(self.settings, "cpu") {
            println!(
                "  cpu         mean {:.2}%   peak {:.2}%",
                self.mean_cpu_pct(),
                self.peak_cpu_pct()
            );
        }
        if watcher_enabled(self.settings, "memory") {
            let rss: Vec<f64> = self
                .samples
                .iter()
                .filter_map(|s| s.rss_bytes)
                .map(|b| b as f64)
                .collect();
            println!(
                "  memory rss  mean {}   peak {}",
                fmt_bytes(mean(&rss)),
                fmt_bytes(peak(&rss))
            );
            let pss: Vec<f64> = self
                .samples
                .iter()
                .filter_map(|s| s.pss_bytes)
                .map(|bytes| bytes as f64)
                .collect();
            if pss.is_empty() {
                println!(
                    "  memory pss  unavailable (not collected or smaps_rollup not readable here)"
                );
            } else {
                println!(
                    "  memory pss  mean {}   peak {}",
                    fmt_bytes(mean(&pss)),
                    fmt_bytes(peak(&pss))
                );
            }
        }
        if watcher_enabled(self.settings, "context-switches") {
            println!(
                "  ctxsw       mean {:.1}/s   peak {} in one interval",
                self.mean_ctxsw_per_sec(),
                self.peak_ctxsw()
            );
            println!(
                "              (context-switch proxy; not wakeups — eBPF tracing is a later phase)"
            );
        }
    }

    /// Per-interval CPU percentages: each consecutive pair's tick delta
    /// over its own monotonic elapsed time. A delayed sample widens its
    /// own window instead of pretending the configured interval held.
    fn cpu_pcts(&self) -> Vec<f64> {
        self.samples
            .windows(2)
            .filter_map(|pair| {
                let ticks = pair[1].cpu_ticks_since(&pair[0])?;
                let secs = pair[1].elapsed_since(&pair[0]).as_secs_f64();
                if secs <= 0.0 {
                    return None;
                }
                Some((ticks as f64 / self.hz as f64) / secs * PERCENT)
            })
            .collect()
    }

    /// Mean CPU across the run: the sum of tick deltas over the sum of
    /// monotonic elapsed time.
    fn mean_cpu_pct(&self) -> f64 {
        let mut ticks: u64 = 0;
        let mut secs = 0.0;
        for pair in self.samples.windows(2) {
            let Some(delta) = pair[1].cpu_ticks_since(&pair[0]) else {
                continue;
            };
            ticks += delta;
            secs += pair[1].elapsed_since(&pair[0]).as_secs_f64();
        }
        if secs <= 0.0 {
            return 0.0;
        }
        (ticks as f64 / self.hz as f64) / secs * PERCENT
    }

    /// Worst single-interval CPU — a spike hides inside a mean.
    fn peak_cpu_pct(&self) -> f64 {
        peak(&self.cpu_pcts())
    }

    /// Average context switches per second: the sum of counter deltas
    /// over the sum of monotonic elapsed time. A proxy, reported under
    /// its honest name (PLAN.md section 4, task 0.3).
    fn mean_ctxsw_per_sec(&self) -> f64 {
        let (total, secs) = self.ctxsw_totals();
        if secs <= 0.0 {
            return 0.0;
        }
        total as f64 / secs
    }

    /// Largest single-interval context-switch delta.
    fn peak_ctxsw(&self) -> u64 {
        self.samples
            .windows(2)
            .filter_map(|pair| pair[1].ctxsw_since(&pair[0]))
            .max()
            .unwrap_or(0)
    }

    /// Sum of context-switch deltas plus the monotonic seconds they
    /// span. One shared walk so mean and peak cannot disagree on what
    /// "an interval" means.
    fn ctxsw_totals(&self) -> (u64, f64) {
        let mut total: u64 = 0;
        let mut secs = 0.0;
        for pair in self.samples.windows(2) {
            let Some(delta) = pair[1].ctxsw_since(&pair[0]) else {
                continue;
            };
            total += delta;
            secs += pair[1].elapsed_since(&pair[0]).as_secs_f64();
        }
        (total, secs)
    }
}

/// Mean of a slice; `0.0` when empty (a report must never divide by zero).
fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.iter().sum::<f64>() / values.len() as f64
}

/// Largest value in a slice; `0.0` when empty.
fn peak(values: &[f64]) -> f64 {
    values.iter().copied().fold(0.0, f64::max)
}

/// Human-readable byte count in IEC units.
///
/// `KiB`/`MiB` rather than `KB`/`MB` because smaps reports in KiB while
/// labelling it "kB" — the honest unit is the one that matches the
/// kernel's arithmetic.
fn fmt_bytes(bytes: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes;
    let mut unit = 0;
    while value >= BYTES_PER_KIB && unit + 1 < UNITS.len() {
        value /= BYTES_PER_KIB;
        unit += 1;
    }
    if unit == 0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Parse a duration like `"10s"`, `"5m"`, `"1h30m"`, `"250ms"`.
///
/// A bare number means seconds. Units are `ms`, `s`, `m`, `h`,
/// case-sensitive, and parts accumulate. Zero is rejected: a run with no
/// duration has nothing to report.
fn parse_duration(text: &str) -> Result<Duration, String> {
    let mut rest = text.trim();
    if rest.is_empty() {
        return Err("empty duration (try \"10s\")".to_string());
    }

    let mut total_ms: u64 = 0;
    while !rest.is_empty() {
        let digits_end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if digits_end == 0 {
            return Err(format!(
                "'{text}' is not a duration (expected a number, e.g. \"10s\")"
            ));
        }
        let value: u64 = rest[..digits_end]
            .parse()
            .map_err(|_| format!("'{text}' is not a duration (number too large)"))?;
        rest = &rest[digits_end..];

        let unit_ms: u64 = if let Some(tail) = rest.strip_prefix("ms") {
            rest = tail;
            1
        } else if let Some(tail) = rest.strip_prefix('s') {
            rest = tail;
            1_000
        } else if let Some(tail) = rest.strip_prefix('m') {
            rest = tail;
            60_000
        } else if let Some(tail) = rest.strip_prefix('h') {
            rest = tail;
            3_600_000
        } else if rest.is_empty() {
            // A bare number counts as seconds: `--duration 30`.
            1_000
        } else {
            return Err(format!(
                "'{text}' has an unknown unit in {rest:?} (use ms, s, m, or h)"
            ));
        };
        total_ms = total_ms.saturating_add(value.saturating_mul(unit_ms));
    }

    if total_ms == 0 {
        return Err(format!("duration '{text}' must be greater than zero"));
    }
    Ok(Duration::from_millis(total_ms))
}

/// Reject watcher names this phase does not know, so a typo is a loud
/// config error rather than a silently empty report.
fn validate_watchers(settings: &Settings) -> Result<(), String> {
    for name in &settings.watchers {
        if !KNOWN_WATCHERS.contains(&name.as_str()) {
            return Err(format!(
                "unknown watcher '{name}' in `watchers` (known: {})",
                KNOWN_WATCHERS.join(", ")
            ));
        }
    }
    Ok(())
}

/// Whether a watcher is enabled in the resolved settings.
fn watcher_enabled(settings: &Settings, name: &str) -> bool {
    settings.watchers.iter().any(|watcher| watcher == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `.unwrap()`/`expect()` are fine in tests (AGENT.md rule 2).
    fn settings_with(watchers: &[&str]) -> Settings {
        Settings {
            interval_ms: 1_000,
            duration: None,
            watchers: watchers.iter().map(|w| w.to_string()).collect(),
            pss_every_n_ticks: 10,
        }
    }

    /// Duration parsing accepts the documented forms.
    #[test]
    fn parse_duration_accepts_documented_forms() {
        assert_eq!(parse_duration("10s").unwrap(), Duration::from_secs(10));
        assert_eq!(parse_duration("5m").unwrap(), Duration::from_secs(300));
        assert_eq!(parse_duration("1h").unwrap(), Duration::from_secs(3_600));
        assert_eq!(parse_duration("250ms").unwrap(), Duration::from_millis(250));
        assert_eq!(parse_duration("1h30m").unwrap(), Duration::from_secs(5_400));
        // A bare number means seconds.
        assert_eq!(parse_duration("30").unwrap(), Duration::from_secs(30));
    }

    /// Duration parsing rejects nonsense instead of guessing.
    #[test]
    fn parse_duration_rejects_nonsense() {
        for bad in ["", "   ", "abc", "10x", "s", "h", "0s", "0", "-5s", "10 s"] {
            assert!(parse_duration(bad).is_err(), "{bad:?} should not parse");
        }
    }

    /// Targets are numeric PIDs in this phase.
    #[test]
    fn target_spec_parses_numeric_pids_only() {
        assert_eq!("1234".parse::<TargetSpec>().unwrap().pid, 1234);
        for bad in ["0", "-1", "abc", "12.5", "", " 12"] {
            assert!(
                bad.parse::<TargetSpec>().is_err(),
                "{bad:?} should not parse"
            );
        }
    }

    /// Byte formatting: below a KiB stays bytes, above switches units.
    #[test]
    fn fmt_bytes_uses_iec_units() {
        assert_eq!(fmt_bytes(512.0), "512 B");
        assert_eq!(fmt_bytes(1024.0), "1.0 KiB");
        assert_eq!(fmt_bytes(1536.0), "1.5 KiB");
        assert_eq!(fmt_bytes(20.0 * 1024.0 * 1024.0), "20.0 MiB");
    }

    /// Empty slices are total, never a divide-by-zero.
    #[test]
    fn mean_and_peak_are_total_on_empty_slices() {
        assert_eq!(mean(&[]), 0.0);
        assert_eq!(peak(&[]), 0.0);
    }

    /// An unknown watcher name is a config error, not a silent no-op.
    #[test]
    fn unknown_watcher_is_rejected() {
        assert!(validate_watchers(&settings_with(&["cpu", "cpui"])).is_err());
    }

    /// The default watcher set is exactly what this phase knows.
    #[test]
    fn known_watchers_validate_and_are_enabled() {
        let settings = settings_with(&KNOWN_WATCHERS);
        assert!(validate_watchers(&settings).is_ok());
        for name in KNOWN_WATCHERS {
            assert!(watcher_enabled(&settings, name), "{name} should be enabled");
        }
        assert!(!watcher_enabled(&settings, "idle-cost"));
    }

    /// CPU math derives from cumulative pairs: 50 ticks over a 1s
    /// monotonic window at `CLK_TCK` 100 is 50%. A single sample (or an
    /// empty run) has no pair to derive from and reports 0, never a
    /// divide-by-zero.
    #[test]
    fn cpu_percentages_derive_from_cumulative_pairs() {
        use ryuk_core::time::MonotonicTimestamp;

        let earlier = RawSample {
            timestamp: MonotonicTimestamp::from_nanos(0),
            tick: 0,
            cpu_ticks: Some(1_000),
            rss_bytes: Some(1_024),
            pss_bytes: Some(512),
            voluntary_ctxsw: Some(4),
            nonvoluntary_ctxsw: Some(1),
        };
        let later = RawSample {
            timestamp: MonotonicTimestamp::from_nanos(1_000_000_000),
            tick: 1,
            cpu_ticks: Some(1_050),
            rss_bytes: Some(1_024),
            pss_bytes: Some(512),
            voluntary_ctxsw: Some(8),
            nonvoluntary_ctxsw: Some(3),
        };
        let samples = [earlier, later];
        let settings = settings_with(&KNOWN_WATCHERS);
        let report = Report {
            pid: 1,
            start_time: 1,
            interval: Duration::from_secs(1),
            elapsed_secs: 1.0,
            samples: &samples,
            outcome: RunOutcome::DurationElapsed,
            hz: 100,
            settings: &settings,
        };
        // 50 ticks of 100 per second over a real 1s window = 50%.
        assert!((report.mean_cpu_pct() - 50.0).abs() < 1e-9);
        assert!((report.peak_cpu_pct() - 50.0).abs() < 1e-9);
        // 4 + 2 switches over 1s: mean 6/s, peak 6 in the one interval.
        assert!((report.mean_ctxsw_per_sec() - 6.0).abs() < 1e-9);
        assert_eq!(report.peak_ctxsw(), 6);
        assert_eq!(later.ctxsw_since(&earlier), Some(6));

        let single = Report {
            samples: &samples[..1],
            ..report
        };
        assert_eq!(single.mean_cpu_pct(), 0.0);
        assert_eq!(single.peak_cpu_pct(), 0.0);
        assert_eq!(single.mean_ctxsw_per_sec(), 0.0);
        assert_eq!(single.peak_ctxsw(), 0);

        let empty = Report {
            elapsed_secs: 0.0,
            samples: &[],
            ..report
        };
        assert_eq!(empty.mean_cpu_pct(), 0.0);
        assert_eq!(empty.peak_cpu_pct(), 0.0);
        assert_eq!(empty.mean_ctxsw_per_sec(), 0.0);
        assert_eq!(empty.peak_ctxsw(), 0);
    }

    /// Unknown (uncollected) intervals are skipped, not zeroed: a run
    /// with CPU disabled reports 0% from no evidence, never from
    /// fabricated zeros.
    #[test]
    fn uncollected_intervals_are_skipped_not_zeroed() {
        use ryuk_core::time::MonotonicTimestamp;

        let mk = |nanos: u64| RawSample {
            timestamp: MonotonicTimestamp::from_nanos(nanos),
            tick: nanos,
            cpu_ticks: None,
            rss_bytes: None,
            pss_bytes: None,
            voluntary_ctxsw: None,
            nonvoluntary_ctxsw: None,
        };
        let samples = [mk(0), mk(1_000_000_000)];
        let settings = settings_with(&KNOWN_WATCHERS);
        let report = Report {
            pid: 1,
            start_time: 1,
            interval: Duration::from_secs(1),
            elapsed_secs: 1.0,
            samples: &samples,
            outcome: RunOutcome::DurationElapsed,
            hz: 100,
            settings: &settings,
        };
        assert_eq!(report.mean_cpu_pct(), 0.0);
        assert_eq!(report.peak_cpu_pct(), 0.0);
        assert_eq!(report.mean_ctxsw_per_sec(), 0.0);
        assert_eq!(report.peak_ctxsw(), 0);
    }

    /// A delayed sample widens its own window: the timestamps, not the
    /// configured interval, set the rate denominator.
    #[test]
    fn delayed_sample_widens_its_own_window() {
        use ryuk_core::time::MonotonicTimestamp;

        let mk = |nanos: u64, ticks: u64| RawSample {
            timestamp: MonotonicTimestamp::from_nanos(nanos),
            tick: nanos,
            cpu_ticks: Some(ticks),
            rss_bytes: Some(1),
            pss_bytes: None,
            voluntary_ctxsw: Some(0),
            nonvoluntary_ctxsw: Some(0),
        };
        // 100 ticks over a 2s gap is 50%, even though the configured
        // interval claims 1s — the gap is recorded, not hidden.
        let samples = [mk(0, 0), mk(2_000_000_000, 100)];
        let settings = settings_with(&KNOWN_WATCHERS);
        let report = Report {
            pid: 1,
            start_time: 1,
            interval: Duration::from_secs(1),
            elapsed_secs: 2.0,
            samples: &samples,
            outcome: RunOutcome::DurationElapsed,
            hz: 100,
            settings: &settings,
        };
        assert!((report.mean_cpu_pct() - 50.0).abs() < 1e-9);
    }

    /// Outcomes describe themselves in the report's closing line.
    #[test]
    fn outcomes_describe_themselves() {
        assert_eq!(
            RunOutcome::DurationElapsed.describe(),
            "target still running at duration end"
        );
        assert_eq!(
            RunOutcome::TargetExited { tick: 7 }.describe(),
            "target exited after tick 7"
        );
        assert!(
            RunOutcome::IdentityChanged { tick: 3 }
                .describe()
                .contains("reused")
        );
    }
}
