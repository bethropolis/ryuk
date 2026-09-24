use std::io::Write;
use std::process::ExitCode;

use ryuk_core::sample::RawSample;
use ryuk_core::time::MonotonicTimestamp;
use ryuk_storage::{ChunkStore, RedbStore, SessionMeta};
use serde::Serialize;
use usage::{Args, RunWith};

use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_USAGE};
use crate::settings::Settings;

#[derive(Args, Debug)]
pub struct Export {
    #[usage(long, setting = "store")]
    pub store: Option<String>,

    #[usage(long)]
    pub session: Option<u64>,
}

impl<'a> RunWith<&'a Settings> for Export {
    type Output = ExitCode;

    fn run_with(self, settings: &'a Settings) -> Self::Output {
        run(self, settings)
    }
}

#[derive(Serialize)]
struct ExportRecord {
    format_version: u32,
    session: SessionMeta,
    samples: Vec<RawSample>,
    corrupt_chunks_skipped: u64,
}

fn run(args: Export, settings: &Settings) -> ExitCode {
    let Some(path) = args.store.as_deref().or(settings.store.as_deref()) else {
        eprintln!("ryuk: export needs a store — pass --store or set RYUK_STORE");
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
            "ryuk: session {} has no monotonic anchors; export unavailable",
            session.id
        );
        return ExitCode::from(EXIT_RUN_FAILED);
    };
    let read = match store.read_range(
        MonotonicTimestamp::from_nanos(start),
        MonotonicTimestamp::from_nanos(end),
    ) {
        Ok(read) => read,
        Err(error) => {
            eprintln!("ryuk: cannot read historical range: {error}");
            return ExitCode::from(EXIT_RUN_FAILED);
        }
    };
    let record = ExportRecord {
        format_version: 1,
        session,
        samples: read.samples,
        corrupt_chunks_skipped: read.corrupt_chunks_skipped,
    };
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    if let Err(error) = serde_json::to_writer_pretty(&mut output, &record) {
        eprintln!("ryuk: cannot write export: {error}");
        return ExitCode::from(EXIT_RUN_FAILED);
    }
    if let Err(error) = output.write_all(b"\n") {
        eprintln!("ryuk: cannot write export: {error}");
        return ExitCode::from(EXIT_RUN_FAILED);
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
