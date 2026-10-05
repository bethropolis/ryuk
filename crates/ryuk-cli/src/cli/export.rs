use std::io::Write;
use std::process::ExitCode;

use ryuk_core::sample::RawSample;
use ryuk_core::time::MonotonicTimestamp;
use ryuk_storage::{ChunkStore, SessionMeta};
use serde::Serialize;
use usage::{Args, RunWith};

use super::store::select_single_ref;
use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_USAGE};
use crate::settings::Settings;

#[derive(Args, Debug)]
pub struct Export {
    #[usage(long, setting = "store")]
    pub store: Option<String>,

    /// Run reference; see `report --help`. A bare number that matches no
    /// session id falls back to the newest run for that PID.
    #[usage(value_name = "RUN")]
    pub run: Option<String>,

    /// Deprecated alias for `--run session:<id>`.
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
