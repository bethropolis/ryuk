use std::process::ExitCode;

use ryuk_analysis::summarize_range;
use ryuk_collect::clock_ticks_per_second;
use ryuk_core::time::MonotonicTimestamp;
use ryuk_storage::{ChunkStore, RedbStore, SessionMeta};
use usage::{Args, RunWith};

use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_USAGE};
use crate::settings::Settings;

#[derive(Args, Debug)]
pub struct Report {
    #[usage(long, setting = "store")]
    pub store: Option<String>,

    #[usage(long)]
    pub session: Option<u64>,
}

impl<'a> RunWith<&'a Settings> for Report {
    type Output = ExitCode;

    fn run_with(self, settings: &'a Settings) -> Self::Output {
        run(self, settings)
    }
}

fn run(args: Report, settings: &Settings) -> ExitCode {
    let Some(path) = args.store.as_deref().or(settings.store.as_deref()) else {
        eprintln!("ryuk: report needs a store — pass --store or set RYUK_STORE");
        return ExitCode::from(EXIT_USAGE);
    };
    let store = match RedbStore::open(path) {
        Ok(store) => store,
        Err(error) => {
            eprintln!("ryuk: cannot open store: {error}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let session = match select_session(&store, args.session) {
        Ok(session) => session,
        Err(error) => {
            eprintln!("ryuk: {error}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let (Some(start), Some(end)) = (session.monotonic_start_nanos, session.monotonic_end_nanos)
    else {
        eprintln!(
            "ryuk: session {} has no monotonic anchors; historical range unavailable",
            session.id
        );
        return ExitCode::from(EXIT_RUN_FAILED);
    };
    let analysis = match summarize_range(
        &store,
        MonotonicTimestamp::from_nanos(start),
        MonotonicTimestamp::from_nanos(end),
        clock_ticks_per_second(),
    ) {
        Ok(analysis) => analysis,
        Err(error) => {
            eprintln!("ryuk: cannot read historical range: {error}");
            return ExitCode::from(EXIT_RUN_FAILED);
        }
    };
    print_report(
        path,
        &session,
        &analysis.summary,
        analysis.corrupt_chunks_skipped,
    );
    ExitCode::from(EXIT_OK)
}

fn select_session(store: &RedbStore, requested: Option<u64>) -> Result<SessionMeta, String> {
    if let Some(id) = requested {
        return store
            .load_session(id)
            .map_err(|error| format!("cannot read session {id}: {error}"))?
            .ok_or_else(|| format!("session {id} is not present"));
    }
    store
        .list_sessions()
        .map_err(|error| format!("cannot list sessions: {error}"))?
        .pop()
        .ok_or_else(|| "store contains no sessions".to_string())
}

fn print_report(
    path: &str,
    session: &SessionMeta,
    summary: &ryuk_analysis::WindowSummary,
    corrupt: u64,
) {
    println!("ryuk report — plain historical report");
    println!("  history     {path}");
    println!(
        "  session     {} (pid {}, kernel start tick {})",
        session.id, session.pid, session.process_start_time
    );
    println!(
        "  interval    wall {}..{} UTC",
        session.wall_start_secs, session.wall_end_secs
    );
    println!("  samples     {}", summary.samples);
    println!("  source      procfs cumulative counters; scheduler events not persisted");
    match summary.cpu {
        Some(cpu) => println!(
            "  cpu         mean {:.2}%   peak {:.2}%   ticks {}",
            cpu.mean_percent.unwrap_or(0.0),
            cpu.peak_percent.unwrap_or(0.0),
            cpu.ticks
        ),
        None => println!("  cpu         unavailable (not collected or no usable interval)"),
    }
    match summary.memory.rss {
        Some(rss) => println!(
            "  memory rss  first {}   last {}   peak {}   growth {:+.2}%",
            rss.first_bytes,
            rss.last_bytes,
            rss.peak_bytes,
            rss.growth_percent.unwrap_or(0.0)
        ),
        None => println!("  memory rss  unavailable (not collected)"),
    }
    match summary.memory.pss {
        Some(pss) => println!(
            "  memory pss  first {}   last {}   peak {}   growth {:+.2}%",
            pss.first_bytes,
            pss.last_bytes,
            pss.peak_bytes,
            pss.growth_percent.unwrap_or(0.0)
        ),
        None => println!("  memory pss  unavailable (not collected or not readable)"),
    }
    match summary.context_switches {
        Some(ctxsw) => println!(
            "  ctxsw       mean {:.1}/s   peak {}   (context-switch proxy, not wakeups)",
            ctxsw.mean_per_second.unwrap_or(0.0),
            ctxsw.peak_interval
        ),
        None => println!("  ctxsw       unavailable (not collected or no usable interval)"),
    }
    match summary.io {
        Some(io) => println!(
            "  io          read {:.1}/s   written {:.1}/s   storage read {}   written {}",
            io.rchar_bytes.bytes_per_second.unwrap_or(0.0),
            io.wchar_bytes.bytes_per_second.unwrap_or(0.0),
            io.read_bytes.total,
            io.write_bytes.total
        ),
        None => println!("  io          unavailable (not collected or no usable interval)"),
    }
    println!("  scheduler   unavailable (event history is not persisted in this format)");
    if session.dropped_samples > 0 {
        println!(
            "  telemetry   {} sample(s) dropped under backpressure during the session",
            session.dropped_samples
        );
    } else {
        println!("  telemetry   no pipeline drops recorded");
    }
    if corrupt > 0 {
        println!(
            "  storage     {corrupt} corrupt chunk(s) skipped while reading; history is incomplete"
        );
    }
}
