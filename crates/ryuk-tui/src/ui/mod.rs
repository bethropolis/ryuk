mod charts;
mod evidence;
mod footer;
mod header;
mod kpis;
mod sessions;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::Line;
use ratatui::widgets::Paragraph;

use crate::model::{Focus, LedgerView};
use crate::theme::{MIN_HEIGHT, MIN_WIDTH};
use crate::ui_state::{Target, UiState};

pub use charts::render_charts;
pub use evidence::{render_evidence_ledger, render_latency_histogram};
pub use footer::render_footer;
pub use header::render_header;
pub use kpis::render_kpis;
pub use sessions::render_sessions;

pub fn render(frame: &mut Frame<'_>, view: &LedgerView, ui: &mut UiState) {
    ui.begin_frame();
    let area = frame.area();
    // Below the floor the cockpit cannot be laid out without garbling: a
    // clear message, not a broken dashboard.
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        frame.render_widget(
            Paragraph::new(Line::from(format!(
                " Terminal too small for the ledger (need at least {MIN_WIDTH}x{MIN_HEIGHT})."
            ))),
            area,
        );
        return;
    }
    let theme = ui.theme();
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // Top status bar
            Constraint::Min(1),    // Main workspace
            Constraint::Length(1), // Bottom hotkey toolbar
        ])
        .split(area);

    render_header(frame, view, root[0], &theme);
    render_workspace(frame, view, root[1], ui, &theme);
    render_footer(frame, root[2], ui);
}

fn render_workspace(
    frame: &mut Frame<'_>,
    view: &LedgerView,
    area: Rect,
    ui: &mut UiState,
    theme: &crate::theme::Theme,
) {
    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(30), // Left session navigator
            Constraint::Min(50),    // Right analytical cockpit
        ])
        .split(area);

    render_sessions(frame, view, body[0], ui);
    render_cockpit(frame, view, body[1], ui, theme);
}

fn render_cockpit(
    frame: &mut Frame<'_>,
    view: &LedgerView,
    area: Rect,
    ui: &mut UiState,
    theme: &crate::theme::Theme,
) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(5), // 4 KPI stat cards with sparklines
            Constraint::Min(10),   // Side-by-side CPU & RSS Braille charts
            Constraint::Length(8), // Wakeup latency distribution & evidence
        ])
        .split(area);

    // Panel regions first; widgets push granular regions after, so rows and
    // buttons shadow their panel.
    ui.hits_mut().push(rows[1], Target::Panel(Focus::Timeline));
    ui.hits_mut().push(rows[2], Target::Panel(Focus::Evidence));
    render_kpis(frame, view, rows[0], theme);
    render_charts(frame, view, rows[1], theme);
    render_evidence_row(frame, view, rows[2], theme);
}

fn render_evidence_row(
    frame: &mut Frame<'_>,
    view: &LedgerView,
    area: Rect,
    theme: &crate::theme::Theme,
) {
    let panels = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(area);

    render_latency_histogram(frame, view, panels[0], theme);
    render_evidence_ledger(frame, view, panels[1], theme);
}
