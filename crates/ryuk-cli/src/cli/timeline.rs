use std::process::ExitCode;

use ryuk_analysis::timeline;
use ryuk_core::time::MonotonicTimestamp;
use ryuk_storage::ChunkStore;
use serde::Serialize;
use usage::{Args, RunWith};

use super::store::select_single_ref;
use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_USAGE};
use crate::settings::Settings;
use crate::ui;

const DEFAULT_POINTS: usize = 120;
const MAX_POINTS: usize = 1_000;

#[derive(Args, Debug)]
pub struct Timeline {
    #[usage(long, setting = "store")]
    pub store: Option<String>,

    /// Run reference; see `report --help`. A bare number that matches no
    /// session id falls back to the newest run for that PID.
    #[usage(value_name = "RUN")]
    pub run: Option<String>,

    /// Deprecated alias for `--run session:<id>`.
    #[usage(long)]
    pub session: Option<u64>,

    /// Maximum points to print (default 120, max 1000).
    #[usage(long)]
    pub limit: Option<u64>,

    /// Machine-readable JSON instead of the table.
    #[usage(long)]
    pub json: bool,
}

impl<'a> RunWith<&'a Settings> for Timeline {
    type Output = ExitCode;

    fn run_with(self, settings: &'a Settings) -> Self::Output {
        run(self, settings)
    }
}

/// Offsets in a series need sub-second precision: at a 500ms cadence,
/// whole seconds make two rows look identical. Past ten seconds the
/// ordinary two-unit duration is easier to read.
fn fmt_elapsed(nanos: u64) -> String {
    let seconds = nanos as f64 / 1_000_000_000.0;
    if seconds < 10.0 {
        format!("{seconds:.2}s")
    } else {
        ui::fmt_duration(std::time::Duration::from_nanos(nanos))
    }
}

fn run(args: Timeline, settings: &Settings) -> ExitCode {
    if let (Some(id), Some(run)) = (args.session, args.run.as_deref())
        && run.trim() != id.to_string()
        && run.trim() != format!("session:{id}")
    {
        eprintln!("ryuk: --session and --run name different runs; pass one");
        return ExitCode::from(EXIT_USAGE);
    }
    let reference = args
        .run
        .or_else(|| args.session.map(|id| format!("session:{id}")));
    let selected = match select_single_ref(
        args.store.as_deref().or(settings.store.as_deref()),
        reference.as_deref(),
    ) {
        Ok(selected) => selected,
        Err(error) => {
            eprintln!("ryuk: {error}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let store = selected.store;
    let session = selected.session;
    let limit = match args.limit.map_or(Ok(DEFAULT_POINTS), |value| {
        usize::try_from(value)
            .map_err(|_| "timeline limit does not fit in memory".to_string())
            .and_then(|value| {
                if value == 0 || value > MAX_POINTS {
                    Err(format!("timeline limit must be between 1 and {MAX_POINTS}"))
                } else {
                    Ok(value)
                }
            })
    }) {
        Ok(limit) => limit,
        Err(message) => {
            eprintln!("ryuk: {message}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let (Some(start), Some(end)) = (session.monotonic_start_nanos, session.monotonic_end_nanos)
    else {
        eprintln!(
            "ryuk: session {} has no monotonic anchors; timeline unavailable",
            session.id
        );
        return ExitCode::from(EXIT_RUN_FAILED);
    };
    let read = match store.read_window(
        MonotonicTimestamp::from_nanos(start),
        MonotonicTimestamp::from_nanos(end),
        limit,
    ) {
        Ok(read) => read,
        Err(error) => {
            eprintln!("ryuk: cannot read historical range: {error}");
            return ExitCode::from(EXIT_RUN_FAILED);
        }
    };
    let Some(hz) = session.recording_hz() else {
        eprintln!(
            "ryuk: this run did not record its clock rate; CPU-derived timeline is unavailable"
        );
        return ExitCode::from(EXIT_RUN_FAILED);
    };
    let points = timeline(&read.samples, hz);
    if args.json {
        #[derive(Serialize)]
        struct JsonPoint {
            elapsed_nanos: u64,
            cpu_ticks: Option<u64>,
            cpu_percent: Option<f64>,
            rss_bytes: Option<u64>,
            pss_bytes: Option<u64>,
            context_switch_delta: Option<u64>,
            io_read_delta: Option<u64>,
            io_write_delta: Option<u64>,
        }
        #[derive(Serialize)]
        struct JsonEvidence {
            name: String,
            start_offset_secs: f64,
            end_offset_secs: f64,
            reason: String,
        }
        #[derive(Serialize)]
        struct JsonOutput {
            format_version: u32,
            session_id: u64,
            pid: i32,
            comm: String,
            start_nanos: u64,
            end_nanos: u64,
            truncated: bool,
            corrupt_chunks_skipped: u64,
            evidence_ranges: Vec<JsonEvidence>,
            points: Vec<JsonPoint>,
        }
        let output = JsonOutput {
            format_version: 1,
            session_id: session.id,
            pid: session.pid,
            comm: session.comm.clone(),
            start_nanos: start,
            end_nanos: end,
            truncated: read.truncated,
            corrupt_chunks_skipped: read.corrupt_chunks_skipped,
            evidence_ranges: session
                .evidence_ranges
                .iter()
                .map(|range| JsonEvidence {
                    name: range.name.clone(),
                    start_offset_secs: range.start_offset_secs,
                    end_offset_secs: range.end_offset_secs,
                    reason: range.reason.clone(),
                })
                .collect(),
            points: points
                .iter()
                .map(|point| JsonPoint {
                    elapsed_nanos: point.elapsed_nanos,
                    cpu_ticks: point.cpu_ticks,
                    cpu_percent: point.cpu_percent,
                    rss_bytes: point.rss_bytes,
                    pss_bytes: point.pss_bytes,
                    context_switch_delta: point.context_switch_delta,
                    io_read_delta: point.io_read_delta,
                    io_write_delta: point.io_write_delta,
                })
                .collect(),
        };
        match serde_json::to_string(&output) {
            Ok(json) => println!("{json}"),
            Err(error) => {
                eprintln!("ryuk: cannot serialize timeline: {error}");
                return ExitCode::from(EXIT_RUN_FAILED);
            }
        }
        return ExitCode::from(EXIT_OK);
    }
    println!(
        "{}",
        ui::paint(ui::Style::Emphasis, "RYUK TIMELINE — Observation Series")
    );
    println!("{}", ui::rule(78));
    println!(
        "{}",
        ui::field(
            "Target",
            8,
            &format!(
                "{} ({})  •  session #{}",
                session.pid, session.comm, session.id
            ),
            ui::Style::Identity
        )
    );
    println!(
        "{}",
        ui::field(
            "Points",
            8,
            &format!(
                "{}{}",
                points.len(),
                if read.truncated {
                    ui::paint(ui::Style::Caveat, " (truncated by --limit)")
                } else {
                    String::new()
                }
            ),
            ui::Style::Emphasis
        )
    );
    println!(
        "{}",
        ui::field(
            "Source",
            8,
            "procfs cumulative counters; relative time is monotonic",
            ui::Style::Muted
        )
    );
    if !session.evidence_ranges.is_empty() {
        println!();
        println!("{}", ui::paint(ui::Style::Emphasis, "  PRESERVED EVIDENCE"));
        for range in &session.evidence_ranges {
            println!(
                "  {}  {:.1}s → {:.1}s  {}",
                ui::paint(ui::Style::Caveat, &range.name),
                range.start_offset_secs,
                range.end_offset_secs,
                range.reason
            );
        }
    }
    println!();
    // Column header for the series, so the numbers below have names.
    println!(
        "{}",
        ui::paint(
            ui::Style::Muted,
            &format!("  {:>9}   {:>8}   {:>9}", "ELAPSED", "CPU", "RSS")
        )
    );
    println!("  {}", ui::rule(46));
    for point in points {
        let elapsed = format!("{:>9}", fmt_elapsed(point.elapsed_nanos));
        let cpu = point.cpu_percent.map_or_else(
            || ui::paint(ui::Style::Muted, "—"),
            |value| ui::paint(ui::Style::Identity, &format!("{value:.2}%")),
        );
        // RSS was a bare integer here. It is memory, so it is purple and in
        // MiB — the same treatment it gets in the report.
        let rss = point.rss_bytes.map_or_else(
            || ui::paint(ui::Style::Muted, "—"),
            |bytes| ui::paint(ui::Style::Memory, &ui::fmt_bytes(bytes)),
        );
        println!(
            "{}   {cpu:>8}   {rss:>9}",
            ui::paint(ui::Style::Muted, &elapsed)
        );
    }
    if read.corrupt_chunks_skipped > 0 {
        println!(
            "\n{}",
            ui::paint(
                ui::Style::Loss,
                &format!(
                    "{} corrupt chunk(s) skipped; this series is incomplete",
                    read.corrupt_chunks_skipped
                )
            )
        );
    }
    ExitCode::from(EXIT_OK)
}
