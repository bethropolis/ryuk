#![cfg(feature = "tui")]

use std::io;
use std::time::Duration;

use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::widgets::{Block, Paragraph};
use thiserror::Error;

use ryuk_analysis::{TimelinePoint, timeline};
use ryuk_core::time::MonotonicTimestamp;
use ryuk_storage::{ChunkStore, RedbStore, SessionMeta, StorageError};

const DEFAULT_POINTS: usize = 120;
const MAX_POINTS: usize = 1_000;

#[derive(Debug, Error)]
pub enum TuiError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("history unavailable: {0}")]
    Unavailable(String),
}

#[derive(Debug, Clone)]
pub struct TimelineView {
    pub session_id: u64,
    pub pid: i32,
    pub points: Vec<TimelinePoint>,
    pub truncated: bool,
    pub corrupt_chunks_skipped: u64,
}

pub fn run(
    path: &str,
    session_id: Option<u64>,
    limit: Option<usize>,
    clock_ticks_per_second: u64,
) -> Result<(), TuiError> {
    let store = RedbStore::open(path)?;
    let mut view = load_view(&store, session_id, limit, clock_ticks_per_second)?;
    let mut terminal = ratatui::init();
    let result = (|| -> Result<(), TuiError> {
        loop {
            terminal.draw(|frame| render(frame, &view))?;
            if !event::poll(Duration::from_millis(250))? {
                continue;
            }
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => break Ok(()),
                    KeyCode::Char('r') => {
                        view = load_view(&store, session_id, limit, clock_ticks_per_second)?
                    }
                    _ => {}
                }
            }
        }
    })();
    ratatui::restore();
    result
}

pub fn load_view<S: ChunkStore>(
    store: &S,
    session_id: Option<u64>,
    limit: Option<usize>,
    clock_ticks_per_second: u64,
) -> Result<TimelineView, TuiError> {
    let session = select_session(store, session_id)?;
    let (Some(start), Some(end)) = (session.monotonic_start_nanos, session.monotonic_end_nanos)
    else {
        return Err(TuiError::Unavailable(format!(
            "session {} has no monotonic anchors",
            session.id
        )));
    };
    let limit = limit.unwrap_or(DEFAULT_POINTS).clamp(1, MAX_POINTS);
    let read = store.read_window(
        MonotonicTimestamp::from_nanos(start),
        MonotonicTimestamp::from_nanos(end),
        limit,
    )?;
    Ok(TimelineView {
        session_id: session.id,
        pid: session.pid,
        points: timeline(&read.samples, clock_ticks_per_second),
        truncated: read.truncated,
        corrupt_chunks_skipped: read.corrupt_chunks_skipped,
    })
}

pub fn render(frame: &mut Frame<'_>, view: &TimelineView) {
    let areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(frame.area());
    let header = format!(
        "ryuk timeline — session {} (pid {})\n{} points{}{}",
        view.session_id,
        view.pid,
        view.points.len(),
        if view.truncated { " — truncated" } else { "" },
        if view.corrupt_chunks_skipped > 0 {
            format!(
                " — {} corrupt chunk(s) skipped",
                view.corrupt_chunks_skipped
            )
        } else {
            String::new()
        }
    );
    frame.render_widget(Paragraph::new(header), areas[0]);
    frame.render_widget(
        Paragraph::new(render_lines(view)).block(Block::bordered().title("Timeline")),
        areas[1],
    );
    frame.render_widget(Paragraph::new("q quit   r reload"), areas[2]);
}

fn render_lines(view: &TimelineView) -> String {
    view.points
        .iter()
        .map(|point| {
            let cpu = point
                .cpu_percent
                .map(|value| format!("{value:.2}%"))
                .unwrap_or_else(|| "unavailable".to_string());
            let rss = point
                .rss_bytes
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unavailable".to_string());
            format!(
                "+{:.3}s  cpu {cpu:<11}  rss {rss}",
                point.elapsed_nanos as f64 / 1_000_000_000.0
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn select_session<S: ChunkStore>(
    store: &S,
    requested: Option<u64>,
) -> Result<SessionMeta, TuiError> {
    if let Some(id) = requested {
        return store
            .load_session(id)?
            .ok_or_else(|| TuiError::Unavailable(format!("session {id} is not present")));
    }
    store
        .list_sessions()?
        .pop()
        .ok_or_else(|| TuiError::Unavailable("store contains no sessions".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryuk_core::sample::RawSample;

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
    fn renders_through_ratatui_test_backend() {
        let backend = ratatui::backend::TestBackend::new(50, 10);
        let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
        let view = TimelineView {
            session_id: 1,
            pid: 2,
            points: timeline(&[sample(0, 0, 100)], 100),
            truncated: false,
            corrupt_chunks_skipped: 0,
        };
        terminal.draw(|frame| render(frame, &view)).expect("draw");
        let buffer = terminal.backend().buffer();
        let rendered: String = buffer.content().iter().map(|cell| cell.symbol()).collect();
        assert!(rendered.contains("ryuk timeline"));
        assert!(rendered.contains("q quit"));
    }

    #[test]
    fn render_lines_preserves_unavailable_values() {
        let view = TimelineView {
            session_id: 1,
            pid: 2,
            points: timeline(
                &[
                    sample(0, 0, 100),
                    sample(1_000_000_000, 100, 100),
                    RawSample {
                        cpu_ticks: None,
                        rss_bytes: None,
                        ..sample(2_000_000_000, 100, 100)
                    },
                ],
                100,
            ),
            truncated: false,
            corrupt_chunks_skipped: 0,
        };
        let lines = render_lines(&view);
        assert!(lines.contains("cpu 100.00%"));
        assert!(lines.contains("cpu unavailable"));
        assert!(lines.contains("rss unavailable"));
    }
}
