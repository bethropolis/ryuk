use std::process::ExitCode;

use ryuk_analysis::{MeasurementDelta, compare_summaries, summarize_range};
use ryuk_collect::clock_ticks_per_second;
use ryuk_core::time::MonotonicTimestamp;
use ryuk_storage::{RedbStore, SessionMeta};
use usage::{Args, RunWith};

use super::store::select_pair;
use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_USAGE};
use crate::settings::Settings;

#[derive(Args, Debug)]
pub struct Diff {
    #[usage(long, setting = "store")]
    pub store: Option<String>,

    #[usage(long)]
    pub from: Option<u64>,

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
    let selected = match select_pair(
        args.store.as_deref().or(settings.store.as_deref()),
        args.from,
        args.to,
    ) {
        Ok(selected) => selected,
        Err(error) => {
            eprintln!("ryuk: {error}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let from_summary = match summarize_session(&selected.from_store, &selected.from) {
        Ok(summary) => summary,
        Err(error) => {
            eprintln!("ryuk: cannot read session {}: {error}", selected.from.id);
            return ExitCode::from(EXIT_RUN_FAILED);
        }
    };
    let to_summary = match summarize_session(&selected.to_store, &selected.to) {
        Ok(summary) => summary,
        Err(error) => {
            eprintln!("ryuk: cannot read session {}: {error}", selected.to.id);
            return ExitCode::from(EXIT_RUN_FAILED);
        }
    };
    let comparison = compare_summaries(&from_summary, &to_summary);
    print_diff(&selected.path, &selected.from, &selected.to, &comparison);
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

fn print_diff(
    path: &str,
    from: &SessionMeta,
    to: &SessionMeta,
    comparison: &ryuk_analysis::SummaryComparison,
) {
    println!("ryuk diff — measurement comparison");
    println!("  history     {path}");
    println!(
        "  baseline    session {} (pid {}, {} samples)",
        from.id, from.pid, from.samples
    );
    println!(
        "  comparison  session {} (pid {}, {} samples)",
        to.id, to.pid, to.samples
    );
    print_delta("cpu mean", &comparison.cpu_mean_percent);
    print_delta("rss last", &comparison.rss_last_bytes);
    print_delta("pss last", &comparison.pss_last_bytes);
    print_delta("ctxsw mean", &comparison.context_switches_mean_per_second);
    print_delta("io read", &comparison.io_rchar_bytes_per_second);
    print_delta("io written", &comparison.io_wchar_bytes_per_second);
    println!(
        "  scheduler   baseline {} · comparison {}",
        from.scheduler.as_ref().map_or_else(
            || "unavailable".to_string(),
            |scheduler| scheduler.wakeups.to_string()
        ),
        to.scheduler.as_ref().map_or_else(
            || "unavailable".to_string(),
            |scheduler| scheduler.wakeups.to_string()
        )
    );
}

fn print_delta(name: &str, delta: &MeasurementDelta) {
    let (Some(baseline), Some(comparison), Some(absolute)) =
        (delta.baseline, delta.comparison, delta.absolute)
    else {
        println!("  {name:<12} unavailable");
        return;
    };
    match delta.relative_percent {
        Some(relative) => println!(
            "  {name:<12} {baseline:.2} -> {comparison:.2}   {absolute:+.2} ({relative:+.2}%)"
        ),
        None => println!(
            "  {name:<12} {baseline:.2} -> {comparison:.2}   {absolute:+.2} (percentage unavailable: baseline is zero)"
        ),
    }
}
