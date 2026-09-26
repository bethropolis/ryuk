mod charts;
mod evidence;
mod footer;
mod header;
mod kpis;
mod sessions;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};

use crate::model::LedgerView;

pub use charts::render_charts;
pub use evidence::{render_evidence_ledger, render_latency_histogram};
pub use footer::render_footer;
pub use header::render_header;
pub use kpis::render_kpis;
pub use sessions::render_sessions;

pub fn render(frame: &mut Frame<'_>, view: &LedgerView) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // Top status bar
            Constraint::Min(1),    // Main workspace
            Constraint::Length(1), // Bottom hotkey toolbar
        ])
        .split(frame.area());

    render_header(frame, view, root[0]);
    render_workspace(frame, view, root[1]);
    render_footer(frame, root[2]);
}

fn render_workspace(frame: &mut Frame<'_>, view: &LedgerView, area: Rect) {
    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(30), // Left session navigator
            Constraint::Min(50),    // Right analytical cockpit
        ])
        .split(area);

    render_sessions(frame, view, body[0]);
    render_cockpit(frame, view, body[1]);
}

fn render_cockpit(frame: &mut Frame<'_>, view: &LedgerView, area: Rect) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(5), // 4 KPI stat cards with sparklines
            Constraint::Min(10),   // Side-by-side CPU & RSS Braille charts
            Constraint::Length(8), // Wakeup latency distribution & evidence
        ])
        .split(area);

    render_kpis(frame, view, rows[0]);
    render_charts(frame, view, rows[1]);
    render_evidence_row(frame, view, rows[2]);
}

fn render_evidence_row(frame: &mut Frame<'_>, view: &LedgerView, area: Rect) {
    let panels = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(area);

    render_latency_histogram(frame, view, panels[0]);
    render_evidence_ledger(frame, view, panels[1]);
}
