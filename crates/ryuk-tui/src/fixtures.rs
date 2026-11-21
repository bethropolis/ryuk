//! Deterministic TUI fixtures for frame dumps and snapshot tests.
//!
//! These views are built directly, without touching the filesystem, so a
//! visual regression test fails because the picture changed — never because
//! a temporary store, socket, or clock behaved differently. Every number is
//! cumulative-counter honest:absent stays absent, loss stays counted, and
//! live percentiles stay approximate.

use std::path::PathBuf;

use ryuk_analysis::{RunSide, TimelinePoint, summarize, timeline};
use ryuk_core::live::{
    LifecycleNotice, LiveHeader, LiveMessage, SampleBatch, SamplingGapNotice, SchedulerSnapshot,
};
use ryuk_core::sample::RawSample;
use ryuk_core::scheduler::WakeupDelay;
use ryuk_core::time::MonotonicTimestamp;
use ryuk_storage::{CHUNK_FORMAT_VERSION, SchedulerSummary, SessionEventRecord, SessionMeta};

use crate::live::LiveSession;
use crate::model::{Focus, LedgerView, SessionListItem};

/// The named shapes a frame dump must cover: a healthy run, a spiky one, a
/// lossy live stream, scheduler data with wakeups but no pairings, and a
/// live run compared against a stored baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fixture {
    Steady,
    Spiky,
    LossyLive,
    UnpairedScheduler,
    ComparedLive,
    TrendHistory,
}

pub fn view(fixture: Fixture) -> LedgerView {
    match fixture {
        Fixture::Steady => stored_view(steady_samples(), steady_scheduler()),
        Fixture::Spiky => stored_view(spiky_samples(), steady_scheduler()),
        Fixture::LossyLive => live_view(lossy_live()),
        Fixture::UnpairedScheduler => live_view(unpaired_live()),
        Fixture::ComparedLive => compared_view(),
        Fixture::TrendHistory => trend_view(),
    }
}

/// A workload with three runs, one of which shifted materially.
fn trend_view() -> LedgerView {
    let mut view = stored_view(steady_samples(), steady_scheduler());
    view.sessions = vec![
        session_item(4242, "v1.0", None),
        session_item(4244, "v2.0", None),
    ];
    view.trend = Some(crate::trend::TrendData {
        program: "worker".to_string(),
        samples_available: false,
        rows: vec![
            crate::trend::TrendRow {
                label: "worker v1.0".to_string(),
                version: Some("v1.0".to_string()),
                started: 1_700_000_000,
                cpu: None,
                rss: None,
                wakeups: Some(120),
                p99: Some(2_000_000),
                change_point: false,
            },
            crate::trend::TrendRow {
                label: "worker v2.0".to_string(),
                version: Some("v2.0".to_string()),
                started: 1_700_100_000,
                cpu: None,
                rss: None,
                wakeups: Some(400),
                p99: Some(9_000_000),
                change_point: true,
            },
        ],
    });
    view
}

/// A live run with a stored baseline pinned beside it.
///
/// The two sides differ: the baseline was calm and the live run is not,
/// so the comparison has something to say — and the live side is only
/// partly observed, so the coverage says so too.
fn compared_view() -> LedgerView {
    let mut view = live_view(lossy_live());
    let baseline = RunSide::new(
        (0..12)
            .map(|tick| TimelinePoint {
                timestamp: MonotonicTimestamp::from_nanos(tick * 1_000_000_000),
                elapsed_nanos: tick * 1_000_000_000,
                cpu_ticks: None,
                cpu_percent: Some(4.0 + tick as f64 * 0.2),
                rss_bytes: Some(16_777_216),
                pss_bytes: None,
                context_switch_delta: Some(2),
                io_read_delta: None,
                io_write_delta: None,
            })
            .collect(),
        0,
    );
    let current = RunSide::new(view.points.clone(), 0);
    let baseline_meta =
        SessionMeta::provisional(4242, 7, "worker", "worker", None, 1_700_000_000, 0);
    let current_meta =
        SessionMeta::provisional(4243, 7, "worker", "worker", None, 1_700_000_000, 0);
    view.comparison =
        crate::compare::compare_live(&baseline, &current, &baseline_meta, &current_meta).ok();
    view
}

fn raw(nanos: u64, tick: u64, cpu: u64, rss: u64, ctxsw: u64, io: u64) -> RawSample {
    RawSample {
        timestamp: MonotonicTimestamp::from_nanos(nanos),
        tick,
        cpu_ticks: Some(cpu),
        rss_bytes: Some(rss),
        pss_bytes: None,
        voluntary_ctxsw: Some(ctxsw),
        nonvoluntary_ctxsw: Some(0),
        io_read_bytes: Some(io),
        io_write_bytes: Some(io),
        io_rchar_bytes: Some(io),
        io_wchar_bytes: Some(io),
    }
}

fn steady_samples() -> Vec<RawSample> {
    (0..12)
        .map(|tick| {
            raw(
                tick * 1_000_000_000,
                tick,
                tick * 50,
                16_777_216 + tick * 65_536,
                tick * 4,
                tick * 1_024,
            )
        })
        .collect()
}

fn spiky_samples() -> Vec<RawSample> {
    let mut cpu = 0;
    (0..12)
        .map(|tick| {
            cpu += if (4..=6).contains(&tick) { 95 } else { 8 };
            raw(
                tick * 1_000_000_000,
                tick,
                cpu,
                16_777_216 + tick * 65_536,
                tick * 4,
                tick * 1_024,
            )
        })
        .collect()
}

fn delay(tid: i32, start_nanos: u64, delay_nanos: u64) -> WakeupDelay {
    WakeupDelay {
        tid,
        wakeup_at: MonotonicTimestamp::from_nanos(start_nanos),
        switch_in_at: MonotonicTimestamp::from_nanos(start_nanos + delay_nanos),
    }
}

fn steady_scheduler() -> Option<SchedulerSummary> {
    let delays = vec![
        delay(11, 1_000_000, 25_000),
        delay(11, 2_000_000, 31_000),
        delay(12, 3_000_000, 4_000_000),
        delay(12, 4_000_000, 72_000),
    ];
    SchedulerSummary::from_delays(true, 5, &delays, 1, 0, 0)
}

fn session_item(pid: i32, outcome: &str, scheduler: Option<SchedulerSummary>) -> SessionListItem {
    // The stored fixtures carry a user-supplied identity, so the snapshots
    // cover the identity row; the live fixtures stay process-named, so the
    // snapshots cover its absence too.
    let mut identity = ryuk_core::identity::RunIdentity::from_comm("worker")
        .with_program("my-server")
        .with_version("v2.3.0")
        .with_tag("release");
    identity.experiment = Some(ryuk_core::identity::Attributed::user("parser-refactor"));
    SessionListItem {
        path: PathBuf::from(format!("/tmp/ryuk-demo-{pid}.redb")),
        meta: SessionMeta {
            id: 1,
            pid,
            process_start_time: 7,
            comm: "worker".to_string(),
            cmdline: "worker --serve".to_string(),
            boot_id: None,
            clock_ticks_per_second: Some(100),
            wall_start_secs: 1_700_000_000,
            monotonic_start_nanos: Some(0),
            wall_end_secs: 1_700_000_012,
            monotonic_end_nanos: Some(12_000_000_000),
            outcome: outcome.to_string(),
            samples: 12,
            dropped_samples: 0,
            scheduler,
            events: vec![SessionEventRecord {
                kind: "comm".to_string(),
                tick: 3,
                description: "comm changed worker -> worker".to_string(),
            }],
            events_dropped: 0,
            evidence_ranges: Vec::new(),
            chunk_format_version: CHUNK_FORMAT_VERSION,
            environment: ryuk_core::identity::RunEnvironment::default(),
            identity,
            notes: Vec::new(),
        },
        live: false,
        live_socket: None,
    }
}

fn stored_view(samples: Vec<RawSample>, scheduler: Option<SchedulerSummary>) -> LedgerView {
    let item = session_item(4242, "finished", scheduler.clone());
    LedgerView {
        sessions: vec![item],
        selected: 0,
        focus: Focus::Timeline,
        points: timeline(&samples, 100),
        summary: summarize(&samples, 100),
        scheduler,
        truncated: false,
        corrupt_chunks_skipped: 0,
        issues: 0,
        active_store_path: PathBuf::from("/tmp/ryuk-demo-4242.redb"),
        live: None,
        comparison: None,
        trend: None,
    }
}

fn header(pid: i32) -> LiveHeader {
    LiveHeader {
        pid,
        process_start_time: 7,
        comm: "worker".to_string(),
        cmdline: "worker --serve".to_string(),
        monotonic_start_nanos: 0,
        wall_start_secs: 1_700_000_000,
        clock_ticks_per_second: 100,
        interval_nanos: 1_000_000_000,
        store_path: None,
    }
}

fn lossy_live() -> LiveSession {
    let mut live = LiveSession::new();
    live.ingest(LiveMessage::Header(header(4243)));
    // One batch arrived with five frames the producer could not deliver:
    // the viewer must show the loss, not draw through it.
    live.ingest(LiveMessage::Samples(SampleBatch {
        samples: steady_samples(),
        dropped: 5,
    }));
    live.ingest(LiveMessage::Scheduler(SchedulerSnapshot {
        wakeups: 40,
        paired: 3,
        unpaired: 37,
        p50_nanos: Some(31_000),
        p99_nanos: Some(4_000_000),
        buckets: [0, 2, 0, 1, 0, 0],
        lost_events: 2,
    }));
    live.ingest(LiveMessage::Event(LifecycleNotice {
        kind: "comm".to_string(),
        tick: 4,
        description: "comm changed worker -> worker".to_string(),
    }));
    live.ingest(LiveMessage::Gap(SamplingGapNotice {
        after_tick: 7,
        expected_nanos: 1_000_000_000,
        actual_nanos: 2_500_000_000,
    }));
    live
}

fn unpaired_live() -> LiveSession {
    let mut live = LiveSession::new();
    live.ingest(LiveMessage::Header(header(4244)));
    live.ingest(LiveMessage::Samples(SampleBatch {
        samples: steady_samples(),
        dropped: 0,
    }));
    // Wakeups with nothing paired yet: percentiles are absent, not zero.
    live.ingest(LiveMessage::Scheduler(SchedulerSnapshot {
        wakeups: 9,
        paired: 0,
        unpaired: 9,
        p50_nanos: None,
        p99_nanos: None,
        buckets: [0; 6],
        lost_events: 0,
    }));
    live
}

fn live_view(live: LiveSession) -> LedgerView {
    let samples = live.to_vec();
    let mut item = session_item(4243, "recording", None);
    item.live = true;
    LedgerView {
        sessions: vec![item],
        selected: 0,
        focus: Focus::Sessions,
        points: timeline(&samples, 100),
        summary: summarize(&samples, 100),
        scheduler: None,
        truncated: false,
        corrupt_chunks_skipped: 0,
        issues: 0,
        active_store_path: PathBuf::from("/tmp/ryuk-demo-live.redb"),
        live: Some(live),
        comparison: None,
        trend: None,
    }
}
