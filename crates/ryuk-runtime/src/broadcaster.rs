//! Publishing a running session to whoever is watching it.
//!
//! [`LiveBroadcaster`] owns a Unix socket per session and writes
//! [`LiveMessage`]s to every connected client. It sits behind
//! [`SessionObserver`], so the session never learns a socket exists — the
//! same separation that keeps eBPF behind
//! [`SchedulerSource`][ryuk_collect::SchedulerSource] (AGENTS.md §19).
//!
//! # Cost when nobody is watching
//!
//! An unwatched observer must cost the target nothing it can measure. Per
//! sample tick, with no client connected, this module performs exactly one
//! non-blocking `accept` — which returns `EAGAIN` — and then returns: no
//! message is encoded, nothing is allocated, no line is written, and no
//! thread is parked anywhere. That single `accept` is what makes lazy
//! acceptance possible at all; the alternative, a dedicated accept thread,
//! would have to either spin or sleep, and both are costs a target should
//! not pay for a feature it never asked for.
//!
//! The price is that a viewer connects and waits up to one sample interval
//! for its first line. That is a latency the feed exists to reduce, not a
//! correctness problem: the header replay means a client is never
//! half-informed when it does arrive.
//!
//! # Cost when somebody is watching
//!
//! Writes are non-blocking. A client that stops reading fills its socket
//! buffer; the write fails with `WouldBlock` rather than stalling the
//! sampler, and the frames it missed are counted per client and reported in
//! that client's next [`SampleBatch`]. A viewer therefore has a visible
//! seam in its history instead of a silent lie — and a *healthy* client is
//! never told about another client's stalls (AGENTS.md §20, §26).

use std::io;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use ryuk_core::live::{
    FinalReport, LifecycleNotice, LiveHeader, LiveMessage, SampleBatch, SamplingGapNotice,
    SchedulerSnapshot, encode,
};
use ryuk_core::sample::RawSample;
use ryuk_core::scheduler::WakeupDelay;

use crate::session::{SamplingGap, SessionEvent};

/// Most clients one session may serve at once.
///
/// A session is a private window onto one process, so a handful of viewers
/// is generous. The cap exists so a client loop cannot turn into unbounded
/// file descriptors inside the observer.
pub const DEFAULT_MAX_CLIENTS: usize = 4;

/// Send-buffer sizing is left at the kernel default.
///
/// `std::os::unix::net::UnixStream` has no `SO_SNDBUF` setter (that is a
/// `TcpStream` method), and reaching for `setsockopt` would mean enabling
/// rustix's `net` feature purely to *shrink* a buffer. The default is a few
/// hundred KiB, which at one sample a tick holds minutes of backlog — and
/// backlog is not the thing that needs protecting here. A viewer that
/// stops reading is already handled: writes are non-blocking, the client is
/// dropped, and the loss is counted.
///
/// Receives a session's progress while it runs.
///
/// Every method takes `&self`: the session calls these from its sampling
/// thread, and a broadcaster must keep serving several clients at once.
/// Implementations must not block — the session's next observation is
/// waiting behind every one of these calls.
pub trait SessionObserver: std::fmt::Debug + Send + Sync {
    /// One observation was captured.
    fn on_sample(&self, sample: &RawSample);

    /// A lifecycle event was observed (comm change, suspected suspend).
    fn on_event(&self, event: &SessionEvent);

    /// Capture lagged behind schedule; the next interval is stretched.
    fn on_gap(&self, gap: SamplingGap);

    /// Scheduler totals changed.
    fn on_scheduler(&self, snapshot: &SchedulerSnapshot);

    /// A run ended. The last call on this observer, on every path.
    fn on_finalize(&self, report: &FinalReport);
}

/// A session with no observer attached.
///
/// The default for every run nobody is watching, including most tests:
/// zero cost, and no way to publish a session by accident.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoObserver;

impl SessionObserver for NoObserver {
    fn on_sample(&self, _sample: &RawSample) {}
    fn on_event(&self, _event: &SessionEvent) {}
    fn on_gap(&self, _gap: SamplingGap) {}
    fn on_scheduler(&self, _snapshot: &SchedulerSnapshot) {}
    fn on_finalize(&self, _report: &FinalReport) {}
}

/// The result of offering one line to a client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Delivery {
    /// The whole line went out.
    Sent,
    /// The client's buffer is full. The line is lost — deliberately: the
    /// session must not block on a viewer — and the client is told how many
    /// it has missed so its history has a visible seam.
    Blocked,
    /// The client is gone. A partial write has already desynchronized the
    /// framing, so the stream cannot be reused, and a read error or closed
    /// peer means there is nobody left to serve.
    Gone,
}

/// One connected viewer.
#[derive(Debug)]
struct Client {
    stream: UnixStream,
    /// Frames this connection has missed, cumulative for its whole life.
    /// Every batch repeats the current value; consumers take the maximum.
    /// Resetting it here would make successive drop episodes sum to less
    /// than the loss the viewer actually suffered.
    dropped: u64,
}

impl Client {
    /// Offer one framed line, counting a full buffer as loss.
    ///
    /// `true` when the client is still worth serving.
    fn deliver(&mut self, line: &[u8]) -> Delivery {
        use std::io::Write;

        // EINTR means nothing went out, so it is a retry rather than either
        // a successful send or a loss. Bound the retries: a signal storm
        // must not turn publish into a spin. If the write still cannot go
        // out, the frame is lost and is counted like any other block.
        for _ in 0..4 {
            match self.stream.write(line) {
                Ok(written) if written == line.len() => return Delivery::Sent,
                Ok(_) => return Delivery::Gone,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    return Delivery::Blocked;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Delivery::Gone,
            }
        }
        Delivery::Blocked
    }

    /// Deliver, keeping the loss count honest, and report whether the
    /// client survived.
    fn send(&mut self, line: &[u8]) -> bool {
        match self.deliver(line) {
            Delivery::Sent => true,
            Delivery::Blocked => {
                self.dropped = self.dropped.saturating_add(1);
                true
            }
            Delivery::Gone => false,
        }
    }
}

/// A session's live socket and the viewers on it.
#[derive(Debug)]
pub struct LiveBroadcaster {
    socket_path: PathBuf,
    listener: Option<UnixListener>,
    clients: Mutex<Vec<Client>>,
    /// Mirrors `clients.len()` so the unwatched check costs one load.
    watching: AtomicUsize,
    header: LiveHeader,
    max_clients: usize,
    /// Most recent scheduler state, replayed to a client that connects
    /// mid-run so its histogram is not empty until the next change.
    scheduler: Mutex<Option<SchedulerSnapshot>>,
    /// Final loss of clients that have disconnected. `dropped_total` adds
    /// the still-connected clients' cumulative counts on top; those counts
    /// are repeated on every batch and must never be added twice.
    retired_dropped: AtomicU64,
    finalized: AtomicBool,
}

impl LiveBroadcaster {
    /// Bind `socket_path` and prepare to serve `header`.
    ///
    /// A stale socket file from a crashed observer is removed first: the
    /// path derives from the target's PID, so a recycled PID must not find
    /// an old file and fail to bind.
    pub fn bind(socket_path: &Path, header: LiveHeader, max_clients: usize) -> io::Result<Self> {
        if let Some(parent) = socket_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Best-effort on purpose: a leftover path is normal after a crash.
        // Removing a *live* observer's socket would silently steal its
        // clients, and two observers on one PID is already a mistake worth
        // surfacing as a bind failure rather than hiding.
        let _ = std::fs::remove_file(socket_path);
        let listener = UnixListener::bind(socket_path)?;
        listener.set_nonblocking(true)?;
        // Owner-only: a live stream is a window onto one user's processes.
        restrict_to_owner(socket_path)?;
        Ok(Self {
            socket_path: socket_path.to_path_buf(),
            listener: Some(listener),
            clients: Mutex::new(Vec::new()),
            watching: AtomicUsize::new(0),
            header,
            max_clients: max_clients.max(1),
            scheduler: Mutex::new(None),
            retired_dropped: AtomicU64::new(0),
            finalized: AtomicBool::new(false),
        })
    }

    /// The socket clients should connect to.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Viewers connected right now.
    pub fn client_count(&self) -> usize {
        self.watching.load(Ordering::Relaxed)
    }

    /// Frames dropped across all clients, cumulative.
    ///
    /// Connected clients contribute their current cumulative count; the
    /// atomic contributes the final counts of clients already gone. A
    /// stalled viewer cannot hide its backlog until it disconnects, and a
    /// client that receives the count in a batch is not counted twice.
    pub fn dropped_total(&self) -> u64 {
        let connected: u64 = self
            .clients
            .lock()
            .map(|clients| clients.iter().map(|client| client.dropped).sum())
            .unwrap_or(0);
        self.retired_dropped
            .load(Ordering::Relaxed)
            .saturating_add(connected)
    }

    /// Whether the run has ended, which is also when the socket closes.
    pub fn is_finalized(&self) -> bool {
        self.finalized.load(Ordering::Relaxed)
    }

    /// Accept whoever is waiting, up to the cap.
    fn accept_pending(&self) {
        let Some(listener) = self.listener.as_ref() else {
            return;
        };
        let snapshot = self.scheduler.lock().ok().and_then(|s| s.clone());
        loop {
            // Lock once per attempt rather than once per loop: the cap check
            // needs the authoritative length.
            let mut clients = match self.clients.lock() {
                Ok(clients) => clients,
                // A poisoned lock means some client thread panicked
                // mid-write. The stream is not trustworthy, and a profiler
                // must not fail its run over a viewer's bad day.
                Err(_) => return,
            };
            if clients.len() >= self.max_clients {
                self.watching.store(clients.len(), Ordering::Relaxed);
                return;
            }
            let accepted = match listener.accept() {
                Ok((stream, _address)) => stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    self.watching.store(clients.len(), Ordering::Relaxed);
                    return;
                }
                Err(_) => {
                    self.watching.store(clients.len(), Ordering::Relaxed);
                    return;
                }
            };
            if accepted.set_nonblocking(true).is_err() {
                continue;
            }
            let mut client = Client {
                stream: accepted,
                dropped: 0,
            };
            // A viewer needs to know what it is looking at before it can
            // interpret a single sample, so the header leads — then the
            // current scheduler state, so a mid-run connection does not
            // show an empty histogram until the next change.
            let mut served = client.send(&encode(&LiveMessage::Header(self.header.clone())));
            if served && let Some(snapshot) = snapshot.as_ref() {
                served = client.send(&encode(&LiveMessage::Scheduler(snapshot.clone())));
            }
            if served {
                clients.push(client);
            }
            self.watching.store(clients.len(), Ordering::Relaxed);
        }
    }

    /// Send one client-independent message to every viewer.
    fn publish(&self, message: &LiveMessage) {
        // Accept *before* the unwatched check: a viewer that connected
        // while nobody was watching is exactly the case this method has to
        // notice, so the accept cannot be skipped on the way past.
        self.accept_pending();
        if self.watching.load(Ordering::Relaxed) == 0 {
            return;
        }
        let line = encode(message);
        let mut clients = match self.clients.lock() {
            Ok(clients) => clients,
            Err(_) => return,
        };
        let mut abandoned = 0_u64;
        clients.retain_mut(|client| {
            if client.send(&line) {
                return true;
            }
            // A departing client's unreported loss becomes final here.
            abandoned += client.dropped;
            false
        });
        if abandoned > 0 {
            self.retired_dropped.fetch_add(abandoned, Ordering::Relaxed);
        }
        self.watching.store(clients.len(), Ordering::Relaxed);
    }

    /// Publish an observation, per client.
    ///
    /// Encoded per client rather than once and shared, because each client's
    /// `dropped` count differs: sharing one line would either hide a stalled
    /// viewer's loss or invent a seam in a healthy viewer's history. With at
    /// most [`DEFAULT_MAX_CLIENTS`] viewers, that is at most four small
    /// allocations per sample tick — and only while someone is watching.
    fn publish_sample(&self, sample: &RawSample) {
        // See `publish`: the accept comes first, and the early return
        // happens before any encoding, so an unwatched tick still costs no
        // allocation and no write.
        self.accept_pending();
        if self.watching.load(Ordering::Relaxed) == 0 {
            return;
        }
        let mut clients = match self.clients.lock() {
            Ok(clients) => clients,
            Err(_) => return,
        };
        let mut retired = 0_u64;
        clients.retain_mut(|client| {
            // The wire field is cumulative (ryuk-core::live::SampleBatch).
            // Repeat the total on every batch: a consumer takes the maximum,
            // so later drops add to what it already knows instead of being
            // lost when an earlier report is overwritten.
            let line = encode(&LiveMessage::Samples(SampleBatch {
                samples: vec![*sample],
                dropped: client.dropped,
            }));
            if client.send(&line) {
                true
            } else {
                // A departing client's loss becomes final here.
                retired += client.dropped;
                false
            }
        });
        if retired > 0 {
            self.retired_dropped.fetch_add(retired, Ordering::Relaxed);
        }
        self.watching.store(clients.len(), Ordering::Relaxed);
    }
}

impl Drop for LiveBroadcaster {
    fn drop(&mut self) {
        // The socket outlives nothing: a client connecting after this point
        // would get a stream nobody writes to, which is worse than a
        // refused connection.
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

impl SessionObserver for LiveBroadcaster {
    fn on_sample(&self, sample: &RawSample) {
        self.publish_sample(sample);
    }

    fn on_event(&self, event: &SessionEvent) {
        let kind = match event {
            SessionEvent::CommChanged { .. } => "comm",
            SessionEvent::SuspendSuspected { .. } => "suspend",
            SessionEvent::AnomalyDetected { .. } => "anomaly",
            SessionEvent::CaptureModeChanged { .. } => "capture",
        };
        self.publish(&LiveMessage::Event(LifecycleNotice {
            // The event types carry their own tick; matching on them again
            // here would be a second place to forget a variant.
            tick: event_tick(event),
            kind: kind.to_string(),
            description: event.describe(),
        }));
    }

    fn on_gap(&self, gap: SamplingGap) {
        self.publish(&LiveMessage::Gap(SamplingGapNotice {
            after_tick: gap.after_tick,
            expected_nanos: nanos_u64(gap.expected.as_nanos()),
            actual_nanos: nanos_u64(gap.actual.as_nanos()),
        }));
    }

    fn on_scheduler(&self, snapshot: &SchedulerSnapshot) {
        if let Ok(mut current) = self.scheduler.lock() {
            *current = Some(snapshot.clone());
        }
        self.publish(&LiveMessage::Scheduler(snapshot.clone()));
    }

    fn on_finalize(&self, report: &FinalReport) {
        self.publish(&LiveMessage::Final(report.clone()));
        self.finalized.store(true, Ordering::Relaxed);
    }
}

impl LiveBroadcaster {
    /// Build a snapshot from a session's scheduler counters.
    ///
    /// Percentiles come from a bounded reservoir of recent delays, which is
    /// why they approximate while a run is live: retaining every delay
    /// would make the cost of publishing grow with how busy the target is
    /// (AGENTS.md §25 — keep recent detail, aggregate the rest).
    pub fn snapshot_from(
        wakeups: u64,
        delays: &[WakeupDelay],
        unpaired: u64,
        lost_events: u64,
    ) -> SchedulerSnapshot {
        let mut sorted: Vec<u64> = delays
            .iter()
            .map(|delay| nanos_u64(delay.delay().as_nanos()))
            .collect();
        sorted.sort_unstable();
        let pick = |fraction: f64| -> Option<u64> {
            if sorted.is_empty() {
                return None;
            }
            let index = ((sorted.len() as f64 - 1.0) * fraction).round() as usize;
            sorted.get(index).copied()
        };
        let mut buckets = [0_u64; 6];
        for nanos in &sorted {
            buckets[bucket_for(*nanos)] += 1;
        }
        SchedulerSnapshot {
            wakeups,
            paired: sorted.len() as u64,
            unpaired,
            p50_nanos: pick(0.50),
            p99_nanos: pick(0.99),
            buckets,
            lost_events,
        }
    }
}

/// The tick an event was observed on.
fn event_tick(event: &SessionEvent) -> u64 {
    match event {
        SessionEvent::CommChanged { tick, .. }
        | SessionEvent::SuspendSuspected { tick, .. }
        | SessionEvent::AnomalyDetected { tick, .. }
        | SessionEvent::CaptureModeChanged { tick, .. } => *tick,
    }
}

/// Narrow a `u128` nanosecond count to the wire's `u64`, saturating.
///
/// A `Duration` can exceed `u64` nanoseconds (about 584 years), and a
/// saturating value is a visibly wrong number rather than a wrapped one.
fn nanos_u64(nanos: u128) -> u64 {
    nanos.min(u64::MAX as u128) as u64
}

/// Which of the six histogram buckets a delay falls in.
///
/// The boundaries match the stored summary's, so a viewer's histogram keeps
/// its meaning across the moment a session finalizes and the data source
/// switches from stream to store.
fn bucket_for(nanos: u64) -> usize {
    match nanos {
        n if n < 50_000 => 0,
        n if n < 100_000 => 1,
        n if n < 500_000 => 2,
        n if n < 1_000_000 => 3,
        n if n < 5_000_000 => 4,
        _ => 5,
    }
}

/// `chmod 0600` a freshly bound socket.
fn restrict_to_owner(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionOutcome;
    use ryuk_core::time::{MonotonicTimestamp, NANOS_PER_SEC};

    fn header() -> LiveHeader {
        LiveHeader {
            pid: 4242,
            process_start_time: 555,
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
            cpu_ticks: Some(tick * 3),
            rss_bytes: Some(8_192),
            pss_bytes: None,
            voluntary_ctxsw: Some(1),
            nonvoluntary_ctxsw: Some(0),
            io_read_bytes: None,
            io_write_bytes: None,
            io_rchar_bytes: None,
            io_wchar_bytes: None,
        }
    }

    fn comm_event(tick: u64) -> SessionEvent {
        SessionEvent::CommChanged {
            tick,
            before: "old".to_string(),
            after: "new".to_string(),
        }
    }

    /// Per-test socket path: unique, so parallel tests cannot collide on a
    /// shared PID-derived name.
    fn socket_path(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ryuk-live-{}-{label}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("socket dir");
        dir.join("4242.sock")
    }

    fn connect(path: &Path) -> UnixStream {
        UnixStream::connect(path).expect("connect")
    }

    /// Read one framed line, or `None` when nothing is waiting.
    fn read_message(stream: &mut UnixStream) -> Option<LiveMessage> {
        use std::io::Read;

        stream.set_nonblocking(true).expect("nonblocking");
        let mut buffer = Vec::new();
        let mut byte = [0_u8; 1];
        // Bounded so a client never spins forever on a partial line.
        for _ in 0..64 * 1024 {
            match stream.read(&mut byte) {
                Ok(0) => break,
                Ok(_) => {
                    buffer.push(byte[0]);
                    if byte[0] == b'\n' {
                        return ryuk_core::live::decode(&buffer).ok();
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        None
    }

    /// Drain up to `limit` messages, stopping at the first empty read.
    fn drain(stream: &mut UnixStream, limit: usize) -> Vec<LiveMessage> {
        let mut out = Vec::new();
        for _ in 0..limit {
            match read_message(stream) {
                Some(message) => out.push(message),
                None => break,
            }
        }
        out
    }

    /// A client that connects receives the header before anything else:
    /// without it a viewer cannot interpret a single sample.
    #[test]
    fn a_new_client_is_greeted_with_the_header() {
        let path = socket_path("header");
        let broadcaster =
            LiveBroadcaster::bind(&path, header(), DEFAULT_MAX_CLIENTS).expect("bind");
        let mut client = connect(&path);
        // Acceptance is lazy: an unwatched session has no reason to accept
        // earlier than the next thing it would send.
        broadcaster.on_event(&comm_event(1));
        let first = read_message(&mut client).expect("header");
        match first {
            LiveMessage::Header(header) => {
                assert_eq!(header.pid, 4242);
                assert_eq!(header.clock_ticks_per_second, 100);
            }
            other => panic!("expected a header first, got {other:?}"),
        }
    }

    /// Observations reach a connected client in capture order, one line per
    /// sample tick — no batching delay, since a batch would hold the newest
    /// observation back until the batch filled.
    #[test]
    fn samples_arrive_in_order_and_promptly() {
        let path = socket_path("order");
        let broadcaster =
            LiveBroadcaster::bind(&path, header(), DEFAULT_MAX_CLIENTS).expect("bind");
        let mut client = connect(&path);
        broadcaster.on_event(&comm_event(0));
        for tick in 0..3 {
            broadcaster.on_sample(&sample(tick));
        }
        let ticks: Vec<u64> = drain(&mut client, 8)
            .into_iter()
            .filter_map(|message| match message {
                LiveMessage::Samples(batch) => Some(batch.samples[0].tick),
                _ => None,
            })
            .collect();
        assert_eq!(ticks, vec![0, 1, 2]);
    }

    /// Two viewers both receive the stream: the feed is a broadcast, not a
    /// handoff.
    #[test]
    fn every_connected_client_receives_the_stream() {
        let path = socket_path("broadcast");
        let broadcaster =
            LiveBroadcaster::bind(&path, header(), DEFAULT_MAX_CLIENTS).expect("bind");
        let mut first = connect(&path);
        let mut second = connect(&path);
        broadcaster.on_event(&comm_event(0));
        broadcaster.on_sample(&sample(7));
        for client in [&mut first, &mut second] {
            let ticks: Vec<u64> = drain(client, 8)
                .into_iter()
                .filter_map(|message| match message {
                    LiveMessage::Samples(batch) => Some(batch.samples[0].tick),
                    _ => None,
                })
                .collect();
            assert_eq!(ticks, vec![7], "both viewers must see the sample");
        }
    }

    /// A client that connects mid-run gets the current scheduler state, so
    /// its histogram is not blank until the next change.
    #[test]
    fn a_late_client_receives_current_scheduler_state() {
        let path = socket_path("late");
        let broadcaster =
            LiveBroadcaster::bind(&path, header(), DEFAULT_MAX_CLIENTS).expect("bind");
        broadcaster.on_scheduler(&LiveBroadcaster::snapshot_from(4, &[], 1, 0));
        let mut client = connect(&path);
        broadcaster.on_sample(&sample(0));
        let messages = drain(&mut client, 4);
        assert!(
            messages
                .iter()
                .any(|message| matches!(message, LiveMessage::Scheduler(_))),
            "a late client must be caught up: {messages:?}"
        );
    }

    /// An unwatched session leaves nothing behind and serves nobody.
    #[test]
    fn unwatched_sessions_leave_nothing_behind() {
        let path = socket_path("unwatched");
        {
            let broadcaster =
                LiveBroadcaster::bind(&path, header(), DEFAULT_MAX_CLIENTS).expect("bind");
            for tick in 0..5 {
                broadcaster.on_sample(&sample(tick));
            }
            broadcaster.on_event(&comm_event(1));
            assert_eq!(broadcaster.client_count(), 0);
            assert_eq!(broadcaster.dropped_total(), 0);
        }
        assert!(
            !path.exists(),
            "the socket must be unlinked when the session ends"
        );
    }

    /// The finalize report is the last thing on the stream, so a viewer can
    /// tell "finished" from "stopped hearing from it".
    #[test]
    fn finalize_is_delivered_to_a_connected_client() {
        let path = socket_path("final");
        let broadcaster =
            LiveBroadcaster::bind(&path, header(), DEFAULT_MAX_CLIENTS).expect("bind");
        let mut client = connect(&path);
        broadcaster.on_sample(&sample(0));
        broadcaster.on_finalize(&FinalReport {
            outcome: SessionOutcome::TargetExited { samples: 1 }.describe(),
            samples: 1,
            monotonic_end_nanos: NANOS_PER_SEC,
            wall_end_secs: 1_700_000_001,
            store: None,
        });
        assert!(broadcaster.is_finalized());
        let last = drain(&mut client, 8)
            .pop()
            .expect("at least a final report");
        match last {
            LiveMessage::Final(report) => {
                assert_eq!(report.samples, 1);
                assert!(report.outcome.contains("exited"), "{}", report.outcome);
            }
            other => panic!("expected a final report last, got {other:?}"),
        }
    }

    /// A sampling gap is published as a gap, not folded into a sample, so a
    /// viewer learns about the stretched interval while it still can.
    #[test]
    fn gaps_are_published_as_gaps() {
        let path = socket_path("gap");
        let broadcaster =
            LiveBroadcaster::bind(&path, header(), DEFAULT_MAX_CLIENTS).expect("bind");
        let mut client = connect(&path);
        broadcaster.on_event(&comm_event(0));
        broadcaster.on_gap(SamplingGap {
            after_tick: 4,
            expected: std::time::Duration::from_millis(100),
            actual: std::time::Duration::from_millis(350),
        });
        let gap = drain(&mut client, 4)
            .into_iter()
            .find_map(|message| match message {
                LiveMessage::Gap(gap) => Some(gap),
                _ => None,
            })
            .expect("a gap notice");
        assert_eq!(gap.after_tick, 4);
        assert_eq!(gap.expected_nanos, 100_000_000);
        assert_eq!(gap.actual_nanos, 350_000_000);
    }

    /// The client cap holds: a further viewer is refused rather than served,
    /// so a client loop cannot exhaust the observer's descriptors.
    #[test]
    fn client_count_is_capped() {
        let path = socket_path("cap");
        let broadcaster = LiveBroadcaster::bind(&path, header(), 2).expect("bind");
        let _first = connect(&path);
        let _second = connect(&path);
        let _third = connect(&path);
        broadcaster.on_event(&comm_event(0));
        assert!(
            broadcaster.client_count() <= 2,
            "cap exceeded: {}",
            broadcaster.client_count()
        );
    }

    /// A client that stops reading produces *counted* loss, and the session
    /// keeps running — the observer must not stall on a viewer's behalf.
    #[test]
    fn a_stalled_client_is_counted_not_trusted() {
        let path = socket_path("stall");
        let broadcaster =
            LiveBroadcaster::bind(&path, header(), DEFAULT_MAX_CLIENTS).expect("bind");
        let client = connect(&path);
        broadcaster.on_event(&comm_event(0));
        // Never read: overrun the socket buffer.
        for tick in 0..50_000_u64 {
            broadcaster.on_sample(&sample(tick));
        }
        assert!(
            broadcaster.dropped_total() > 0,
            "a viewer that never reads must produce counted loss"
        );
        // A healthy client keeps working: it is not punished for the other.
        let mut healthy = connect(&path);
        broadcaster.on_sample(&sample(1));
        let ticks: Vec<u64> = drain(&mut healthy, 4)
            .into_iter()
            .filter_map(|message| match message {
                LiveMessage::Samples(batch) => Some(batch.samples[0].tick),
                _ => None,
            })
            .collect();
        assert_eq!(ticks, vec![1], "a healthy viewer must still be served");
        drop(client);
    }

    /// Loss is cumulative on the wire. A consumer takes the maximum across
    /// batches, so zeroing the count after one successful send would lose
    /// every drop episode after the first (REVIEW §2.2).
    #[test]
    fn drop_count_is_cumulative_on_the_wire() {
        let path = socket_path("drop-cumulative");
        let broadcaster =
            LiveBroadcaster::bind(&path, header(), DEFAULT_MAX_CLIENTS).expect("bind");
        let mut client = connect(&path);
        broadcaster.on_event(&comm_event(0));
        let _ = drain(&mut client, 4); // header, so only samples count below

        // Overrun the socket buffer without reading.
        for tick in 0..50_000_u64 {
            broadcaster.on_sample(&sample(tick));
        }
        let blocked = broadcaster.dropped_total();
        assert!(blocked > 0, "a stalled viewer must produce counted loss");

        // Give the client room again. The next batches carry the *total*
        // loss, not a delta to be added once and then forgotten. Drain all
        // queued frames first; anything still in the socket predates the
        // blocked episode and would report zero.
        let _ = drain(&mut client, 20_000);
        broadcaster.on_sample(&sample(50_000));
        broadcaster.on_sample(&sample(50_001));
        let reports: Vec<u64> = drain(&mut client, 8)
            .into_iter()
            .filter_map(|message| match message {
                LiveMessage::Samples(batch) => Some(batch.dropped),
                _ => None,
            })
            .collect();
        assert_eq!(reports.len(), 2, "both samples must arrive: {reports:?}");
        assert!(reports[0] >= blocked, "{reports:?} understates {blocked}");
        assert_eq!(
            reports[0], reports[1],
            "cumulative loss must not reset between batches"
        );
        assert_eq!(
            broadcaster.dropped_total(),
            reports[1],
            "an already-reported count must not be added twice"
        );
    }

    /// Snapshot counts reconcile with each other, and the histogram is the
    /// paired count in six buckets.
    #[test]
    fn snapshots_reconcile_their_own_counts() {
        let delays: Vec<WakeupDelay> = (0..10)
            .map(|index| WakeupDelay {
                tid: 1,
                wakeup_at: MonotonicTimestamp::from_nanos(0),
                switch_in_at: MonotonicTimestamp::from_nanos(index * 1_000 + 100),
            })
            .collect();
        let snapshot = LiveBroadcaster::snapshot_from(12, &delays, 2, 0);
        assert_eq!(snapshot.paired, 10);
        assert_eq!(snapshot.wakeups, snapshot.paired + snapshot.unpaired);
        assert_eq!(snapshot.buckets.iter().sum::<u64>(), snapshot.paired);
        assert!(snapshot.p50_nanos.is_some());
        assert!(snapshot.p99_nanos.is_some());
    }

    /// No delays means no percentiles: zero would be a claim about the
    /// target's wakeup latency that was never measured.
    #[test]
    fn snapshots_without_delays_have_no_percentiles() {
        let snapshot = LiveBroadcaster::snapshot_from(0, &[], 0, 0);
        assert_eq!(snapshot.p50_nanos, None);
        assert_eq!(snapshot.p99_nanos, None);
        assert_eq!(snapshot.buckets, [0; 6]);
    }

    /// Bucket boundaries are the stored summary's, so a histogram drawn
    /// from the stream and one drawn from the store agree.
    #[test]
    fn bucket_boundaries_match_the_stored_summary() {
        assert_eq!(bucket_for(0), 0);
        assert_eq!(bucket_for(49_999), 0);
        assert_eq!(bucket_for(50_000), 1);
        assert_eq!(bucket_for(100_000), 2);
        assert_eq!(bucket_for(500_000), 3);
        assert_eq!(bucket_for(1_000_000), 4);
        assert_eq!(bucket_for(5_000_000), 5);
        assert_eq!(bucket_for(u64::MAX), 5);
    }

    /// The default observer is free of side effects, not merely quiet.
    #[test]
    fn the_default_observer_does_nothing() {
        let observer = NoObserver;
        observer.on_sample(&sample(0));
        observer.on_event(&comm_event(0));
        observer.on_gap(SamplingGap {
            after_tick: 1,
            expected: std::time::Duration::from_millis(100),
            actual: std::time::Duration::from_millis(300),
        });
        observer.on_scheduler(&LiveBroadcaster::snapshot_from(0, &[], 0, 0));
        observer.on_finalize(&FinalReport {
            outcome: "finished".to_string(),
            samples: 0,
            monotonic_end_nanos: 0,
            wall_end_secs: 0,
            store: None,
        });
    }
}
