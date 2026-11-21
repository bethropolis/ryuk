use std::process::ExitCode;

use ryuk_analysis::comparability::assess;
use ryuk_storage::{RedbStore, SessionMeta};
use serde::Serialize;
use usage::{Args, RunWith};

use super::store::select_single_ref;
use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_THRESHOLD, EXIT_USAGE};
use crate::settings::Settings;
use crate::ui;

/// v3 names the delta and carries its unit: v2 called every row
/// `delta_percent`, which was false for the latency row after it became an
/// absolute millisecond difference.
const JSON_FORMAT_VERSION: u32 = 3;

#[derive(Args, Debug)]
/// Compare a run against a reference and exit 3 when any configured threshold is violated.
pub struct Check {
    #[usage(long, setting = "store")]
    pub store: Option<String>,

    /// Run to check; defaults to `latest`.
    #[usage(value_name = "RUN")]
    pub run: Option<String>,

    /// Reference run; defaults to `tag:known-good`.
    #[usage(long)]
    pub against: Option<String>,

    #[usage(long, default = "5.0")]
    pub cpu_threshold: f64,

    #[usage(long, default = "5.0")]
    pub rss_threshold: f64,

    /// Maximum relative increase in the context-switch rate.
    ///
    /// Context switches are a procfs proxy for scheduling activity, not
    /// an exact wakeup count (AGENTS.md §8); the report names them as
    /// such rather than as "wakeups".
    #[usage(long, default = "10.0")]
    pub wakeup_threshold: f64,

    /// Maximum absolute increase in P99 scheduler latency, in milliseconds.
    #[usage(long, default = "2.0")]
    pub latency_threshold_ms: f64,

    /// Machine-readable output with a format version and no escapes.
    #[usage(long)]
    pub json: bool,
}

impl<'a> RunWith<&'a Settings> for Check {
    type Output = ExitCode;

    fn run_with(self, settings: &'a Settings) -> Self::Output {
        run(self, settings)
    }
}

#[derive(Serialize)]
struct JsonRow {
    metric: &'static str,
    delta: Option<f64>,
    unit: &'static str,
    threshold: f64,
    pass: bool,
}

#[derive(Serialize)]
struct JsonOutput {
    format_version: u32,
    status: &'static str,
    run: String,
    against: String,
    rows: Vec<JsonRow>,
    quality: JsonQuality,
}

#[derive(Serialize)]
struct JsonQuality {
    stance: String,
    checks: Vec<JsonQualityCheck>,
}

#[derive(Serialize)]
struct JsonQualityCheck {
    topic: String,
    verdict: String,
    detail: String,
}

struct Row {
    name: &'static str,
    value: Option<f64>,
    limit: f64,
    pass: bool,
    unit: &'static str,
}

fn absolute_delta(before: Option<f64>, after: Option<f64>) -> Option<f64> {
    before.zip(after).map(|(before, after)| after - before)
}

fn run(args: Check, settings: &Settings) -> ExitCode {
    let store = args.store.as_deref().or(settings.store.as_deref());
    let run_ref = args.run.as_deref();
    let baseline_ref = args.against.as_deref().or(Some("tag:known-good"));

    let selected = match select_single_ref(store, run_ref) {
        Ok(selected) => selected,
        Err(error) => {
            eprintln!("ryuk: run select failed: {error}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let selected_session = selected.session.clone();
    let selected_path = selected.path.clone();
    drop(selected);

    let baseline = match select_single_ref(store, baseline_ref) {
        Ok(baseline) => baseline,
        Err(error) => {
            eprintln!("ryuk: baseline select failed: {error}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let baseline_session = baseline.session.clone();
    let baseline_path = baseline.path.clone();
    drop(baseline);

    // The selection handle resolved each run to its own file in the catalog;
    // using the CLI `--store` instead would fail outright when it is absent
    // and read the wrong file when more than one session exists.
    let from_summary = summarize_session(&baseline_path, &baseline_session);
    let to_summary = summarize_session(&selected_path, &selected_session);
    let (Ok(from_summary), Ok(to_summary)) = (from_summary, to_summary) else {
        eprintln!("ryuk: cannot summarize");
        return ExitCode::from(EXIT_RUN_FAILED);
    };
    let cmp = ryuk_analysis::compare_summaries(&from_summary, &to_summary);
    let trust = assess(&baseline_session, &selected_session);

    // A metric with no data is a caution (not a fail) — no invented
    // value, per AGENTS.md §3.5.
    let mut rows = Vec::new();
    let cpu = cmp.cpu_mean_percent.relative_percent;
    rows.push(Row {
        name: "CPU mean",
        value: cpu,
        limit: args.cpu_threshold,
        pass: cpu.is_none_or(|value| value <= args.cpu_threshold),
        unit: "%",
    });
    let rss = cmp.rss_last_bytes.relative_percent;
    rows.push(Row {
        name: "RSS",
        value: rss,
        limit: args.rss_threshold,
        pass: rss.is_none_or(|value| value <= args.rss_threshold),
        unit: "%",
    });
    let ctxsw = cmp.context_switches_mean_per_second.relative_percent;
    rows.push(Row {
        name: "Ctx switch",
        value: ctxsw,
        limit: args.wakeup_threshold,
        pass: ctxsw.is_none_or(|value| value <= args.wakeup_threshold),
        unit: "%",
    });
    // P99 latency is scheduler evidence from the recorded summary. The
    // flag is in milliseconds, so compare an absolute millisecond change:
    // comparing a relative percentage against `2.0 ms` made a 50 µs → 52 µs
    // shift fail a 2 ms threshold (REVIEW §2.4).
    let latency_ms = |session: &SessionMeta| {
        session
            .scheduler
            .as_ref()
            .and_then(|scheduler| scheduler.p99_nanos)
            .map(|nanos| nanos as f64 / 1_000_000.0)
    };
    let latency = absolute_delta(latency_ms(&baseline_session), latency_ms(&selected_session));
    rows.push(Row {
        name: "P99 latency",
        value: latency,
        limit: args.latency_threshold_ms,
        pass: latency.is_none_or(|value| value <= args.latency_threshold_ms),
        unit: "ms",
    });

    let failed = rows.iter().any(|row| !row.pass);
    if args.json {
        let output = JsonOutput {
            format_version: JSON_FORMAT_VERSION,
            status: if failed { "FAIL" } else { "PASS" },
            run: selected_session.label(),
            against: baseline_session.label(),
            rows: rows
                .iter()
                .map(|row| JsonRow {
                    metric: row.name,
                    delta: row.value,
                    unit: row.unit,
                    threshold: row.limit,
                    pass: row.pass,
                })
                .collect(),
            quality: JsonQuality {
                stance: trust.stance.label().to_string(),
                checks: trust
                    .checks
                    .iter()
                    .map(|check| JsonQualityCheck {
                        topic: check.topic.to_string(),
                        verdict: format!("{:?}", check.verdict),
                        detail: check.detail.clone(),
                    })
                    .collect(),
            },
        };
        match serde_json::to_string(&output) {
            Ok(json) => println!("{json}"),
            Err(error) => {
                eprintln!("ryuk: cannot serialize check: {error}");
                return ExitCode::from(EXIT_RUN_FAILED);
            }
        }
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
                &baseline_session.label(),
                ui::Style::Emphasis
            )
        );
        println!();
        for row in &rows {
            let (mark, style) = if row.pass {
                ("PASS", ui::Style::Good)
            } else {
                ("FAIL", ui::Style::Loss)
            };
            println!(
                "  {:<12} {:>8}  (limit {:>5.1}{})  {}",
                row.name,
                row.value
                    .map(|value| match row.unit {
                        "ms" => format!("{value:+.2} ms"),
                        _ => format!("{value:+.2}%"),
                    })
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
        // Trust is reported beside the numbers: a comparison across
        // different kernels or workloads is not the same claim.
        println!();
        println!("{}", ui::section("Quality"));
        println!(
            "  Stance   {}",
            ui::paint(ui::Style::Caveat, trust.stance.label())
        );
        for check in trust.checks.iter().take(4) {
            println!(
                "  {:<12} {}  {}",
                check.topic,
                format_args!("{:?}", check.verdict),
                check.detail
            );
        }
    }
    if failed {
        ExitCode::from(EXIT_THRESHOLD)
    } else {
        ExitCode::from(EXIT_OK)
    }
}

fn summarize_session(
    path: &str,
    session: &SessionMeta,
) -> Result<ryuk_analysis::WindowSummary, String> {
    let (Some(start), Some(end)) = (session.monotonic_start_nanos, session.monotonic_end_nanos)
    else {
        return Err("monotonic anchors unavailable".to_string());
    };
    let Some(hz) = session.recording_hz() else {
        return Err("recording clock rate unavailable".to_string());
    };
    let backend =
        RedbStore::open_read_only(std::path::Path::new(path)).map_err(|error| error.to_string())?;
    backend.scope_to_boot(session.boot_id.as_ref());
    ryuk_analysis::summarize_range(
        &backend,
        ryuk_core::time::MonotonicTimestamp::from_nanos(start),
        ryuk_core::time::MonotonicTimestamp::from_nanos(end),
        hz,
    )
    .map(|analysis| analysis.summary)
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p99_uses_an_absolute_millisecond_delta() {
        // A 50 µs → 52 µs shift is +4% but only +0.002 ms. A `2.0 ms`
        // threshold must pass; the old percentage comparison failed it.
        let base_ms = 0.050_f64;
        let current_ms = 0.052_f64;
        let delta = absolute_delta(Some(base_ms), Some(current_ms)).expect("delta");
        assert!((delta - 0.002).abs() < 1e-12, "{delta}");
        assert!(delta <= 2.0, "a 2 ms threshold must pass");
        assert_eq!(absolute_delta(None, Some(current_ms)), None);
        assert_eq!(absolute_delta(Some(base_ms), None), None);
    }

    #[test]
    fn json_carries_a_format_version_and_quality() {
        let output = JsonOutput {
            format_version: JSON_FORMAT_VERSION,
            status: "PASS",
            run: "worker".to_string(),
            against: "known-good".to_string(),
            rows: vec![JsonRow {
                metric: "CPU mean",
                delta: Some(1.5),
                unit: "%",
                threshold: 5.0,
                pass: true,
            }],
            quality: JsonQuality {
                stance: "Medium".to_string(),
                checks: Vec::new(),
            },
        };
        let json = serde_json::to_string(&output).expect("serialize");
        assert!(json.contains("\"format_version\":3"));
        assert!(json.contains("\"quality\""));
        assert!(json.contains("\"metric\":\"CPU mean\""));
        assert!(json.contains("\"unit\":\"%\""));
    }
}
