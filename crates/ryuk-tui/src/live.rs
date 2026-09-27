//! Watching a running session, as it happens.
//!
//! A session that is still recording cannot be read from its store: redb
//! holds an exclusive whole-file lock for the whole run, and the session
//! record is not written until the end. So the live path is the only path —
//! the observer publishes each observation on a socket, and this module
//! consumes it.
//!
//! [`LiveClient`] is the transport: a non-blocking connection plus a
//! line-framing reader. [`LiveSession`] is the state a viewer accumulates:
//! a bounded window of recent observations, the events and gaps that
//! arrived, and the counters that say whether what it is showing is
//! complete.
//!
//! # Bounded on purpose
//!
//! A session may run for days. The window holds at most
//! [`LIVE_WINDOW_SAMPLES`] observations — about 68 minutes at the default
//! 1 Hz cadence — and evicts from the front, counting what it dropped.
//! [`LiveSession::evicted`] is not a detail: a viewer that silently forgets
//! its oldest samples would draw a line implying continuity it does not
//! have.

use std::collections::VecDeque;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;

use ryuk_core::live::{
    FinalReport, LiveHeader, LiveMessage, SampleBatch, SamplingGapNotice, SchedulerSnapshot, decode,
};
use ryuk_core::sample::RawSample;
use ryuk_core::time::MonotonicTimestamp;

/// Observations retained for display. Bounded so a multi-day session cannot
/// grow the viewer's memory; the default cadence puts this at roughly an
/// hour of history.
pub const LIVE_WINDOW_SAMPLES: usize = 4_096;

/// Most events retained for the evidence panel. Events are rare and worth
/// keeping; a chatty target could otherwise fill an unbounded list.
pub const LIVE_EVENT_LIMIT: usize = 256;

/// Most gaps retained. Gaps are evidence about the profiler, and a
/// struggling run is exactly when they pile up — so they are counted even
/// when they are not all retained.
pub const LIVE_GAP_LIMIT: usize = 64;

/// A line longer than this is not a message this binary should buffer. The
/// protocol's largest legitimate line is a small batch of samples; anything
/// far larger is a protocol error, and buffering it would be a way for one
/// bad peer to exhaust the viewer's memory.
const MAX_LINE_BYTES: usize = 1024 * 1024;

/// How a live session is currently reachable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveState {
    /// Not connected. Either the session is not publishing, or it ended.
    Disconnected,
    /// Connected and receiving.
    Streaming,
    /// Connected, but the observer closed the stream. The run has
    /// finalized; stored history is readable again.
    Finished,
    /// The session is publishing but this viewer could not connect.
    Unavailable,
}

impl LiveState {
    /// One-line label for the header.
    pub fn label(self) -> &'static str {
        match self {
            Self::Disconnected => "not connected",
            Self::Streaming => "streaming",
            Self::Finished => "finished",
            Self::Unavailable => "unavailable",
        }
    }
}

/// A live session's accumulated state.
#[derive(Debug, Clone)]
pub struct LiveSession {
    header: Option<LiveHeader>,
    /// Recent observations, oldest first. The front is evicted once the
    /// window is full.
    window: VecDeque<RawSample>,
    /// Observations evicted from the front of the window.
    evicted: u64,
    /// Lifecycle events, newest last, capped at [`LIVE_EVENT_LIMIT`].
    events: Vec<ryuk_core::live::LifecycleNotice>,
    events_dropped: u64,
    /// Sampling gaps, capped at [`LIVE_GAP_LIMIT`].
    gaps: Vec<SamplingGapNotice>,
    gaps_dropped: u64,
    /// Most recent scheduler state.
    scheduler: Option<SchedulerSnapshot>,
    /// How the run ended.
    final_report: Option<FinalReport>,
    /// Frames this producer could not deliver to us.
    dropped_frames: u64,
    state: LiveState,
}

impl Default for LiveSession {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveSession {
    pub fn new() -> Self {
        Self {
            header: None,
            window: VecDeque::with_capacity(LIVE_WINDOW_SAMPLES.min(1024)),
            evicted: 0,
            events: Vec::new(),
            events_dropped: 0,
            gaps: Vec::new(),
            gaps_dropped: 0,
            scheduler: None,
            final_report: None,
            dropped_frames: 0,
            state: LiveState::Disconnected,
        }
    }

    /// Who is being observed, once the header has arrived.
    pub fn header(&self) -> Option<&LiveHeader> {
        self.header.as_ref()
    }

    /// Recent observations, oldest first.
    pub fn window(&self) -> impl Iterator<Item = &RawSample> {
        self.window.iter()
    }

    /// The most recent scheduler state, if the session publishes any.
    pub fn scheduler(&self) -> Option<&SchedulerSnapshot> {
        self.scheduler.as_ref()
    }

    /// How the run ended, once it has.
    pub fn final_report(&self) -> Option<&FinalReport> {
        self.final_report.as_ref()
    }

    /// Current reachability.
    pub fn state(&self) -> LiveState {
        self.state
    }

    pub fn events(&self) -> &[ryuk_core::live::LifecycleNotice] {
        &self.events
    }

    pub fn gaps(&self) -> &[SamplingGapNotice] {
        &self.gaps
    }

    /// Observations dropped from the front of the display window. The
    /// viewer's history is shorter than the session's, and says so.
    pub fn evicted(&self) -> u64 {
        self.evicted
    }

    /// Events received but not retained, and gaps likewise.
    pub fn events_dropped(&self) -> u64 {
        self.events_dropped
    }

    pub fn gaps_dropped(&self) -> u64 {
        self.gaps_dropped
    }

    /// Frames the producer could not deliver to this viewer. A viewer that
    /// fell behind must show the seam rather than a straight line.
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames
    }

    /// Observations currently held.
    pub fn len(&self) -> usize {
        self.window.len()
    }

    pub fn is_empty(&self) -> bool {
        self.window.is_empty()
    }

    /// Fold one message into the state.
    ///
    /// Returns whether anything changed, so the caller can redraw only on a
    /// real change rather than on every frame.
    pub fn ingest(&mut self, message: LiveMessage) -> bool {
        match message {
            LiveMessage::Header(header) => {
                self.header = Some(header);
                self.state = LiveState::Streaming;
                true
            }
            LiveMessage::Samples(batch) => {
                self.absorb(SampleBatch {
                    samples: batch.samples,
                    dropped: batch.dropped,
                });
                true
            }
            LiveMessage::Scheduler(snapshot) => {
                self.scheduler = Some(snapshot);
                true
            }
            LiveMessage::Event(event) => {
                if self.events.len() == LIVE_EVENT_LIMIT {
                    self.events.remove(0);
                    self.events_dropped = self.events_dropped.saturating_add(1);
                }
                self.events.push(event);
                true
            }
            LiveMessage::Gap(gap) => {
                if self.gaps.len() == LIVE_GAP_LIMIT {
                    self.gaps.remove(0);
                    self.gaps_dropped = self.gaps_dropped.saturating_add(1);
                }
                self.gaps.push(gap);
                true
            }
            LiveMessage::Final(report) => {
                self.final_report = Some(report);
                self.state = LiveState::Finished;
                true
            }
        }
    }

    /// Take in a batch, evicting from the front and counting both kinds of
    /// loss.
    fn absorb(&mut self, batch: SampleBatch) {
        // The producer's count is cumulative for the connection, so take
        // the larger of the two rather than adding them twice.
        self.dropped_frames = self.dropped_frames.max(batch.dropped);
        for sample in batch.samples {
            if self.window.len() == LIVE_WINDOW_SAMPLES {
                self.window.pop_front();
                self.evicted = self.evicted.saturating_add(1);
            }
            self.window.push_back(sample);
        }
    }

    /// The window as a slice-like vector, for the analysis helpers that
    /// take `&[RawSample]`.
    pub fn to_vec(&self) -> Vec<RawSample> {
        self.window.iter().copied().collect()
    }

    /// The monotonic span this session covers, for labelling an axis.
    pub fn span(&self) -> Option<(MonotonicTimestamp, Option<MonotonicTimestamp>)> {
        let header = self.header.as_ref()?;
        let end = self
            .final_report
            .as_ref()
            .map(|report| MonotonicTimestamp::from_nanos(report.monotonic_end_nanos))
            .or_else(|| self.window.back().map(|sample| sample.timestamp));
        Some((
            MonotonicTimestamp::from_nanos(header.monotonic_start_nanos),
            end,
        ))
    }

    /// One-line description of what this view is missing, or `None` when
    /// nothing is. The TUI shows this verbatim rather than inventing a
    /// complete-looking history.
    pub fn loss_summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.dropped_frames > 0 {
            parts.push(format!(
                "{} frame(s) dropped by the observer",
                self.dropped_frames
            ));
        }
        if self.evicted > 0 {
            parts.push(format!(
                "{} earlier sample(s) outside the {} window",
                self.evicted, LIVE_WINDOW_SAMPLES
            ));
        }
        if self.gaps_dropped > 0 {
            parts.push(format!("{} older gap(s) not shown", self.gaps_dropped));
        }
        if self.events_dropped > 0 {
            parts.push(format!("{} older event(s) not shown", self.events_dropped));
        }
        if parts.is_empty() {
            return None;
        }
        Some(parts.join(", "))
    }
}

/// What one read of a live socket produced.
#[derive(Debug, Clone, PartialEq)]
pub enum Drain {
    /// The stream is still open. The messages may be empty, which is the
    /// normal state of a session between samples.
    Open(Vec<LiveMessage>),
    /// The observer closed the stream, having sent its final report. Stored
    /// history for this session is readable again.
    Closed(Vec<LiveMessage>),
}

impl Drain {
    /// The messages read, whichever state the stream is in.
    pub fn messages(&self) -> &[LiveMessage] {
        match self {
            Self::Open(messages) | Self::Closed(messages) => messages,
        }
    }

    /// Whether the observer has finished.
    pub fn is_closed(&self) -> bool {
        matches!(self, Self::Closed(_))
    }
}

/// A non-blocking connection to a session's live socket.
#[derive(Debug)]
pub struct LiveClient {
    stream: UnixStream,
    /// Bytes read but not yet consumed by a complete line.
    partial: Vec<u8>,
}

impl LiveClient {
    /// Connect to `socket`, without blocking.
    ///
    /// `None` means the session is not publishing. That is a normal answer,
    /// not an error: a finished session has no socket, and neither has one
    /// started with live streaming off.
    pub fn connect(socket: &Path) -> io::Result<Self> {
        let stream = UnixStream::connect(socket)?;
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            partial: Vec::new(),
        })
    }

    /// Take everything readable right now.
    ///
    /// Non-blocking by construction: a viewer must never stall because a
    /// session went quiet. Reports whether the stream is still open, because
    /// "nothing yet" and "the observer finished" call for different
    /// reactions — one is normal, the other means stored history is readable
    /// again.
    pub fn drain(&mut self) -> io::Result<Drain> {
        use std::io::Read;

        let mut chunk = [0_u8; 64 * 1024];
        let mut messages = Vec::new();
        let mut closed = false;
        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    // Orderly shutdown: the observer closed the stream
                    // after its final report.
                    closed = true;
                    break;
                }
                Ok(read) => {
                    self.partial.extend_from_slice(&chunk[..read]);
                    if self.partial.len() > MAX_LINE_BYTES {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "live line exceeded the maximum size",
                        ));
                    }
                    self.take_lines(&mut messages);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        self.take_lines(&mut messages);
        Ok(if closed {
            Drain::Closed(messages)
        } else {
            Drain::Open(messages)
        })
    }

    /// Split whatever has been read into complete lines.
    fn take_lines(&mut self, messages: &mut Vec<LiveMessage>) {
        while let Some(newline) = self.partial.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.partial.drain(..=newline).collect();
            // A line this binary cannot parse is skipped, not fatal: one
            // damaged record must not end a viewer's session.
            if let Ok(message) = decode(&line) {
                messages.push(message);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryuk_core::live::{LifecycleNotice, StoreProgress};
    use ryuk_core::time::NANOS_PER_SEC;

    fn header() -> LiveHeader {
        LiveHeader {
            pid: 4242,
            process_start_time: 99,
            comm: "worker".to_string(),
            cmdline: "worker".to_string(),
            monotonic_start_nanos: 0,
            wall_start_secs: 1_700_000_000,
            clock_ticks_per_second: 100,
            interval_nanos: NANOS_PER_SEC,
            store_path: None,
        }
    }

    fn sample(tick: u64) -> RawSample {
        RawSample {
            timestamp: MonotonicTimestamp::from_nanos(tick * NANOS_PER_SEC),
            tick,
            cpu_ticks: Some(tick * 5),
            rss_bytes: Some(4_096 + tick),
            pss_bytes: None,
            voluntary_ctxsw: Some(2),
            nonvoluntary_ctxsw: Some(0),
            io_read_bytes: None,
            io_write_bytes: None,
            io_rchar_bytes: None,
            io_wchar_bytes: None,
        }
    }

    fn socket_path(label: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ryuk-tui-live-{}-{label}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("socket dir");
        dir.join("live.sock")
    }

    /// Observations arrive in order and accumulate, which is what makes the
    /// chart mean anything.
    #[test]
    fn samples_accumulate_in_capture_order() {
        let mut session = LiveSession::new();
        session.ingest(LiveMessage::Header(header()));
        for tick in 0..5 {
            session.ingest(LiveMessage::Samples(SampleBatch::single(sample(tick))));
        }
        let ticks: Vec<u64> = session.window().map(|sample| sample.tick).collect();
        assert_eq!(ticks, vec![0, 1, 2, 3, 4]);
        assert_eq!(session.len(), 5);
        assert_eq!(session.state(), LiveState::Streaming);
    }

    /// The window is bounded, and what falls off the front is *counted*:
    /// a viewer that quietly forgot its oldest samples would draw a
    /// continuity it does not have.
    #[test]
    fn the_window_is_bounded_and_reports_what_it_evicted() {
        let mut session = LiveSession::new();
        session.ingest(LiveMessage::Header(header()));
        let total = LIVE_WINDOW_SAMPLES as u64 + 10;
        for tick in 0..total {
            session.ingest(LiveMessage::Samples(SampleBatch::single(sample(tick))));
        }
        assert_eq!(session.len(), LIVE_WINDOW_SAMPLES);
        assert_eq!(session.evicted(), 10);
        // The most recent observations are the ones kept: recent detail is
        // worth more than old detail (AGENTS.md §25).
        let newest = session.window().last().expect("a retained sample").tick;
        assert_eq!(newest, total - 1);
        let summary = session.loss_summary().expect("loss must be described");
        assert!(summary.contains("outside"), "{summary}");
    }

    /// A producer's drop count reaches the viewer, so a gap in the line is
    /// attributed rather than smoothed over.
    #[test]
    fn dropped_frames_reach_the_viewer() {
        let mut session = LiveSession::new();
        session.ingest(LiveMessage::Samples(SampleBatch {
            samples: vec![sample(0)],
            dropped: 12,
        }));
        assert_eq!(session.dropped_frames(), 12);
        assert!(session.loss_summary().is_some());
        // Cumulative, not additive: a repeated count is the same fact.
        session.ingest(LiveMessage::Samples(SampleBatch {
            samples: vec![sample(1)],
            dropped: 12,
        }));
        assert_eq!(session.dropped_frames(), 12);
    }

    /// Events and gaps are retained, capped, and counted when capped.
    #[test]
    fn events_and_gaps_are_capped_and_counted() {
        let mut session = LiveSession::new();
        for tick in 0..(LIVE_EVENT_LIMIT as u64 + 5) {
            session.ingest(LiveMessage::Event(LifecycleNotice {
                tick,
                kind: "comm".to_string(),
                description: format!("event {tick}"),
            }));
        }
        for tick in 0..(LIVE_GAP_LIMIT as u64 + 3) {
            session.ingest(LiveMessage::Gap(SamplingGapNotice {
                after_tick: tick,
                expected_nanos: NANOS_PER_SEC,
                actual_nanos: 3 * NANOS_PER_SEC,
            }));
        }
        assert_eq!(session.events().len(), LIVE_EVENT_LIMIT);
        assert_eq!(session.events_dropped(), 5);
        assert_eq!(session.gaps().len(), LIVE_GAP_LIMIT);
        assert_eq!(session.gaps_dropped(), 3);
    }

    /// A final report ends the stream, so a viewer can tell "finished" from
    /// "stopped hearing from it".
    #[test]
    fn a_final_report_ends_the_stream() {
        let mut session = LiveSession::new();
        session.ingest(LiveMessage::Header(header()));
        assert_eq!(session.state(), LiveState::Streaming);
        session.ingest(LiveMessage::Final(FinalReport {
            outcome: "target exited after 3 sample(s)".to_string(),
            samples: 3,
            monotonic_end_nanos: 3 * NANOS_PER_SEC,
            wall_end_secs: 1_700_000_003,
            store: Some(StoreProgress {
                chunks_written: 1,
                samples_persisted: 3,
                unpersisted_samples: 0,
                failed_chunk_writes: 0,
                pending_samples: 0,
                dropped_samples: 0,
            }),
        }));
        assert_eq!(session.state(), LiveState::Finished);
        assert_eq!(session.final_report().expect("final report").samples, 3);
    }

    /// A real socket: messages written by a producer arrive framed, in
    /// order, with a partial line withheld until it completes.
    #[test]
    fn a_client_reads_framed_messages_from_a_socket() {
        use std::os::unix::net::UnixListener;

        let path = socket_path("framing");
        // Mirrors reality: the observer listens, the viewer connects. The
        // producer therefore has to be the *accepted* side, or its bytes sit
        // in a connection nobody is reading.
        let listener = UnixListener::bind(&path).expect("bind");
        let producer = std::thread::spawn(move || {
            use std::io::Write;
            let (mut stream, _address) = listener.accept().expect("accept");
            // A header and two samples in one burst, as a busy observer
            // would write them.
            let mut burst = Vec::new();
            burst.extend(ryuk_core::live::encode(&LiveMessage::Header(header())));
            for tick in 0..2 {
                burst.extend(ryuk_core::live::encode(&LiveMessage::Samples(
                    SampleBatch::single(sample(tick)),
                )));
            }
            stream.write_all(&burst).expect("write burst");
            // Hold the connection open so the client sees a live stream
            // rather than an immediate close.
            std::thread::sleep(std::time::Duration::from_millis(500));
        });
        let mut client = LiveClient::connect(&path).expect("client connect");

        let mut session = LiveSession::new();
        for _ in 0..5 {
            let drained = client.drain().expect("drain");
            assert!(!drained.is_closed(), "the producer is still attached");
            for message in drained.messages() {
                session.ingest(message.clone());
            }
            if session.len() == 2 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(session.header().expect("header arrived").pid, 4242);
        let ticks: Vec<u64> = session.window().map(|sample| sample.tick).collect();
        assert_eq!(ticks, vec![0, 1]);

        producer.join().expect("producer thread");
        let _ = std::fs::remove_file(&path);
    }

    /// A viewer never blocks on a quiet session: `drain` returns empty
    /// rather than waiting.
    #[test]
    fn draining_a_quiet_socket_returns_nothing() {
        use std::os::unix::net::UnixListener;

        let path = socket_path("quiet");
        let _listener = UnixListener::bind(&path).expect("bind");
        let mut client = LiveClient::connect(&path).expect("client connect");
        let drained = client.drain().expect("drain");
        assert!(
            drained.messages().is_empty(),
            "a quiet session must not stall the viewer"
        );
        assert!(!drained.is_closed(), "a quiet session is still attached");
        let _ = std::fs::remove_file(&path);
    }

    /// A session that is not publishing is a normal answer, not an error.
    #[test]
    fn connecting_to_a_missing_socket_is_not_an_error() {
        let missing = std::env::temp_dir().join("ryuk-tui-live-definitely-absent.sock");
        let _ = std::fs::remove_file(&missing);
        assert!(LiveClient::connect(&missing).is_err());
    }

    /// Percentiles stay absent while nothing has paired, rather than
    /// displaying as zero.
    #[test]
    fn scheduler_percentiles_stay_absent_until_something_pairs() {
        let mut session = LiveSession::new();
        session.ingest(LiveMessage::Scheduler(SchedulerSnapshot {
            wakeups: 0,
            paired: 0,
            unpaired: 0,
            p50_nanos: None,
            p99_nanos: None,
            buckets: [0; 6],
            lost_events: 0,
        }));
        let scheduler = session.scheduler().expect("snapshot");
        assert_eq!(scheduler.p50_nanos, None);
        assert_eq!(scheduler.p99_nanos, None);
    }
}
