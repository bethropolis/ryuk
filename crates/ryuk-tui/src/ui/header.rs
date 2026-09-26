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

    let mut spans = vec![
        Span::styled(
            " RYUK LEDGER ",
            theme::value(theme::ACCENT).bg(Color::Black),
        ),
        Span::raw(" "),
        Span::styled(
            format!("Session: {active_name}"),
            theme::value(Color::White),
        ),
    ];
    // A live session is named as such, with the reachability spelled out:
    // "streaming" and "not connected" mean very different things to someone
    // deciding whether what they are looking at is current.
    if let Some(live) = view.live.as_ref() {
        let (badge, color) = match live.state() {
            crate::live::LiveState::Streaming => (" ● LIVE ", theme::LIVE),
            crate::live::LiveState::Finished => (" ○ FINALIZED ", theme::MUTED),
            crate::live::LiveState::Unavailable => (" ⚠ NO FEED ", theme::WARN),
            crate::live::LiveState::Disconnected => (" ○ OFFLINE ", theme::MUTED),
        };
        spans.push(theme::badge(badge, color, Color::Black));
        spans.push(Span::styled(
            format!(" {} observation(s)", live.len()),
            theme::muted(),
        ));
        // Any incompleteness is stated, never smoothed over.
        if let Some(loss) = live.loss_summary() {
            spans.push(Span::styled(
                format!("  •  {loss}"),
                theme::value(theme::WARN),
            ));
        }
    } else {
        spans.push(Span::styled(
            format!("  •  Path: {}", view.active_store_path.display()),
            theme::muted(),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}
