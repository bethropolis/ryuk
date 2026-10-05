use std::process::ExitCode;

use ryuk_analysis::{MeasurementDelta, compare_summaries, summarize_range};
use ryuk_collect::clock_ticks_per_second;
use ryuk_core::time::MonotonicTimestamp;
use ryuk_storage::{RedbStore, SessionMeta};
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
    print_diff(
        &selected.path,
        &selected.from,
        &selected.to,
        &comparison,
        &trust,
    );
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
    summarize_range(
        store,
        MonotonicTimestamp::from_nanos(start),
        MonotonicTimestamp::from_nanos(end),
        clock_ticks_per_second(),
    )
    .map(|analysis| analysis.summary)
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
    println!("{}", ui::rule(78));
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
