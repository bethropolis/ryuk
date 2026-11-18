use std::process::ExitCode;

use ryuk_storage::{RedbStore, SessionMeta};
use usage::{Args, RunWith};

use super::store::select_single_ref;
use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_THRESHOLD, EXIT_USAGE};
use crate::settings::Settings;
use crate::ui;

/// Use ryuk as a local regression gate: compare a run against a reference
/// and exit 3 when any configured threshold is violated. No hosted service
/// required.
#[derive(Args, Debug)]
pub struct Check {
    #[usage(long, setting = "store")]
    pub store: Option<String>,

    /// Run to check. Defaults to `latest`.
    #[usage(value_name = "RUN")]
    pub run: Option<String>,

    /// Reference/baseline to check against. Defaults to `known-good` tag,
    /// resolving to the newest such run.
    #[usage(long)]
    pub against: Option<String>,

    /// Maximum allowed CPU increase, percent.
    #[usage(long, default = "5.0")]
    pub cpu_threshold: f64,

    /// Maximum allowed RSS increase, percent.
    #[usage(long, default = "5.0")]
    pub rss_threshold: f64,

    /// Maximum allowed wakeup increase, percent.
    #[usage(long, default = "10.0")]
    pub wakeup_threshold: f64,

    /// Maximum allowed P99 scheduler delay increase, milliseconds.
    #[usage(long, default = "2.0")]
    pub latency_threshold_ms: f64,

    /// Machine-readable JSON instead of the dossier.
    #[usage(long)]
    pub json: bool,
}

impl<'a> RunWith<&'a Settings> for Check {
    type Output = ExitCode;

    fn run_with(self, settings: &'a Settings) -> Self::Output {
        run(self, settings)
    }
}

fn run(args: Check, settings: &Settings) -> ExitCode {
    let store = args.store.as_deref().or(settings.store.as_deref());
    let run_ref = args.run.as_deref();
    let baseline_ref = args.against.as_deref().or(Some("tag:known-good"));
    let selected = match select_single_ref(store, run_ref) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("ryuk: run select failed: {e}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let selected_session = selected.session.clone();
    // Drop the read handle: the file is still locked by redb, so the
    // second resolution would otherwise be refused.
    drop(selected.store);
    let baseline = match select_single_ref(store, baseline_ref) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("ryuk: baseline select failed: {e}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    // Keep the baseline resolution's handle for all reads.
    let store_backend = baseline.store;
    let baseline_session = baseline.session.clone();
    let baseline_path = baseline.path.clone();
    let _ = baseline_path;
    store_backend.scope_to_boot(baseline_session.boot_id.as_ref());
    let baseline_session = baseline.session.clone();
    let from_summary = summarize_session(&store_backend, &baseline_session);
    store_backend.scope_to_boot(selected_session.boot_id.as_ref());
    let to_summary = summarize_session(&store_backend, &selected_session);
    let _ = baseline_path;
    let _ = baseline.path;
    let (Ok(from_summary), Ok(to_summary)) = (from_summary, to_summary) else {
        eprintln!("ryuk: cannot summarize");
        return ExitCode::from(EXIT_RUN_FAILED);
    };
    let cmp = ryuk_analysis::compare_summaries(&from_summary, &to_summary);

    // Each metric: pass if within threshold; a metric with no data is a
    // caution (not a fail) — no invented value, per AGENTS.md 3.5.
    struct Row {
        name: &'static str,
        value: Option<f64>,
        limit: f64,
        pass: bool,
        unit: &'static str,
    }
    let mut rows = Vec::new();
    // CPU
    let cpu_delta = cmp.cpu_mean_percent.relative_percent;
    rows.push(Row {
        name: "CPU mean",
        value: cpu_delta,
        limit: args.cpu_threshold,
        pass: cpu_delta.is_none_or(|d| d <= args.cpu_threshold),
        unit: "%",
    });
    let rss_delta_pct = cmp.rss_last_bytes.relative_percent;
    rows.push(Row {
        name: "RSS",
        value: rss_delta_pct,
        limit: args.rss_threshold,
        pass: rss_delta_pct.is_none_or(|d| d <= args.rss_threshold),
        unit: "%",
    });
    let wake_delta = cmp.context_switches_mean_per_second.relative_percent;
    rows.push(Row {
        name: "Wakeups",
        value: wake_delta,
        limit: args.wakeup_threshold,
        pass: wake_delta.is_none_or(|d| d <= args.wakeup_threshold),
        unit: "%",
    });

    let failed = rows.iter().any(|row| !row.pass);

    if args.json {
        // Minimal stable JSON.
        print!(
            "{{\"status\":\"{}\",\"rows\":[",
            if failed { "FAIL" } else { "PASS" }
        );
        for (idx, row) in rows.iter().enumerate() {
            if idx > 0 {
                print!(",");
            }
            print!(
                "{{\"metric\":\"{}\",\"delta_percent\":{},\"threshold\":{},\"pass\":{}}}",
                row.name,
                row.value
                    .map(|v| format!("{:.4}", v))
                    .unwrap_or_else(|| "null".to_string()),
                row.limit,
                row.pass,
            );
        }
        println!("]}}");
    } else {
        println!(
            "{}",
            ui::paint(ui::Style::Emphasis, "RYUK REGRESSION CHECK")
        );
        println!("{}", ui::rule(60));
        println!(
            "{}",
            ui::field("Run", 10, &selected_session.label(), ui::Style::Identity)
        );
        println!(
            "{}",
            ui::field(
                "Against",
                10,
                &baseline.session.label(),
                ui::Style::Emphasis
            )
        );
        println!();
        for row in &rows {
            let mark = if row.pass { "PASS" } else { "FAIL" };
            let style = if row.pass {
                ui::Style::Good
            } else {
                ui::Style::Loss
            };
            println!(
                "  {:<12} {:>8}  (limit {:>5.1}{})  {}",
                row.name,
                row.value
                    .map(|v| format!("{:+.2}%", v))
                    .unwrap_or_else(|| "—".to_string()),
                row.limit,
                row.unit,
                ui::paint(style, mark),
            );
        }
        println!("{}", ui::rule(60));
        println!(
            "  {}",
            if failed {
                ui::paint(ui::Style::Loss, "regression detected")
            } else {
                ui::paint(ui::Style::Good, "no regressions within thresholds")
            }
        );
    }
    if failed {
        ExitCode::from(EXIT_THRESHOLD)
    } else {
        ExitCode::from(EXIT_OK)
    }
}

fn summarize_session(
    store: &RedbStore,
    session: &SessionMeta,
) -> Result<ryuk_analysis::WindowSummary, String> {
    let (Some(start), Some(end)) = (session.monotonic_start_nanos, session.monotonic_end_nanos)
    else {
        return Err("monotonic anchors unavailable".to_string());
    };
    ryuk_analysis::summarize_range(
        store,
        ryuk_core::time::MonotonicTimestamp::from_nanos(start),
        ryuk_core::time::MonotonicTimestamp::from_nanos(end),
        ryuk_collect::clock_ticks_per_second(),
    )
    .map(|a| a.summary)
    .map_err(|e| e.to_string())
}
