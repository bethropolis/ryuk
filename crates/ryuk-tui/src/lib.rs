#![cfg(feature = "tui")]

use std::io;
use std::path::PathBuf;
use std::time::Duration;

use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Axis, Block, Chart, Dataset, GraphType, List, ListItem, Paragraph};
use rustix::process::{Pid, Signal, kill_process};
use thiserror::Error;

use ryuk_analysis::{TimelinePoint, summarize, timeline};
use ryuk_core::time::MonotonicTimestamp;
use ryuk_storage::{
    ChunkStore, RedbStore, SessionCatalog, SessionMeta, StorageError, StoragePaths,
};

const DEFAULT_POINTS: usize = 120;
const MAX_POINTS: usize = 1_000;
const DEFAULT_SESSIONS: usize = 2_000;

#[derive(Debug, Error)]
pub enum TuiError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("history unavailable: {0}")]
    Unavailable(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionListItem {
    pub path: PathBuf,
    pub meta: SessionMeta,
    pub live: bool,
}

#[derive(Debug, Clone)]
pub struct LedgerView {
    pub sessions: Vec<SessionListItem>,
    pub selected: usize,
    pub focus: Focus,
    pub points: Vec<TimelinePoint>,
    pub summary: ryuk_analysis::WindowSummary,
    pub scheduler: Option<ryuk_storage::SchedulerSummary>,
    pub truncated: bool,
    pub corrupt_chunks_skipped: u64,
    pub issues: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Sessions,
    Timeline,
    Evidence,
}

pub fn run_catalog(limit: Option<usize>, clock_ticks_per_second: u64) -> Result<(), TuiError> {
    let paths = StoragePaths::from_environment();
    let mut limit = limit;
    let mut view = load_ledger(&paths, None, limit, clock_ticks_per_second)?;
    let mut terminal = ratatui::init();
    let result = (|| -> Result<(), TuiError> {
        loop {
            terminal.draw(|frame| render(frame, &view))?;
            if !event::poll(Duration::from_millis(250))? {
                continue;
            }
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind != KeyEventKind::Press {
                continue;
            }
            match key.code {
                KeyCode::Char('q') | KeyCode::Esc => break Ok(()),
                KeyCode::Tab => {
                    view.focus = match view.focus {
                        Focus::Sessions => Focus::Timeline,
                        Focus::Timeline => Focus::Evidence,
                        Focus::Evidence => Focus::Sessions,
                    };
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    view.selected = view.selected.saturating_sub(1);
                    view = reload_selected(&paths, view, limit, clock_ticks_per_second)?;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if view.selected + 1 < view.sessions.len() {
                        view.selected += 1;
                    }
                    view = reload_selected(&paths, view, limit, clock_ticks_per_second)?;
                }
                KeyCode::Char('r') => {
                    view = load_ledger(&paths, Some(view.selected), limit, clock_ticks_per_second)?;
                }
                KeyCode::Char('d') => {
                    if let Some(item) = view.sessions.get(view.selected)
                        && item.live
                    {
                        let _ = detach(item.meta.pid);
                        view = load_ledger(
                            &paths,
                            Some(view.selected),
                            limit,
                            clock_ticks_per_second,
                        )?;
                    }
                }
                KeyCode::Char('z') | KeyCode::Char('+') => {
                    let current = limit.unwrap_or(DEFAULT_POINTS);
                    limit = Some(current.saturating_mul(2).clamp(1, MAX_POINTS));
                    view = reload_selected(&paths, view, limit, clock_ticks_per_second)?;
                }
                KeyCode::Char('-') => {
                    let current = limit.unwrap_or(DEFAULT_POINTS);
                    limit = Some((current / 2).clamp(1, MAX_POINTS));
                    view = reload_selected(&paths, view, limit, clock_ticks_per_second)?;
                }
                _ => {}
            }
        }
    })();
    ratatui::restore();
    result
}

pub fn load_ledger(
    paths: &StoragePaths,
    selected: Option<usize>,
    limit: Option<usize>,
    clock_ticks_per_second: u64,
) -> Result<LedgerView, TuiError> {
    let catalog = SessionCatalog::discover_limited(paths.sessions_dir(), DEFAULT_SESSIONS)?;
    let sessions = catalog
        .sessions()
        .iter()
        .map(|session| SessionListItem {
            path: session.path.clone(),
            meta: session.meta.clone(),
            live: paths
                .run_dir()
                .join(format!("{}.pid", session.meta.pid))
                .exists(),
        })
        .collect::<Vec<_>>();
    if sessions.is_empty() {
        return Err(TuiError::Unavailable(
            "no session files found in the XDG sessions directory".to_string(),
        ));
    }
    let selected = selected.unwrap_or(0).min(sessions.len() - 1);
    let item = &sessions[selected];
    let scheduler = item.meta.scheduler.clone();
    let store = RedbStore::open_read_only(&item.path)?;
    let start = item.meta.monotonic_start_nanos.ok_or_else(|| {
        TuiError::Unavailable(format!("session {} has no monotonic start", item.meta.id))
    })?;
    let end = item.meta.monotonic_end_nanos.unwrap_or(u64::MAX);
    let limit = limit.unwrap_or(DEFAULT_POINTS).clamp(1, MAX_POINTS);
    let read = store.read_window(
        MonotonicTimestamp::from_nanos(start),
        MonotonicTimestamp::from_nanos(end),
        limit,
    )?;
    Ok(LedgerView {
        sessions,
        selected,
        focus: Focus::Sessions,
        points: timeline(&read.samples, clock_ticks_per_second),
        summary: summarize(&read.samples, clock_ticks_per_second),
        scheduler,
        truncated: read.truncated,
        corrupt_chunks_skipped: read.corrupt_chunks_skipped,
        issues: catalog.issues().len(),
    })
}

fn reload_selected(
    paths: &StoragePaths,
    mut view: LedgerView,
    limit: Option<usize>,
    clock_ticks_per_second: u64,
) -> Result<LedgerView, TuiError> {
    let selected = view.selected;
    let focus = view.focus;
    let mut next = load_ledger(paths, Some(selected), limit, clock_ticks_per_second)?;
    next.focus = focus;
    view = next;
    Ok(view)
}

pub fn render(frame: &mut Frame<'_>, view: &LedgerView) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(frame.area());
    frame.render_widget(Paragraph::new(" Ryuk Ledger — session evidence"), root[0]);
    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(28), Constraint::Min(1)])
        .split(root[1]);
    render_sessions(frame, view, body[0]);
    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(7),
            Constraint::Min(4),
            Constraint::Length(10),
        ])
        .split(body[1]);
    render_kpis(frame, view, right[0]);
    render_chart(frame, view, right[1]);
    render_evidence(frame, view, right[2]);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::raw(" Tab focus "),
            Span::raw("↑/↓ j/k select "),
            Span::raw("z zoom "),
            Span::raw("d detach "),
            Span::raw("r reload "),
            Span::raw("q quit"),
        ])),
        root[2],
    );
}

fn render_sessions(frame: &mut Frame<'_>, view: &LedgerView, area: ratatui::layout::Rect) {
    let items = view
        .sessions
        .iter()
        .enumerate()
        .map(|(index, session)| {
            let marker = if session.live {
                "● LIVE"
            } else {
                "○ Finished"
            };
            ListItem::new(Line::from(vec![
                Span::raw(if index == view.selected { "› " } else { "  " }),
                Span::raw(format!("{} {}", session.meta.pid, session.meta.comm)),
                Span::raw(format!("  {marker}")),
            ]))
        })
        .collect::<Vec<_>>();
    let title = format!(
        " Sessions ({}){} ",
        view.sessions.len(),
        if view.focus == Focus::Sessions {
            "·focus"
        } else {
            ""
        }
    );
    frame.render_widget(List::new(items).block(Block::bordered().title(title)), area);
}

fn render_kpis(frame: &mut Frame<'_>, view: &LedgerView, area: ratatui::layout::Rect) {
    let cpu = view
        .summary
        .cpu
        .and_then(|cpu| cpu.mean_percent)
        .map_or_else(|| "unavailable".to_string(), |value| format!("{value:.1}%"));
    let rss = view.summary.memory.rss.map_or_else(
        || "unavailable".to_string(),
        |memory| format!("{:.1} MiB", memory.last_bytes as f64 / 1_048_576.0),
    );
    let wakeups = view.scheduler.as_ref().map_or_else(
        || "unavailable".to_string(),
        |scheduler| {
            format!(
                "{} / p50 {}",
                scheduler.wakeups,
                scheduler
                    .p50_nanos
                    .map_or_else(|| "unavailable".to_string(), |nanos| format!("{nanos}ns"))
            )
        },
    );
    let text = format!(
        " CPU {cpu}   RSS {rss}   WAKEUPS {wakeups}   PSI unavailable\n samples {}   scheduler {}   storage loss {}",
        view.summary.samples,
        if view.scheduler.is_some() {
            "available"
        } else {
            "unavailable"
        },
        view.corrupt_chunks_skipped
    );
    frame.render_widget(
        Paragraph::new(text).block(Block::bordered().title(" KPIs ")),
        area,
    );
}

fn render_chart(frame: &mut Frame<'_>, view: &LedgerView, area: ratatui::layout::Rect) {
    let cpu = view
        .points
        .iter()
        .enumerate()
        .filter_map(|(index, point)| point.cpu_percent.map(|value| (index as f64, value)))
        .collect::<Vec<_>>();
    let rss = view
        .points
        .iter()
        .enumerate()
        .filter_map(|(index, point)| {
            point
                .rss_bytes
                .map(|value| (index as f64, value as f64 / 1_048_576.0))
        })
        .collect::<Vec<_>>();
    let max = cpu
        .iter()
        .chain(rss.iter())
        .map(|(_, value)| *value)
        .fold(100.0_f64, f64::max)
        .max(1.0);
    let datasets = vec![
        Dataset::default()
            .name("CPU %")
            .marker(Marker::Braille)
            .graph_type(GraphType::Line)
            .style(ratatui::style::Style::default().fg(ratatui::style::Color::Cyan))
            .data(&cpu),
        Dataset::default()
            .name("RSS MiB")
            .marker(Marker::Braille)
            .graph_type(GraphType::Line)
            .style(ratatui::style::Style::default().fg(ratatui::style::Color::Magenta))
            .data(&rss),
    ];
    let chart = Chart::new(datasets)
        .block(Block::bordered().title(" Timeline — Braille "))
        .x_axis(
            Axis::default()
                .title("sample")
                .bounds([0.0, view.points.len().saturating_sub(1).max(1) as f64])
                .labels(vec![Line::from("start"), Line::from("now")]),
        )
        .y_axis(
            Axis::default()
                .title("CPU % / RSS MiB")
                .bounds([0.0, max])
                .labels(vec!["0".into(), format!("{max:.0}")]),
        );
    frame.render_widget(chart, area);
}

fn render_evidence(frame: &mut Frame<'_>, view: &LedgerView, area: ratatui::layout::Rect) {
    let mut lines = vec![
        Line::from(vec![
            Span::raw("[EVENT] "),
            Span::raw(
                view.sessions
                    .get(view.selected)
                    .map_or("no session", |session| session.meta.outcome.as_str()),
            ),
        ]),
        Line::from(format!(
            "[WARN]  storage skipped {} corrupt chunk(s)",
            view.corrupt_chunks_skipped
        )),
    ];
    if let Some(session) = view.sessions.get(view.selected) {
        for event in session.meta.events.iter().take(3) {
            lines.push(Line::from(format!(
                "[EVENT] tick {} {}",
                event.tick, event.description
            )));
        }
        if session.meta.events_dropped > 0 {
            lines.push(Line::from(format!(
                "[WARN]  {} lifecycle event(s) omitted",
                session.meta.events_dropped
            )));
        }
    }
    if let Some(scheduler) = &view.scheduler {
        let max_count = scheduler
            .histogram
            .iter()
            .copied()
            .max()
            .unwrap_or(1)
            .max(1);
        for (label, count) in [
            ("<50us", scheduler.histogram[0]),
            ("50-100us", scheduler.histogram[1]),
            ("100-500us", scheduler.histogram[2]),
            ("500us-1ms", scheduler.histogram[3]),
            ("1-5ms", scheduler.histogram[4]),
            (">=5ms", scheduler.histogram[5]),
        ] {
            let width = (count.saturating_mul(20) / max_count) as usize;
            lines.push(Line::from(format!(
                "[HIST]  {label:<10} {:<20} {count}",
                "#".repeat(width)
            )));
        }
        lines.push(Line::from(format!(
            "[EVENT] wakeups {} · unpaired {} · lost {}",
            scheduler.wakeups, scheduler.unpaired, scheduler.lost_events
        )));
        lines.push(Line::from(format!(
            "[SPIKE] latency p50 {}ns · p99 {}ns",
            scheduler
                .p50_nanos
                .map_or_else(|| "unavailable".to_string(), |value| value.to_string()),
            scheduler
                .p99_nanos
                .map_or_else(|| "unavailable".to_string(), |value| value.to_string())
        )));
    } else {
        lines.push(Line::from("[WARN]  scheduler unavailable"));
    }
    if view.truncated {
        lines.push(Line::from("[WARN]  timeline window truncated"));
    }
    if view.issues > 0 {
        lines.push(Line::from(format!(
            "[WARN]  {} catalog issue(s)",
            view.issues
        )));
    }
    frame.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(" Latency / Evidence Ledger ")),
        area,
    );
}

fn detach(target_pid: i32) -> io::Result<()> {
    let paths = StoragePaths::from_environment();
    let tracker_path = paths.run_dir().join(format!("{target_pid}.pid"));
    let bytes = std::fs::read(tracker_path)?;
    let value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let observer_pid = value
        .get("observer_pid")
        .and_then(serde_json::Value::as_i64)
        .and_then(|pid| i32::try_from(pid).ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "tracker has no observer PID"))?;
    let pid = Pid::from_raw(observer_pid)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid observer PID"))?;
    kill_process(pid, Signal::TERM).map_err(io::Error::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryuk_core::sample::RawSample;
    use ryuk_storage::{CHUNK_FORMAT_VERSION, ChunkBuilder, RetentionPolicy, SessionMeta};

    fn paths(root: &std::path::Path) -> StoragePaths {
        StoragePaths::from_values(
            Some(root.join("data").as_os_str()),
            Some(root.join("state").as_os_str()),
            Some(root.join("config").as_os_str()),
            Some(root.as_os_str()),
        )
    }

    fn sample(nanos: u64, cpu: u64, rss: u64) -> RawSample {
        RawSample {
            timestamp: MonotonicTimestamp::from_nanos(nanos),
            tick: 0,
            cpu_ticks: Some(cpu),
            rss_bytes: Some(rss),
            pss_bytes: None,
            voluntary_ctxsw: Some(0),
            nonvoluntary_ctxsw: Some(0),
            io_read_bytes: None,
            io_write_bytes: None,
            io_rchar_bytes: None,
            io_wchar_bytes: None,
        }
    }

    #[test]
    fn zero_argument_ledger_loads_newest_session() {
        let root = std::env::temp_dir().join(format!("ryuk-tui-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = paths(&root);
        std::fs::create_dir_all(paths.sessions_dir()).expect("sessions directory");
        let store = RedbStore::open(paths.sessions_dir().join("20260101_000000_p2_hash.redb"))
            .expect("session store");
        let mut builder = ChunkBuilder::new(3);
        for sample in [sample(0, 0, 100), sample(1_000_000_000, 100, 200)] {
            if let Some(chunk) = builder.push(sample) {
                store
                    .store_chunk(&chunk, &RetentionPolicy::default())
                    .expect("chunk");
            }
        }
        if let Some(chunk) = builder.finish() {
            store
                .store_chunk(&chunk, &RetentionPolicy::default())
                .expect("tail chunk");
        }
        let meta = SessionMeta {
            id: 0,
            pid: 2,
            process_start_time: 3,
            comm: "worker".to_string(),
            cmdline: "worker".to_string(),
            wall_start_secs: 1_700_000_000,
            monotonic_start_nanos: Some(0),
            wall_end_secs: 1_700_000_002,
            monotonic_end_nanos: Some(2_000_000_000),
            outcome: "finished".to_string(),
            samples: 2,
            dropped_samples: 0,
            scheduler: None,
            events: Vec::new(),
            events_dropped: 0,
            chunk_format_version: CHUNK_FORMAT_VERSION,
        };
        store.store_session(&meta).expect("metadata");
        drop(store);
        let view = load_ledger(&paths, None, None, 100).expect("ledger");
        assert_eq!(view.sessions.len(), 1);
        assert_eq!(view.sessions[0].meta.pid, 2);
        assert!(!view.sessions[0].live);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn ledger_renders_with_ratatui_test_backend() {
        let root = std::env::temp_dir().join(format!("ryuk-tui-render-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = paths(&root);
        std::fs::create_dir_all(paths.sessions_dir()).expect("sessions directory");
        let store = RedbStore::open(paths.sessions_dir().join("20260101_000000_p2_hash.redb"))
            .expect("session store");
        let mut builder = ChunkBuilder::new(1);
        if let Some(chunk) = builder.push(sample(0, 0, 100)) {
            store
                .store_chunk(&chunk, &RetentionPolicy::default())
                .expect("chunk");
        }
        let meta = SessionMeta {
            id: 0,
            pid: 2,
            process_start_time: 3,
            comm: "worker".to_string(),
            cmdline: "worker".to_string(),
            wall_start_secs: 1_700_000_000,
            monotonic_start_nanos: Some(0),
            wall_end_secs: 1_700_000_001,
            monotonic_end_nanos: Some(1_000_000_000),
            outcome: "finished".to_string(),
            samples: 1,
            dropped_samples: 0,
            scheduler: None,
            events: Vec::new(),
            events_dropped: 0,
            chunk_format_version: CHUNK_FORMAT_VERSION,
        };
        store.store_session(&meta).expect("metadata");
        drop(store);
        let view = load_ledger(&paths, None, None, 100).expect("ledger");
        let backend = ratatui::backend::TestBackend::new(100, 30);
        let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
        terminal.draw(|frame| render(frame, &view)).expect("draw");
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("Ryuk Ledger"));
        assert!(rendered.contains("Evidence Ledger"));
        assert!(rendered.contains("PSI"));
        let _ = std::fs::remove_dir_all(root);
    }
}
