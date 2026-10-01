use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::model::LedgerView;
use crate::theme::Theme;

pub fn render_header(
    frame: &mut Frame<'_>,
    view: &LedgerView,
    area: Rect,
    theme: &Theme,
    pulse: u8,
) {
    let active_name = view
        .sessions
        .get(view.selected)
        .map(|session| format!("{} (PID {})", session.meta.comm, session.meta.pid))
        .unwrap_or_else(|| "none".to_string());

    let mut spans = vec![
        Span::styled(
            " RYUK LEDGER ",
            theme.value(theme.accent()).bg(Color::Black),
        ),
        Span::raw(" "),
        Span::styled(
            format!("Session: {active_name}"),
            theme.value(theme.white()),
        ),
    ];
    // A live session is named as such, with the reachability spelled out:
    // "streaming" and "not connected" mean very different things to someone
    // deciding whether what they are looking at is current.
    if let Some(live) = view.live.as_ref() {
        let (badge, color) = match live.state() {
            crate::live::LiveState::Streaming => (" ● LIVE ", theme.live()),
            crate::live::LiveState::Finished => (" ○ FINALIZED ", theme.muted()),
            crate::live::LiveState::Unavailable => (" ⚠ NO FEED ", theme.loss()),
            crate::live::LiveState::Disconnected => (" ○ OFFLINE ", theme.muted()),
        };
        // The pulse breathes emphasis, never shape: the dot stays a dot, so
        // a monochrome snapshot and a live terminal show the same glyphs.
        let mut badge_style = ratatui::style::Style::default().bg(color).fg(theme.black());
        if pulse == 1 {
            badge_style = badge_style.bold();
        }
        spans.push(Span::styled(badge, badge_style));
        spans.push(Span::styled(
            format!(" {} observation(s)", live.len()),
            theme.muted_style(),
        ));
        // Any incompleteness is stated, never smoothed over.
        if let Some(loss) = live.loss_summary() {
            spans.push(Span::styled(
                format!("  •  {loss}"),
                theme.value(theme.loss()),
            ));
        }
    } else {
        spans.push(Span::styled(
            format!("  •  Path: {}", view.active_store_path.display()),
            theme.muted_style(),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}
