//! `ryuk watch` — the core sampler loop (PROJECT_GUIDE §1, Runtime Flow).
//!
//! Every timing decision is anchored on `Instant` deadlines derived from
//! the previous *absolute* deadline. A loop that sleeps for `interval`
//! each iteration accumulates drift; over hours that becomes bucket
//! boundaries that lie by minutes.

use std::process::ExitCode;
use std::time::Duration;

use ryuk_collect::{
    CollectError, ProcessDetails, clock_ticks_per_second, monotonic_nanos, process_details,
};
use ryuk_core::plan::ObservationPlan;
use ryuk_runtime::Session;
use usage::{Args, RunWith};

use super::args::{IdentityArgs, TargetSpec, parse_duration};
use super::observe::report::{Report, SchedulerReport};
use super::observe::{
    Cancellation, RunOutcome, SessionStart, arm_policies, attach_live, maybe_scheduler_source,
    run_with_store, unix_secs_now,
};
use super::profile::{apply_profile, validate_watchers};
use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_USAGE};
use crate::settings::Settings;

/// Watch one process and print a plain-text report when the run ends.
///
/// Unlike `attach`, `watch` stays in the foreground and is bounded by
/// `--duration`. Without `--store` it observes and reports without writing
/// history.
///
/// ```bash
/// ryuk watch 1234 --duration 30s
/// ryuk watch 1234 --duration 5m --store ./history.redb
/// ryuk watch 1234 --duration 10m --profile scheduler --tag load-test
/// ```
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

    /// Persist chunked history to this redb file, overriding `store`
    /// from settings for this run. Unset (flag and setting both absent):
    /// observe and report without writing history.
    #[usage(long, setting = "store")]
    pub store: Option<String>,

    /// Publish observations to a local socket while the run proceeds, so
    /// `ryuk tui` can watch it live. Overrides `live` from settings.
    /// `--live` alone means true; `--live false` disables it.
    #[usage(long, setting = "live", default_missing = "true")]
    pub live: Option<bool>,

    /// Do not publish observations for this run, overriding `live` from
    /// settings. Equivalent to `--live false`.
    #[usage(long, conflicts = "--live")]
    pub no_live: bool,

    /// Capture profile: light, balanced, scheduler, evidence, forensic.
    /// Resolves to cadence + watcher set; explicit flags still win. Defaults
    /// to the configured profile or balanced when none is set.
    #[usage(long)]
    pub profile: Option<String>,

    /// Logical workload name, e.g. `my-server`. Recorded as user-supplied;
    /// without it the program name falls back to the process name.
    #[usage(long)]
    pub program: Option<String>,

    /// Version label, e.g. `v2.3.0`. Opaque and unparsed — any string.
    #[usage(long = "program-version")]
    pub version: Option<String>,

    /// Free-form tags, e.g. `--tag release --tag cache-on`. Normalized to
    /// lowercase; duplicates collapse.
    #[usage(long)]
    pub tag: Vec<String>,

    /// User-chosen display name. Never overwritten by metadata changes.
    #[usage(long)]
    pub name: Option<String>,

    /// Experiment/group membership, by name. A reference, not a copy.
    #[usage(long)]
    pub experiment: Option<String>,
}

impl<'a> RunWith<&'a Settings> for Watch {
    type Output = ExitCode;

    fn run_with(self, settings: &'a Settings) -> Self::Output {
        run(self, settings)
    }
}

/// Run one watch: resolve the duration, attach, sample on absolute
/// deadlines, then print the plain report (theming is Phase 5).
#[allow(clippy::needless_borrow)]
fn run(args: Watch, settings: &Settings) -> ExitCode {
    // Apply the profile before reading settings: a profile replaces the
    // cadence and watcher set, so the rest of this function reads those.
    // Validate only after that replacement — a bad value from the config
    // file is irrelevant when a profile overrides it, and validating here
    // used to reject every `--profile` because the placeholder names were
    // not real watchers.
    let mut settings = (*settings).clone();
    if let Some(profile) = args.profile.as_deref()
        && let Err(message) = apply_profile(&mut settings, profile, args.interval_ms)
    {
        eprintln!("ryuk: {message}");
        return ExitCode::from(EXIT_USAGE);
    }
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
    if let Err(message) = validate_watchers(&settings) {
        eprintln!("ryuk: {message}");
        return ExitCode::from(EXIT_USAGE);
    }

    let pid = args.target.pid;
    let plan = ObservationPlan::from_watchers(
        &settings.watchers,
        settings.pss_every_n_ticks,
        settings.io_every_n_ticks,
    );
    let wall_start_secs = unix_secs_now();
    let monotonic_start_nanos = monotonic_nanos();
    let session = match Session::attach(pid, plan, interval, duration) {
        Ok(session) => session,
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
    tracing::info!(pid, start_time = session.start_time(), "watching process");

    // Scheduler telemetry arms here when the plan wants it: an
    // attached source streams events through the per-tick drain, and
    // `None` (feature off, or the load refused) degrades to the
    // report's "unavailable" line. The plan is the cost switch either
    // way — nothing attaches unless the watcher is on.
    let mut session = session;
    if plan.scheduler
        && let Some(source) = maybe_scheduler_source(pid)
    {
        session = session.with_scheduler_source(source);
    }
    let session = arm_policies(session, &settings);

    // The flag wins over the resolved setting for this run (the CLI layer
    // is part of the same resolution, but the flag is per-invocation).
    let store_path = args.store.as_deref().or(settings.store.as_deref());
    let live_enabled = if args.no_live {
        false
    } else {
        args.live.unwrap_or(settings.live)
    };
    if let Some(path) = store_path {
        // `comm`/`cmdline` are not needed for a stored session — the store
        // gets them from `process_details` in `run_attached`'s path — but a
        // live viewer's header does carry them, so read them here.
        let details = process_details(pid).unwrap_or(ProcessDetails {
            comm: String::new(),
            cmdline: String::new(),
            start_time: session.start_time(),
        });
        let start = SessionStart {
            wall_secs: wall_start_secs,
            monotonic_nanos: monotonic_start_nanos,
            comm: details.comm.clone(),
            cmdline: details.cmdline.clone(),
            identity: IdentityArgs {
                program: args.program,
                version: args.version,
                tag: args.tag,
                name: args.name,
                experiment: args.experiment,
                launcher: "watch",
                argv0: None,
            },
        };
        let cancellation = attach_live(
            pid,
            &details,
            &start,
            live_enabled,
            interval,
            path,
            Cancellation::none(),
        );
        return run_with_store(
            session,
            plan,
            interval,
            path,
            start,
            &settings,
            cancellation,
        );
    }

    // The session owns the attach → sample → finalize lifecycle
    // (absolute deadlines, death/reuse handling); this command owns
    // parsing, the plan, and the final report.
    let run = match session.run() {
        Ok(run) => run,
        Err(error) => {
            eprintln!("ryuk: sampling failed: {error}");
            return ExitCode::from(EXIT_RUN_FAILED);
        }
    };
    let outcome = RunOutcome::from(run.outcome);
    tracing::info!(samples = run.samples.len(), outcome = %outcome.describe(), "run finalized");

    Report {
        pid,
        start_time: run.start_time,
        interval,
        elapsed_secs: run.elapsed.as_secs_f64(),
        samples: &run.samples,
        gaps: &run.gaps,
        events: &run.events,
        loss: run.loss,
        outcome,
        hz: clock_ticks_per_second(),
        settings: &settings,
        scheduler: SchedulerReport {
            wanted: plan.scheduler,
            attached: run.scheduler_source_attached,
            coverage: run.scheduler_coverage,
            wakeups: run.scheduler_wakeups,
            delays: &run.scheduler_delays,
            delays_dropped: run.scheduler_delays_dropped,
            unpaired: run.scheduler_unpaired,
            lost_events: run.loss.lost_scheduler_events,
        },
        storage: None,
        summary: Default::default(),
        command: "watch",
    }
    .print();

    ExitCode::from(EXIT_OK)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::observe::records::evidence_ranges_from_events;
    use crate::cli::observe::report::{mean, peak, percentile};
    use crate::cli::profile::{KNOWN_WATCHERS, watcher_enabled};
    use crate::ui;
    use ryuk_core::plan::WATCHER_SCHEDULER;
    use ryuk_core::sample::RawSample;
    use ryuk_runtime::{SessionEvent, TelemetryLoss};

    /// `.unwrap()`/`expect()` are fine in tests (AGENT.md rule 2).
    #[allow(dead_code)]
    fn settings_with(watchers: &[&str]) -> Settings {
        Settings {
            interval_ms: 1_000,
            duration: None,
            watchers: watchers.iter().map(|w| w.to_string()).collect(),
            pss_every_n_ticks: 10,
            io_every_n_ticks: 5,
            live: true,
            store: None,
            anomaly_detection: false,
            adaptive: false,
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
        assert_eq!(ui::fmt_bytes_f64(512.0), "512 B");
        assert_eq!(ui::fmt_bytes_f64(1024.0), "1.0 KiB");
        assert_eq!(ui::fmt_bytes_f64(1536.0), "1.5 KiB");
        assert_eq!(ui::fmt_bytes_f64(20.0 * 1024.0 * 1024.0), "20.0 MiB");
    }

    /// Empty slices are total, never a divide-by-zero.
    #[test]
    fn mean_and_peak_are_total_on_empty_slices() {
        assert_eq!(mean(&[]), 0.0);
        assert_eq!(peak(&[]), 0.0);
    }

    /// Nearest-rank percentiles: p50 of 1..=100 is 50, p99 is 99, and
    /// an empty slice is zero rather than an index panic.
    #[test]
    fn percentile_is_nearest_rank() {
        let sorted: Vec<Duration> = (1..=100).map(Duration::from_millis).collect();
        assert_eq!(percentile(&sorted, 50.0), Duration::from_millis(50));
        assert_eq!(percentile(&sorted, 99.0), Duration::from_millis(99));
        assert_eq!(percentile(&sorted, 100.0), Duration::from_millis(100));
        assert_eq!(percentile(&[], 99.0), Duration::ZERO);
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
            io_read_bytes: Some(10_000),
            io_write_bytes: Some(4_000),
            io_rchar_bytes: Some(50_000),
            io_wchar_bytes: Some(20_000),
        };
        let later = RawSample {
            timestamp: MonotonicTimestamp::from_nanos(1_000_000_000),
            tick: 1,
            cpu_ticks: Some(1_050),
            rss_bytes: Some(1_024),
            pss_bytes: Some(512),
            voluntary_ctxsw: Some(8),
            nonvoluntary_ctxsw: Some(3),
            io_read_bytes: Some(14_000),
            io_write_bytes: Some(5_000),
            io_rchar_bytes: Some(58_000),
            io_wchar_bytes: Some(23_000),
        };
        let samples = [earlier, later];
        let settings = settings_with(&KNOWN_WATCHERS);
        let report = Report {
            pid: 1,
            start_time: 1,
            interval: Duration::from_secs(1),
            elapsed_secs: 1.0,
            samples: &samples,
            gaps: &[],
            events: &[],
            loss: TelemetryLoss {
                dropped_samples: 0,
                lost_scheduler_events: 0,
            },
            outcome: RunOutcome::DurationElapsed,
            hz: 100,
            settings: &settings,
            scheduler: SchedulerReport::empty(),
            storage: None,
            summary: Default::default(),
            command: "watch",
        };
        // 50 ticks of 100 per second over a real 1s window = 50%.
        assert!((report.mean_cpu_pct() - 50.0).abs() < 1e-9);
        assert!((report.peak_cpu_pct() - 50.0).abs() < 1e-9);
        // 4 + 2 switches over 1s: mean 6/s, peak 6 in the one interval.
        assert!((report.mean_ctxsw_per_sec() - 6.0).abs() < 1e-9);
        assert_eq!(report.peak_ctxsw(), 6);
        assert_eq!(later.ctxsw_since(&earlier), Some(6));
        // 4 KiB storage-read + 1 KiB storage-written over that same 1s,
        // alongside 8 KiB / 3 KiB of syscall traffic.
        let (read, written, rchar, wchar, secs) = report.io_totals();
        assert_eq!((read, written), (4_000, 1_000));
        assert_eq!((rchar, wchar), (8_000, 3_000));
        assert!((secs - 1.0).abs() < 1e-9);

        let single = Report {
            samples: &samples[..1],
            summary: Default::default(),
            ..report.clone()
        };
        assert_eq!(single.mean_cpu_pct(), 0.0);
        assert_eq!(single.peak_cpu_pct(), 0.0);
        assert_eq!(single.mean_ctxsw_per_sec(), 0.0);
        assert_eq!(single.peak_ctxsw(), 0);

        let empty = Report {
            elapsed_secs: 0.0,
            samples: &[],
            summary: Default::default(),
            ..report.clone()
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
            io_read_bytes: None,
            io_write_bytes: None,
            io_rchar_bytes: None,
            io_wchar_bytes: None,
        };
        let samples = [mk(0), mk(1_000_000_000)];
        let settings = settings_with(&KNOWN_WATCHERS);
        let report = Report {
            pid: 1,
            start_time: 1,
            interval: Duration::from_secs(1),
            elapsed_secs: 1.0,
            samples: &samples,
            gaps: &[],
            events: &[],
            loss: TelemetryLoss {
                dropped_samples: 0,
                lost_scheduler_events: 0,
            },
            outcome: RunOutcome::DurationElapsed,
            hz: 100,
            settings: &settings,
            scheduler: SchedulerReport::empty(),
            storage: None,
            summary: Default::default(),
            command: "watch",
        };
        assert_eq!(report.mean_cpu_pct(), 0.0);
        assert_eq!(report.peak_cpu_pct(), 0.0);
        assert_eq!(report.mean_ctxsw_per_sec(), 0.0);
        assert_eq!(report.peak_ctxsw(), 0);
        assert_eq!(report.io_totals(), (0, 0, 0, 0, 0.0));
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
            io_read_bytes: Some(0),
            io_write_bytes: Some(0),
            io_rchar_bytes: Some(0),
            io_wchar_bytes: Some(0),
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
            gaps: &[],
            events: &[],
            loss: TelemetryLoss {
                dropped_samples: 0,
                lost_scheduler_events: 0,
            },
            outcome: RunOutcome::DurationElapsed,
            hz: 100,
            settings: &settings,
            scheduler: SchedulerReport::empty(),
            storage: None,
            summary: Default::default(),
            command: "watch",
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

    /// Session-record wall clocks are plausible Unix seconds, never
    /// zero on a running system and never in the future-plus-slack.
    #[test]
    fn unix_clock_reads_plausible_session_times() {
        let now = unix_secs_now();
        assert!(now > 1_700_000_000, "wall clock should be past 2023: {now}");
    }

    /// Every profile must name watchers the CLI actually accepts. The
    /// placeholder names `rss`/`pss` used here used to make `--profile`
    /// exit 1 on `watch` and silently disable memory elsewhere.
    #[test]
    fn every_profile_resolves_to_known_watchers() {
        for name in ["light", "balanced", "scheduler", "evidence", "forensic"] {
            let spec = ryuk_core::plan::CaptureProfile::parse(name).expect("known profile");
            for watcher in spec.watchers {
                assert!(
                    KNOWN_WATCHERS.contains(watcher),
                    "profile {name} names unknown watcher {watcher}"
                );
            }
            let mut settings = settings_with(&[]);
            apply_profile(&mut settings, name, None).expect("apply");
            assert!(validate_watchers(&settings).is_ok(), "profile {name}");
        }
    }

    /// Profiles are cost switches, not display presets: each resolves to
    /// a distinct plan, and the expensive reads are gated differently.
    #[test]
    fn profiles_change_real_collection_work() {
        let plan_for = |name: &str| {
            let spec = ryuk_core::plan::CaptureProfile::parse(name).expect("known profile");
            let names: Vec<String> = spec.watchers.iter().map(|w| (*w).to_string()).collect();
            ObservationPlan::from_watchers(&names, spec.pss_every_n_ticks, spec.io_every_n_ticks)
        };
        let plans: Vec<_> = ["light", "balanced", "scheduler", "evidence", "forensic"]
            .into_iter()
            .map(|name| (name, plan_for(name)))
            .collect();
        for (i, (_, a)) in plans.iter().enumerate() {
            for (_, b) in plans.iter().skip(i + 1) {
                assert_ne!(a, b, "profiles must resolve to distinct plans");
            }
        }

        let light = plan_for("light");
        assert!(light.memory, "light still collects cheap RSS from stat");
        assert!(!light.wants_pss(0), "light must not pay for smaps_rollup");
        assert!(!light.wants_io(0), "light must not read /proc/<pid>/io");
        assert!(!light.scheduler, "light must not arm the event source");

        let forensic = plan_for("forensic");
        assert!(forensic.wants_pss(0), "forensic wants PSS on tick zero");
        assert!(forensic.wants_pss(1), "forensic wants PSS every tick");
        assert!(forensic.wants_io(1), "forensic wants I/O every tick");
        assert!(forensic.scheduler, "forensic wants scheduler events");
    }

    /// An explicit `--interval-ms` wins over the profile's cadence; the
    /// settings registry has already folded the flag into `settings`.
    #[test]
    fn an_explicit_interval_overrides_the_profile_cadence() {
        let mut settings = settings_with(&[]);
        apply_profile(&mut settings, "forensic", Some(750)).expect("apply");
        assert_eq!(settings.interval_ms, 750);
        // The watcher set and cadences still come from the profile.
        assert!(settings.watchers.iter().any(|w| w == WATCHER_SCHEDULER));
        assert_eq!(settings.pss_every_n_ticks, 1);
    }

    /// Without an override the profile's cadence is used verbatim.
    #[test]
    fn a_profile_supplies_the_cadence_when_no_flag_is_given() {
        let mut settings = settings_with(&[]);
        apply_profile(&mut settings, "light", None).expect("apply");
        assert_eq!(settings.interval_ms, 1_000);
        assert_eq!(settings.pss_every_n_ticks, 0);
        assert_eq!(settings.io_every_n_ticks, 0);
    }

    /// A mistyped profile is a usage error, not a silent default.
    #[test]
    fn an_unknown_profile_is_rejected() {
        let mut settings = settings_with(&[]);
        assert!(apply_profile(&mut settings, "turbo", None).is_err());
    }

    /// Evidence-oriented profiles turn detection on; the cheap ones do
    /// no detection work at all. This is a real switch: a session with
    /// no detector does no extra work per sample.
    #[test]
    fn evidence_profiles_enable_detection_and_cheap_profiles_do_not() {
        for (profile, expected) in [
            ("light", false),
            ("balanced", false),
            ("scheduler", false),
            ("evidence", true),
            ("forensic", true),
        ] {
            let mut settings = settings_with(&[]);
            apply_profile(&mut settings, profile, None).expect("apply");
            assert_eq!(
                settings.anomaly_detection, expected,
                "profile {profile} detection flag"
            );
        }
    }

    /// Evidence profiles enable adaptive cadence; cheap ones do not.
    #[test]
    fn evidence_profiles_enable_adaptive_cadence() {
        for (profile, expected) in [
            ("light", false),
            ("balanced", false),
            ("scheduler", false),
            ("evidence", true),
            ("forensic", true),
        ] {
            let mut settings = settings_with(&[]);
            apply_profile(&mut settings, profile, None).expect("apply");
            assert_eq!(
                settings.adaptive, expected,
                "profile {profile} adaptive flag"
            );
        }
    }

    /// An anomaly event becomes a named range with run-relative
    /// offsets; lifecycle events are not evidence ranges.
    #[test]
    fn anomaly_events_become_named_evidence_ranges() {
        use ryuk_core::time::MonotonicTimestamp;
        let events = vec![
            SessionEvent::AnomalyDetected {
                tick: 42,
                metric: "cpu".to_string(),
                description: "cpu changed +900.0%".to_string(),
                start: MonotonicTimestamp::from_nanos(95_000_000_000),
                end: MonotonicTimestamp::from_nanos(105_000_000_000),
            },
            SessionEvent::CommChanged {
                tick: 7,
                before: "a".to_string(),
                after: "b".to_string(),
            },
        ];
        let ranges = evidence_ranges_from_events(&events, 90_000_000_000);
        assert_eq!(ranges.len(), 1, "only anomalies name evidence: {ranges:?}");
        let range = &ranges[0];
        assert_eq!(range.name, "anomaly-cpu-42");
        assert!((range.start_offset_secs - 5.0).abs() < 1e-9);
        assert!((range.end_offset_secs - 15.0).abs() < 1e-9);
        assert_eq!(range.reason, "cpu changed +900.0%");
    }

    /// A profile only ever turns detection on; it must not clear an
    /// explicit request from the operator.
    #[test]
    fn a_profile_does_not_turn_off_explicit_detection() {
        let mut settings = settings_with(&[]);
        settings.anomaly_detection = true;
        apply_profile(&mut settings, "light", None).expect("apply");
        assert!(settings.anomaly_detection);
    }
}
