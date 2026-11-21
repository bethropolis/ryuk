use std::process::ExitCode;

use ryuk_analysis::{
    MeasurementDelta, compare_summaries, detect_divergence, summarize_range, timeline,
};
use ryuk_core::time::MonotonicTimestamp;
use ryuk_storage::{ChunkStore, RedbStore, SessionMeta};
use serde::Serialize;
use usage::{Args, RunWith};

use super::store::select_pair_ref;
use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_USAGE};
use crate::settings::Settings;
use crate::ui;

#[derive(Args, Debug)]
pub struct Diff {
    #[usage(long, setting = "store")]
    pub store: Option<String>,

    /// Baseline run reference; see `report --help`. Defaults to the
    /// second-newest session when neither side is given.
    #[usage(value_name = "RUN")]
    pub from_run: Option<String>,

    /// Comparison run reference. Defaults to the newest session.
    #[usage(value_name = "RUN")]
    pub to_run: Option<String>,

    /// Baseline session id. `--from 0` means the same run as `session:0`;
    /// prefer the positional reference.
    #[usage(long)]
    pub from: Option<u64>,

    /// Comparison session id.
    #[usage(long)]
    pub to: Option<u64>,

    /// Machine-readable JSON instead of the dossier.
    #[usage(long)]
    pub json: bool,
}

impl<'a> RunWith<&'a Settings> for Diff {
    type Output = ExitCode;

    fn run_with(self, settings: &'a Settings) -> Self::Output {
        run(self, settings)
    }
}

fn run(args: Diff, settings: &Settings) -> ExitCode {
    // A flag and a positional naming different runs is a caller mistake,
    // not a selection to resolve silently.
    if let (Some(id), Some(run)) = (args.from, args.from_run.as_deref())
        && run.trim() != id.to_string()
        && run.trim() != format!("session:{id}")
    {
        eprintln!("ryuk: --from and the baseline reference name different runs; pass one");
        return ExitCode::from(EXIT_USAGE);
    }
    if let (Some(id), Some(run)) = (args.to, args.to_run.as_deref())
        && run.trim() != id.to_string()
        && run.trim() != format!("session:{id}")
    {
        eprintln!("ryuk: --to and the comparison reference name different runs; pass one");
        return ExitCode::from(EXIT_USAGE);
    }
    let from = args
        .from_run
        .or_else(|| args.from.map(|id| format!("session:{id}")));
    let to = args
        .to_run
        .or_else(|| args.to.map(|id| format!("session:{id}")));
    // A live comparison needs the stream: the store is locked while the
    // session runs and nothing final has been written. Refuse early and
    // say how to get the comparison rather than opening a locked store.
    if from.as_deref() == Some("live") || to.as_deref() == Some("live") {
        eprintln!(
            "ryuk: live sessions cannot be diffed until finalized (detach, then diff the stored session)"
        );
        return ExitCode::from(EXIT_USAGE);
    }
    let selected = match select_pair_ref(
        args.store.as_deref().or(settings.store.as_deref()),
        from.as_deref(),
        to.as_deref(),
    ) {
        Ok(selected) => selected,
        Err(error) => {
            eprintln!("ryuk: {error}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    // Each side is read on *its own* boot's monotonic axis. The handle is
    // shared (redb allows one open per file), so the scope is moved
    // explicitly — otherwise both sessions would be read on the same axis,
    // which is precisely the comparison a cross-reboot diff cannot make.
    selected
        .from_store
        .scope_to_boot(selected.from.boot_id.as_ref());
    let from_summary = match summarize_session(&selected.from_store, &selected.from) {
        Ok(summary) => summary,
        Err(error) => {
            eprintln!("ryuk: cannot read session {}: {error}", selected.from.id);
            return ExitCode::from(EXIT_RUN_FAILED);
        }
    };
    selected
        .to_store
        .scope_to_boot(selected.to.boot_id.as_ref());
    let to_summary = match summarize_session(&selected.to_store, &selected.to) {
        Ok(summary) => summary,
        Err(error) => {
            eprintln!("ryuk: cannot read session {}: {error}", selected.to.id);
            return ExitCode::from(EXIT_RUN_FAILED);
        }
    };
    let comparison = compare_summaries(&from_summary, &to_summary);
    let trust = ryuk_analysis::assess(&selected.from, &selected.to);
    // Regions ride on the same persisted history the means do. A read
    // failure degrades the section, never the run: the whole-run deltas
    // above are still worth printing.
    // Each side's CPU timeline needs *its* recording tick rate. A missing
    // rate is not a reason to borrow the reader's and invent a delta.
    let hz = match (selected.from.recording_hz(), selected.to.recording_hz()) {
        (Some(from_hz), Some(to_hz)) => Some((from_hz, to_hz)),
        _ => {
            eprintln!("ryuk: region analysis unavailable: a run did not record its clock rate");
            None
        }
    };
    // Both sides may share one handle (one file holding two boots). Set the
    // scope immediately before each read rather than relying on the scope
    // left by the summaries above: reading `from`'s range on `to`'s axis
    // returned nothing and silently dropped region analysis (REVIEW §2.5).
    selected
        .from_store
        .scope_to_boot(selected.from.boot_id.as_ref());
    let from_samples = read_samples(&selected.from_store, &selected.from);
    selected
        .to_store
        .scope_to_boot(selected.to.boot_id.as_ref());
    let to_samples = read_samples(&selected.to_store, &selected.to);
    let divergence = match (hz, from_samples, to_samples) {
        (Some((from_hz, to_hz)), Ok(from_samples), Ok(to_samples)) => Some(detect_divergence(
            &timeline(&from_samples, from_hz),
            &timeline(&to_samples, to_hz),
        )),
        (None, _, _) => None,
        (_, Err(error), _) | (_, _, Err(error)) => {
            eprintln!("ryuk: region analysis unavailable: {error}");
            None
        }
    };
    if args.json {
        print_diff_json(
            &selected.path,
            &selected.from,
            &selected.to,
            &comparison,
            &trust,
            divergence.as_ref(),
        );
    } else {
        print_diff(
            &selected.path,
            &selected.from,
            &selected.to,
            &comparison,
            &trust,
            divergence.as_ref(),
        );
    }
    ExitCode::from(EXIT_OK)
}

fn summarize_session(
    store: &RedbStore,
    session: &SessionMeta,
) -> Result<ryuk_analysis::WindowSummary, String> {
    let (Some(start), Some(end)) = (session.monotonic_start_nanos, session.monotonic_end_nanos)
    else {
        return Err("monotonic anchors are unavailable".to_string());
    };
    let hz = session
        .recording_hz()
        .ok_or_else(|| "recording clock rate unavailable".to_string())?;
    summarize_range(
        store,
        MonotonicTimestamp::from_nanos(start),
        MonotonicTimestamp::from_nanos(end),
        hz,
    )
    .map(|analysis| analysis.summary)
    .map_err(|error| error.to_string())
}

/// The persisted samples for region analysis. Same anchors as the
/// summary, so the regions describe the same history the means do.
fn read_samples(
    store: &RedbStore,
    session: &SessionMeta,
) -> Result<Vec<ryuk_core::sample::RawSample>, String> {
    let (Some(start), Some(end)) = (session.monotonic_start_nanos, session.monotonic_end_nanos)
    else {
        return Err("monotonic anchors are unavailable".to_string());
    };
    store
        .read_range(
            MonotonicTimestamp::from_nanos(start),
            MonotonicTimestamp::from_nanos(end),
        )
        .map(|read| read.samples)
        .map_err(|error| error.to_string())
}

/// What unit a delta is measured in.
///
/// `MeasurementDelta` is deliberately unitless — it does not know whether it
/// carries bytes, a percentage, or a rate — so the caller says. Guessing here
/// would put `17543168.00` on a line that means percent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unit {
    Percent,
    Bytes,
    BytesPerSecond,
    Rate,
}

impl Unit {
    fn format(self, value: f64) -> String {
        match self {
            Self::Percent => format!("{value:.2}%"),
            Self::Bytes => ui::fmt_bytes_f64(value),
            Self::BytesPerSecond => ui::fmt_bytes_per_second(value),
            Self::Rate => format!("{value:.1}/s"),
        }
    }

    /// A signed delta in this unit, sign always shown.
    fn format_delta(self, value: f64) -> String {
        let sign = if value < 0.0 { "-" } else { "+" };
        match self {
            Self::Percent => format!("{sign}{:.2}pp", value.abs()),
            // A byte delta goes through the signed formatter so it reads as
            // a delta rather than as a small positive number.
            Self::Bytes => ui::fmt_signed_bytes(value as i128),
            Self::BytesPerSecond => format!("{sign}{}/s", ui::fmt_bytes_f64(value.abs())),
            Self::Rate => format!("{sign}{:.1}/s", value.abs()),
        }
    }
}

fn print_diff(
    path: &str,
    from: &SessionMeta,
    to: &SessionMeta,
    comparison: &ryuk_analysis::SummaryComparison,
    trust: &ryuk_analysis::Comparability,
    divergence: Option<
        &Result<ryuk_analysis::DivergenceReport, ryuk_analysis::DivergenceUnavailable>,
    >,
) {
    println!(
        "{}",
        ui::paint(ui::Style::Emphasis, "RYUK DIFF — Session Comparison")
    );
    println!("{}", ui::rule(78));
    println!(
        "{}",
        ui::field(
            "Store",
            12,
            &ui::home_relative(std::path::Path::new(path)),
            ui::Style::Muted
        )
    );
    println!(
        "{}",
        ui::field(
            "Baseline",
            12,
            &format!(
                "session #{} {} (pid {}, {} samples)",
                from.id,
                from.label(),
                ui::paint(ui::Style::Identity, &from.pid.to_string()),
                from.samples
            ),
            ui::Style::Emphasis
        )
    );
    println!(
        "{}",
        ui::field(
            "Compared",
            12,
            &format!(
                "session #{} {} (pid {}, {} samples)",
                to.id,
                to.label(),
                ui::paint(ui::Style::Identity, &to.pid.to_string()),
                to.samples
            ),
            ui::Style::Emphasis
        )
    );

    // Provenance first: what the two runs *are* decides what their
    // numerical differences mean. `=` agrees, `→` differs, `?` is unknown
    // on at least one side — and unknown is stated, never averaged away.
    println!("\n{}", ui::section("Provenance"));
    for fact in &trust.provenance {
        let (mark, style) = match fact.same {
            Some(true) => ("=", ui::Style::Good),
            Some(false) => ("→", ui::Style::Emphasis),
            None => ("?", ui::Style::Muted),
        };
        println!(
            "  {}  {:<11} {}  {}  {}",
            ui::paint(style, mark),
            fact.field,
            fact.baseline,
            ui::paint(style, mark),
            fact.comparison
        );
    }

    // Then whether the comparison deserves trust, as structured checks —
    // not one opaque score. `~` marks a difference that is the point of
    // the comparison (versions), `!` a caveat, `×` a reason to stop.
    println!("\n{}", ui::section("Comparability"));
    println!(
        "  {}  {}",
        ui::paint(ui::Style::Muted, "stance"),
        ui::paint(
            match trust.stance {
                ryuk_analysis::Stance::High => ui::Style::Good,
                ryuk_analysis::Stance::Medium => ui::Style::Caveat,
                ryuk_analysis::Stance::Low => ui::Style::Loss,
            },
            trust.stance.label()
        )
    );
    for check in &trust.checks {
        let (mark, style) = match check.verdict {
            ryuk_analysis::Verdict::Same => ("=", ui::Style::Good),
            ryuk_analysis::Verdict::ExpectedDifference => ("~", ui::Style::Emphasis),
            ryuk_analysis::Verdict::Caution => ("!", ui::Style::Caveat),
            ryuk_analysis::Verdict::Mismatch => ("×", ui::Style::Loss),
        };
        println!(
            "  {}  {:<11} {}",
            ui::paint(style, mark),
            check.topic,
            check.detail
        );
    }

    // Trust is metric-specific: a comparable pair of runs can still have
    // weak wakeup evidence, and a single green score would hide exactly that.
    println!("\n{}", ui::section("Confidence"));
    for metric in &trust.confidence {
        println!(
            "  {:<8} {}  {}",
            metric.metric,
            ui::paint(
                match metric.level {
                    ryuk_analysis::Stance::High => ui::Style::Good,
                    ryuk_analysis::Stance::Medium => ui::Style::Caveat,
                    ryuk_analysis::Stance::Low => ui::Style::Loss,
                },
                metric.level.label()
            ),
            metric.reason
        );
    }

    println!("\n{}", ui::section("Measurements"));
    print_delta("CPU mean", &comparison.cpu_mean_percent, Unit::Percent);
    print_delta("RSS last", &comparison.rss_last_bytes, Unit::Bytes);
    print_delta("PSS last", &comparison.pss_last_bytes, Unit::Bytes);
    print_delta(
        "Ctx switch",
        &comparison.context_switches_mean_per_second,
        Unit::Rate,
    );
    print_delta(
        "IO read",
        &comparison.io_rchar_bytes_per_second,
        Unit::BytesPerSecond,
    );
    print_delta(
        "IO written",
        &comparison.io_wchar_bytes_per_second,
        Unit::BytesPerSecond,
    );

    println!("\n{}", ui::section("Scheduler"));
    let compared = format!(
        "{}  {}",
        ui::paint(ui::Style::Muted, "compared"),
        wakeups(&to.scheduler)
    );
    println!(
        "{}  {}  {}  {}",
        ui::paint(ui::Style::Muted, "Wakeups "),
        ui::paint(ui::Style::Muted, "baseline"),
        wakeups(&from.scheduler),
        compared
    );

    // Where the runs part ways, ranked. The basis is run-relative time —
    // the same stretch of each run's life, not the same wall-clock
    // minute — because runs rarely share a duration, and pretending they
    // do would align startup against shutdown.
    println!("\n{}", ui::section("Divergence"));
    match divergence {
        Some(Ok(report)) if report.regions.is_empty() => {
            println!(
                "  no region diverged beyond the {}% threshold ({} buckets)",
                (ryuk_analysis::DIVERGENCE_THRESHOLD * 100.0) as u64,
                report.buckets
            );
        }
        Some(Ok(report)) => {
            println!(
                "  {} region(s) diverged; largest first ({} buckets over run-relative time)",
                report.regions.len(),
                report.buckets
            );
            for region in &report.regions {
                println!(
                    "  {}→{} of run  (baseline {} · compared {})",
                    percent_frac(region.frac_start),
                    percent_frac(region.frac_end),
                    span_range(from, region.frac_start, region.frac_end),
                    span_range(to, region.frac_start, region.frac_end),
                );
                print_region_delta("CPU ", &region.cpu, Unit::Percent);
                print_region_delta("RSS ", &region.rss, Unit::Bytes);
                print_region_delta("Ctx ", &region.ctxsw, Unit::Rate);
            }
        }
        Some(Err(ryuk_analysis::DivergenceUnavailable::TooFewSamples {
            baseline,
            comparison,
        })) => {
            println!(
                "  {}",
                ui::unavailable(&format!(
                    "too few samples ({baseline} vs {comparison}); regions need longer runs"
                ))
            );
        }
        None => {
            println!("  {}", ui::unavailable("sample history unreadable"));
        }
    }
    println!("{}", ui::rule(78));
}

/// Machine-readable counterpart to [`print_diff`]. Absent data is
/// `null` — never fabricated as zero — so the JSON consumer cannot
/// mistake "not collected" for "measured as zero".
fn print_diff_json(
    path: &str,
    from: &SessionMeta,
    to: &SessionMeta,
    comparison: &ryuk_analysis::SummaryComparison,
    trust: &ryuk_analysis::Comparability,
    divergence: Option<
        &Result<ryuk_analysis::DivergenceReport, ryuk_analysis::DivergenceUnavailable>,
    >,
) {
    #[derive(Serialize)]
    struct JsonSession {
        id: u64,
        label: String,
        pid: i32,
        comm: String,
        samples: u64,
    }

    #[derive(Serialize)]
    struct JsonMeasurement {
        name: &'static str,
        unit: &'static str,
        baseline: Option<f64>,
        comparison: Option<f64>,
        absolute: Option<f64>,
        relative_percent: Option<f64>,
    }

    #[derive(Serialize)]
    struct JsonProvenance {
        field: &'static str,
        baseline: String,
        comparison: String,
        same: Option<bool>,
    }

    #[derive(Serialize)]
    struct JsonComparisonCheck {
        topic: &'static str,
        verdict: &'static str,
        detail: String,
    }

    #[derive(Serialize)]
    struct JsonConfidence {
        metric: &'static str,
        level: &'static str,
        reason: String,
    }

    let region_json = |region: &ryuk_analysis::DivergenceRegion| {
        serde_json::json!({
            "frac_start": region.frac_start,
            "frac_end": region.frac_end,
            "score": region.score,
            "baseline": {
                "cpu_percent": region.baseline.cpu_percent,
                "rss_bytes": region.baseline.rss_bytes,
                "ctxsw_per_second": region.baseline.ctxsw_per_second,
            },
            "comparison": {
                "cpu_percent": region.comparison.cpu_percent,
                "rss_bytes": region.comparison.rss_bytes,
                "ctxsw_per_second": region.comparison.ctxsw_per_second,
            },
            "cpu": region.cpu,
            "rss": region.rss,
            "ctxsw": region.ctxsw,
        })
    };

    let divergence_json = match divergence {
        Some(Ok(report)) => serde_json::json!({
            "available": true,
            "buckets": report.buckets,
            "points_per_side": report.points_per_side,
            "regions": report.regions.iter().map(region_json).collect::<Vec<_>>(),
        }),
        Some(Err(ryuk_analysis::DivergenceUnavailable::TooFewSamples {
            baseline,
            comparison,
        })) => serde_json::json!({
            "available": false,
            "reason": format!("too few samples ({baseline} vs {comparison}); regions need longer runs"),
            "regions": Vec::<serde_json::Value>::new(),
        }),
        None => serde_json::json!({
            "available": false,
            "reason": "sample history unreadable",
            "regions": Vec::<serde_json::Value>::new(),
        }),
    };

    let scheduler_baseline = from.scheduler.as_ref().map(|scheduler| scheduler.wakeups);
    let scheduler_compared = to.scheduler.as_ref().map(|scheduler| scheduler.wakeups);

    let m = |name: &'static str, unit: &'static str, delta: ryuk_analysis::MeasurementDelta| {
        JsonMeasurement {
            name,
            unit,
            baseline: delta.baseline,
            comparison: delta.comparison,
            absolute: delta.absolute,
            relative_percent: delta.relative_percent,
        }
    };

    let output = serde_json::json!({
        "format_version": 1,
        "store": path,
        "baseline": JsonSession {
            id: from.id,
            label: from.label(),
            pid: from.pid,
            comm: from.comm.clone(),
            samples: from.samples,
        },
        "compared": JsonSession {
            id: to.id,
            label: to.label(),
            pid: to.pid,
            comm: to.comm.clone(),
            samples: to.samples,
        },
        "provenance": trust.provenance.iter().map(|fact| JsonProvenance {
            field: fact.field,
            baseline: fact.baseline.clone(),
            comparison: fact.comparison.clone(),
            same: fact.same,
        }).collect::<Vec<_>>(),
        "comparability": {
            "stance": trust.stance.label(),
            "checks": trust.checks.iter().map(|check| JsonComparisonCheck {
                topic: check.topic,
                verdict: match check.verdict {
                    ryuk_analysis::Verdict::Same => "same",
                    ryuk_analysis::Verdict::ExpectedDifference => "expected_difference",
                    ryuk_analysis::Verdict::Caution => "caution",
                    ryuk_analysis::Verdict::Mismatch => "mismatch",
                },
                detail: check.detail.clone(),
            }).collect::<Vec<_>>(),
            "confidence": trust.confidence.iter().map(|metric| JsonConfidence {
                metric: metric.metric,
                level: metric.level.label(),
                reason: metric.reason.clone(),
            }).collect::<Vec<_>>(),
        },
        "measurements": vec![
            m("CPU mean", "%", comparison.cpu_mean_percent),
            m("RSS last", "bytes", comparison.rss_last_bytes),
            m("PSS last", "bytes", comparison.pss_last_bytes),
            m("Ctx switch", "/s", comparison.context_switches_mean_per_second),
            m("IO read", "bytes/s", comparison.io_rchar_bytes_per_second),
            m("IO written", "bytes/s", comparison.io_wchar_bytes_per_second),
        ],
        "scheduler": {
            "baseline_wakeups": scheduler_baseline,
            "compared_wakeups": scheduler_compared,
        },
        "divergence": divergence_json,
    });

    println!(
        "{}",
        serde_json::to_string(&output).expect("diff json is always serializable")
    );
}

/// `0.25` renders as `25%`: fractions are the analysis basis, percents
/// are what a person reads.
fn percent_frac(frac: f64) -> String {
    format!("{}%", (frac * 100.0).round() as u64)
}

/// A fractional range as wall offsets into one run's own span:
/// `00:15→00:25`. Both sides share the fractions; the offsets differ
/// because the spans do.
fn span_range(session: &SessionMeta, start: f64, end: f64) -> String {
    let span = session
        .wall_end_secs
        .saturating_sub(session.wall_start_secs);
    let offset = |frac: f64| (span as f64 * frac).round() as u64;
    format!("{}→{}", fmt_mmss(offset(start)), fmt_mmss(offset(end)))
}

fn fmt_mmss(total_secs: u64) -> String {
    format!("{:02}:{:02}", total_secs / 60, total_secs % 60)
}

/// One region metric: signed delta with both ends, so the reader sees the
/// size of the move and the ground it moved on.
fn print_region_delta(name: &str, delta: &MeasurementDelta, unit: Unit) {
    let (Some(base), Some(other), Some(absolute)) =
        (delta.baseline, delta.comparison, delta.absolute)
    else {
        println!("  {name}  {}", ui::unavailable("no data on one side"));
        return;
    };
    let relative = delta
        .relative_percent
        .map(|percent| format!(" ({percent:+.1}%)"))
        .unwrap_or_else(|| " (baseline is zero)".to_string());
    println!(
        "  {name}  {}{}  ({} → {})",
        unit.format_delta(absolute),
        relative,
        unit.format(base),
        unit.format(other)
    );
}

fn wakeups(scheduler: &Option<ryuk_storage::SchedulerSummary>) -> String {
    match scheduler {
        Some(scheduler) => ui::paint(ui::Style::Identity, &scheduler.wakeups.to_string()),
        None => ui::paint(ui::Style::Muted, "unavailable"),
    }
}

/// One comparison row: baseline → compared, with the change between them.
///
/// The change is colored by *direction*, not by whether it is welcome.
/// A memory increase is not a fault and a memory decrease is not an
/// achievement; saying so with red and green would be the profiler judging
/// the process, which AGENTS.md §24 forbids. Red stays reserved for loss.
fn print_delta(name: &str, delta: &MeasurementDelta, unit: Unit) {
    let (Some(baseline), Some(comparison), Some(absolute)) =
        (delta.baseline, delta.comparison, delta.absolute)
    else {
        println!(
            "{}  {}",
            ui::paint(ui::Style::Muted, &format!("{name:<12}")),
            ui::unavailable("not collected in both sessions")
        );
        return;
    };
    // A difference too small to mean anything is shown as "no change" rather
    // than as a number that invites over-reading.
    let direction = if absolute.abs() < f64::EPSILON {
        ui::paint(ui::Style::Muted, "no change")
    } else if absolute > 0.0 {
        ui::paint(ui::Style::Identity, &unit.format_delta(absolute))
    } else {
        ui::paint(ui::Style::Muted, &unit.format_delta(absolute))
    };
    let percent = delta.relative_percent.map_or_else(
        || "(percentage unavailable: baseline is zero)".to_string(),
        |relative| format!("({relative:+.2}%)"),
    );
    println!(
        "{}  {} {} {}  {}  {}",
        ui::paint(ui::Style::Muted, &format!("{name:<12}")),
        unit.format(baseline),
        ui::paint(ui::Style::Muted, "→"),
        unit.format(comparison),
        direction,
        ui::paint(ui::Style::Muted, &percent)
    );
}
