use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::model::LedgerView;
use crate::theme;

pub fn render_header(frame: &mut Frame<'_>, view: &LedgerView, area: Rect) {
    let active_name = view
        .sessions
        .get(view.selected)
        .map(|session| format!("{} (PID {})", session.meta.comm, session.meta.pid))
        .unwrap_or_else(|| "none".to_string());

    let header = Line::from(vec![
        Span::styled(
            " RYUK LEDGER ",
            theme::value(theme::ACCENT).bg(Color::Black),
        ),
        Span::raw(" "),
        Span::styled(
            format!("Session: {active_name}"),
            theme::value(Color::White),
        ),
        Span::styled(
            format!("  •  Path: {}", view.active_store_path.display()),
            theme::muted(),
        ),
    ]);
    frame.render_widget(Paragraph::new(header), area);
}
