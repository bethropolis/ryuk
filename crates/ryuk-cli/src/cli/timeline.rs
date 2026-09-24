use std::process::ExitCode;

use ryuk_analysis::timeline;
use ryuk_collect::clock_ticks_per_second;
use ryuk_core::time::MonotonicTimestamp;
use ryuk_storage::{ChunkStore, RedbStore, SessionMeta};
use usage::{Args, RunWith};

use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_USAGE};
use crate::settings::Settings;

const DEFAULT_POINTS: usize = 120;
const MAX_POINTS: usize = 1_000;

#[derive(Args, Debug)]
pub struct Timeline {
    #[usage(long, setting = "store")]
    pub store: Option<String>,

    #[usage(long)]
    pub session: Option<u64>,

    #[usage(long)]
    pub limit: Option<u64>,
}

impl<'a> RunWith<&'a Settings> for Timeline {
    type Output = ExitCode;

    fn run_with(self, settings: &'a Settings) -> Self::Output {
        run(self, settings)
    }
}

fn run(args: Timeline, settings: &Settings) -> ExitCode {
    let Some(path) = args.store.as_deref().or(settings.store.as_deref()) else {
        eprintln!("ryuk: timeline needs a store — pass --store or set RYUK_STORE");
        return ExitCode::from(EXIT_USAGE);
    };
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
    let points = timeline(&read.samples, clock_ticks_per_second());
    println!("ryuk timeline — plain historical timeline");
    println!("  history     {path}");
    println!("  session     {} (pid {})", session.id, session.pid);
    println!(
        "  points      {}{}",
        points.len(),
        if read.truncated {
            " (truncated by limit)"
        } else {
            ""
        }
    );
    println!("  source      procfs cumulative counters; relative time is monotonic");
    for point in points {
        let cpu = point
            .cpu_percent
            .map(|value| format!("{value:.2}%"))
            .unwrap_or_else(|| "unavailable".to_string());
        let rss = point
            .rss_bytes
            .map(|value| value.to_string())
            .unwrap_or_else(|| "unavailable".to_string());
        println!(
            "  +{:.3}s   cpu {cpu:<11} rss {rss}",
            point.elapsed_nanos as f64 / 1_000_000_000.0
        );
    }
    if read.corrupt_chunks_skipped > 0 {
        println!(
            "  storage     {} corrupt chunk(s) skipped",
            read.corrupt_chunks_skipped
        );
    }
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
