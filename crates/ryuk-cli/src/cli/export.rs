use std::io::Write;
use std::process::ExitCode;

use ryuk_core::live::{LiveMessage, decode};
use ryuk_core::sample::RawSample;
use ryuk_core::time::MonotonicTimestamp;
use ryuk_storage::{ChunkStore, SessionMeta, StoragePaths, live_socket, read_trackers};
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
    ///
    /// `live` exports from a running session's socket instead of the
    /// store: the export covers the observations produced after the
    /// exporter connected, and records that window explicitly.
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

/// A machine-readable export of one run's raw evidence.
///
/// `format_version` 2 adds the `kind` discriminator and the optional
/// `live` block. Version 1 records are still readable: both new fields
/// are additive, and a reader that ignores them sees the same samples.
#[derive(Serialize)]
struct ExportRecord {
    format_version: u32,
    /// What kind of capture this is: `store` (a finalized history read)
    /// or `live` (a window off a running session's socket).
    kind: &'static str,
    session: SessionMeta,
    samples: Vec<RawSample>,
    corrupt_chunks_skipped: u64,
    /// Present only for a live capture. A store read covers the whole run
    /// by construction; a live capture covers only what arrived while the
    /// exporter was connected, and says so here rather than letting the
    /// sample list imply a coverage it does not have.
    #[serde(skip_serializing_if = "Option::is_none")]
    live: Option<LiveCapture>,
}

/// What a live capture actually covers.
#[derive(Serialize)]
struct LiveCapture {
    /// Monotonic stamp of the first observation received, if any.
    coverage_start_nanos: Option<u64>,
    /// Monotonic stamp of the last observation received, if any.
    coverage_end_nanos: Option<u64>,
    /// Frames the producer could not deliver to this client. Nonzero
    /// means the exported series has a hole in it.
    dropped_frames: u64,
    /// Whether the run finalized while the exporter was listening.
    finalized: bool,
    /// Why the capture stopped, when it was not a finalization.
    stopped_because: Option<String>,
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
    // A live session cannot be read from its store: redb holds an
    // exclusive writer lock for the whole run, and the session record is
    // not written until the end. The socket is the other path — stream
    // the observations off it, then write them as one export record.
    if reference.as_deref() == Some("live") {
        return export_live();
    }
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
        format_version: 2,
        kind: "store",
        session,
        samples: read.samples,
        corrupt_chunks_skipped: read.corrupt_chunks_skipped,
        live: None,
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

/// Export a running session from its live socket.
///
/// A live socket is a *window*, not the durable history. The exporter
/// connects now and receives the observations produced from that moment
/// on; the earlier part of the run is in the store, not on the wire, and
/// the export says so in its `live` block instead of implying a coverage
/// it does not have.
fn export_live() -> ExitCode {
    let paths = StoragePaths::from_environment();
    let trackers = read_trackers(&paths);
    let alive: Vec<_> = trackers
        .into_iter()
        .filter(|tracker| {
            rustix::process::Pid::from_raw(tracker.observer_pid)
                .is_some_and(|pid| rustix::process::test_kill_process(pid).is_ok())
        })
        .collect();
    if alive.is_empty() {
        eprintln!("ryuk: no active observer: nothing to export as `live`");
        return ExitCode::from(EXIT_USAGE);
    }
    if alive.len() > 1 {
        eprintln!("ryuk: multiple active observers; export one at a time");
        return ExitCode::from(EXIT_USAGE);
    }
    let tracker = alive.into_iter().next().expect("one alive observer");
    // The tracker records the endpoint the observer actually bound. Fall
    // back to the derived path only for trackers written before the
    // endpoint was recorded.
    let socket = tracker
        .live_socket
        .clone()
        .unwrap_or_else(|| live_socket(&paths, tracker.target_pid));
    let stream = match std::os::unix::net::UnixStream::connect(&socket) {
        Ok(stream) => stream,
        Err(error) => {
            eprintln!("ryuk: cannot connect to live socket: {error}");
            return ExitCode::from(EXIT_RUN_FAILED);
        }
    };
    use std::io::BufRead;
    let reader = std::io::BufReader::new(stream);
    let mut samples: Vec<RawSample> = Vec::new();
    let mut header: Option<ryuk_core::live::LiveHeader> = None;
    let mut final_report: Option<ryuk_core::live::FinalReport> = None;
    let mut dropped_frames: u64 = 0;
    let mut stopped_because: Option<String> = None;
    for line in reader.lines() {
        let line = match line {
            Ok(line) => line,
            Err(error) => {
                stopped_because = Some(format!("stream read failed: {error}"));
                break;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        match decode(line.as_bytes()) {
            Ok(LiveMessage::Header(seen)) => {
                header = Some(seen);
            }
            Ok(LiveMessage::Samples(batch)) => {
                dropped_frames = dropped_frames.max(batch.dropped);
                samples.extend(batch.samples);
            }
            Ok(LiveMessage::Final(report)) => {
                final_report = Some(report);
                break;
            }
            Ok(_) => {}
            Err(error) => {
                stopped_because = Some(format!("undecodable line: {error}"));
            }
        }
    }
    let Some(header) = header else {
        eprintln!("ryuk: live stream ended before a header arrived");
        return ExitCode::from(EXIT_RUN_FAILED);
    };
    let mut session = SessionMeta::provisional(
        header.pid,
        header.process_start_time,
        header.comm.clone(),
        header.cmdline.clone(),
        None,
        header.wall_start_secs,
        header.monotonic_start_nanos,
    );
    session.samples = samples.len() as u64;
    let finalized = final_report.is_some();
    match final_report {
        Some(report) => {
            session.outcome = report.outcome;
            session.wall_end_secs = report.wall_end_secs;
            session.monotonic_end_nanos = Some(report.monotonic_end_nanos);
        }
        // The observer went away without a final report: the capture is
        // partial, and the record says so rather than claiming an end.
        None => {
            session.outcome = "live capture ended without a final report".to_string();
            stopped_because.get_or_insert_with(|| {
                "the observer closed the stream without a final report".to_string()
            });
        }
    }
    let coverage_start_nanos = samples.first().map(|sample| sample.timestamp.as_nanos());
    let coverage_end_nanos = samples.last().map(|sample| sample.timestamp.as_nanos());
    let record = ExportRecord {
        format_version: 2,
        kind: "live",
        session,
        samples,
        corrupt_chunks_skipped: 0,
        live: Some(LiveCapture {
            coverage_start_nanos,
            coverage_end_nanos,
            dropped_frames,
            finalized,
            stopped_because,
        }),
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
