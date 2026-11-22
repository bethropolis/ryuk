use std::process::ExitCode;

use ryuk_storage::{ChunkStore, RedbStore, SessionCatalog, SessionMeta, SessionRef, StoragePaths};
use serde::Serialize;
use usage::{Args, RunWith};

use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_USAGE};
use crate::settings::Settings;
use crate::ui;

#[derive(Args, Debug)]
/// Print a workload trend over time.
pub struct Trend {
    #[usage(long, setting = "store")]
    pub store: Option<String>,

    /// Only runs whose program contains this text (case-insensitive). Without
    /// it every stored run contributes.
    #[usage(long)]
    pub program: Option<String>,

    /// Limit to a run group/experiment.
    #[usage(long)]
    pub experiment: Option<String>,

    /// Maximum runs to show, newest analyzed first (0 = all).
    #[usage(long)]
    pub limit: Option<u64>,

    /// Machine-readable JSON instead of the table.
    #[usage(long)]
    pub json: bool,
}

impl<'a> RunWith<&'a Settings> for Trend {
    type Output = ExitCode;

    fn run_with(self, settings: &'a Settings) -> Self::Output {
        run(self, settings)
    }
}

fn run(args: Trend, settings: &Settings) -> ExitCode {
    let store = args.store.as_deref().or(settings.store.as_deref());
    let paths = StoragePaths::from_environment();
    // `--store` names the redb file; the catalog scans the directory that
    // holds it. Passing the file itself made discovery fail with exit 2
    // even for a perfectly good store.
    let catalog_dir = store
        .and_then(|path| std::path::Path::new(path).parent())
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(paths.sessions_dir());
    let catalog = match SessionCatalog::discover(catalog_dir) {
        Ok(catalog) => catalog,
        Err(error) => {
            eprintln!("ryuk: cannot discover sessions: {error}");
            return ExitCode::from(EXIT_RUN_FAILED);
        }
    };
    let limit = args.limit.unwrap_or(0) as usize;
    // Keep each session's own path. `run` and `attach` create one redb file
    // per session, so a single `--store` cannot read a whole catalog — and
    // without `--store` there is still a path for every row.
    let mut sessions: Vec<&SessionRef> = catalog
        .sessions()
        .iter()
        .filter(|session| {
            args.program.as_deref().is_none_or(|program| {
                session
                    .meta
                    .identity
                    .program
                    .value
                    .to_lowercase()
                    .contains(&program.to_lowercase())
            })
        })
        .filter(|session| {
            args.experiment.as_deref().is_none_or(|experiment| {
                session
                    .meta
                    .identity
                    .experiment
                    .as_ref()
                    .map(|e| e.value.to_lowercase().contains(&experiment.to_lowercase()))
                    .unwrap_or(false)
            })
        })
        .collect();
    if sessions.is_empty() {
        eprintln!("ryuk: no sessions match");
        return ExitCode::from(EXIT_USAGE);
    }
    // Chronological order: trends read left-to-right in time.
    sessions.sort_by_key(|session| session.meta.wall_start_secs);
    if limit > 0 && sessions.len() > limit {
        let split = sessions.len() - limit;
        sessions = sessions.split_off(split);
    }

    let mut rows = Vec::with_capacity(sessions.len());
    let mut previous_rss: Option<u64> = None;
    let mut previous_cpu: Option<f64> = None;
    for session in sessions {
        let meta = &session.meta;
        let (cpu, rss, wakeups, p99) = read_summary(&session.path, meta);
        // A change point is a large relative shift in an uninterrupted
        // sequence. Plain threshold, no causality claimed (§24 of
        // AGENTS.md: describe, do not judge).
        // A run with no sample-derived value breaks the sequence rather
        // than pretending it continued — `cpu_change`/`rss_change`
        // return 0 for an absent side, so no marker is invented.
        let shift = cpu_change(previous_cpu, cpu).max(rss_change(previous_rss, rss));
        let change_point = shift > 0.20;
        rows.push((meta, cpu, rss, wakeups, p99, change_point));
        previous_rss = rss;
        previous_cpu = cpu;
    }

    if args.json {
        #[derive(Serialize)]
        struct JsonRow<'a> {
            started_at: u64,
            version: Option<&'a str>,
            cpu_percent: Option<f64>,
            rss_bytes: Option<u64>,
            wakeups: Option<u64>,
            p99_nanos: Option<u64>,
            change_point: bool,
        }
        #[derive(Serialize)]
        struct JsonOutput<'a> {
            format_version: u32,
            runs: Vec<JsonRow<'a>>,
        }
        let output = JsonOutput {
            format_version: 1,
            runs: rows
                .iter()
                .map(|(meta, cpu, rss, wakeups, p99, change_point)| JsonRow {
                    started_at: meta.wall_start_secs,
                    version: meta
                        .identity
                        .program_version
                        .as_ref()
                        .map(|version| version.value.as_str()),
                    cpu_percent: *cpu,
                    rss_bytes: *rss,
                    wakeups: *wakeups,
                    p99_nanos: *p99,
                    change_point: *change_point,
                })
                .collect(),
        };
        match serde_json::to_string(&output) {
            Ok(json) => println!("{json}"),
            Err(error) => {
                eprintln!("ryuk: cannot serialize trend: {error}");
                return ExitCode::from(EXIT_RUN_FAILED);
            }
        }
        return ExitCode::from(EXIT_OK);
    }

    println!(
        "{}",
        ui::paint(ui::Style::Emphasis, "RYUK TREND — Workload over time")
    );
    println!("{}", ui::rule(88));
    println!(
        "  {:<18} {:<12} {:>8} {:>10} {:>10} {:>9}",
        "Started", "Version", "CPU%", "RSS", "Wakeups", "P99"
    );
    println!("  {}", ui::rule(88));
    for (meta, cpu, rss, wakeups, p99, change_point) in rows {
        let marker = if change_point { "*" } else { " " };
        println!(
            "{} {:<18} {:<12} {:>8} {:>10} {:>10} {:>9}",
            marker,
            ui::fmt_civil_time(meta.wall_start_secs),
            meta.identity
                .program_version
                .as_ref()
                .map(|v| v.value.as_str())
                .unwrap_or("—"),
            cpu.map(|value| format!("{value:.2}%"))
                .unwrap_or_else(|| "—".to_string()),
            rss.map(ui::fmt_bytes).unwrap_or_else(|| "—".to_string()),
            wakeups
                .map(|w| w.to_string())
                .unwrap_or_else(|| "—".to_string()),
            p99.map(|p| format!("{:.1}ms", p as f64 / 1_000_000.0))
                .unwrap_or_else(|| "—".to_string()),
        );
    }
    println!("{}", ui::rule(88));
    println!("  * marks change points (relative shift >20% from the previous run)");
    println!("  — means the run did not record that metric; it is not zero.");
    ExitCode::from(EXIT_OK)
}

fn read_summary(
    path: &std::path::Path,
    session: &SessionMeta,
) -> (Option<f64>, Option<u64>, Option<u64>, Option<u64>) {
    let backend = match RedbStore::open_read_only(path) {
        Ok(b) => b,
        Err(_) => return defaults(session),
    };
    let Some((start, end)) = session.recorded_range() else {
        return defaults(session);
    };
    backend.scope_to_boot(session.boot_id.as_ref());
    let Some(hz) = session.recording_hz() else {
        // RSS survives without a tick rate; CPU% does not. Never borrow the
        // reader's CLK_TCK for a run recorded elsewhere (REVIEW §5.5).
        let rss = backend
            .read_window(start, end, 256)
            .ok()
            .and_then(|read| read.samples.iter().filter_map(|s| s.rss_bytes).next_back());
        return (
            None,
            rss,
            session.scheduler.as_ref().map(|s| s.wakeups),
            session.scheduler.as_ref().and_then(|s| s.p99_nanos),
        );
    };
    let analysis = ryuk_analysis::summarize_range(&backend, start, end, hz);
    match analysis {
        Ok(analysis) => (
            analysis.summary.cpu.and_then(|c| c.mean_percent),
            analysis.summary.memory.rss.map(|m| m.last_bytes),
            session.scheduler.as_ref().map(|s| s.wakeups),
            session.scheduler.as_ref().and_then(|s| s.p99_nanos),
        ),
        Err(_) => defaults(session),
    }
}

fn defaults(session: &SessionMeta) -> (Option<f64>, Option<u64>, Option<u64>, Option<u64>) {
    (
        None,
        None,
        None,
        session.scheduler.as_ref().and_then(|s| s.p99_nanos),
    )
}

fn cpu_change(prev: Option<f64>, now: Option<f64>) -> f64 {
    match (prev, now) {
        (Some(p), Some(n)) if p != 0.0 => ((n - p).abs() / p.abs()).min(1.0),
        _ => 0.0,
    }
}
fn rss_change(prev: Option<u64>, now: Option<u64>) -> f64 {
    match (prev, now) {
        (Some(p), Some(n)) if p != 0 => ((n as f64 - p as f64).abs() / p as f64).min(1.0),
        _ => 0.0,
    }
}
