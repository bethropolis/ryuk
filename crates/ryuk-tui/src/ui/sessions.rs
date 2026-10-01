use std::time::{SystemTime, UNIX_EPOCH};

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem};

use crate::format::{format_seconds, truncate};
use crate::model::{Focus, LedgerView, SessionListItem};
use crate::theme::Theme;
use crate::ui_state::{Target, UiState};

pub fn render_sessions(frame: &mut Frame<'_>, view: &LedgerView, area: Rect, ui: &mut UiState) {
    let theme = ui.theme();
    let items = view
        .sessions
        .iter()
        .enumerate()
        .map(|(index, session)| session_item(&theme, session, index == view.selected))
        .collect::<Vec<_>>();

    let block = theme.panel(
        theme.heading(
            &format!(" Sessions [{}] ", view.sessions.len()),
            theme.accent(),
        ),
        view.focus == Focus::Sessions,
    );

    // Panel first, rows after: a click on a row selects the session, a click
    // elsewhere in the panel focuses the navigator.
    ui.hits_mut().push(area, Target::Panel(Focus::Sessions));
    let row_x = area.x.saturating_add(1);
    let row_width = area.width.saturating_sub(2);
    for (index, _) in view.sessions.iter().enumerate() {
        let row_y = area.y.saturating_add(1).saturating_add(index as u16 * 2);
        ui.hits_mut().push(
            Rect::new(row_x, row_y, row_width, 2),
            Target::Session(index),
        );
    }

    frame.render_widget(List::new(items).block(block), area);
}

fn session_item(theme: &Theme, session: &SessionListItem, is_selected: bool) -> ListItem<'static> {
    let name_style = if is_selected {
        theme.value(theme.white())
    } else {
        Style::default().fg(theme.gray())
    };
    let status = if session.live {
        ("● LIVE", theme.value(theme.live()))
    } else {
        ("○ Done", theme.muted_style())
    };

    let heading = Line::from(vec![
        Span::styled(
            if is_selected { "› " } else { "  " },
            theme.value(theme.accent()),
        ),
        Span::styled(format!("{:<5} ", session.meta.pid), name_style),
        Span::styled(
            format!("{:<10} ", truncate(&session.meta.comm, 10)),
            name_style,
        ),
        Span::styled(status.0, status.1),
    ]);

    let detail = Line::from(vec![
        Span::raw("    "),
        Span::styled(
            format!(
                "{} · {} samples",
                observed_duration(session),
                session.meta.samples
            ),
            theme.muted_style(),
        ),
    ]);

    let item = ListItem::new(vec![heading, detail]);
    if is_selected {
        item.style(Style::default().bg(theme.selected_background()))
    } else {
        item
    }
}

fn observed_duration(session: &SessionListItem) -> String {
    let seconds = session
        .meta
        .wall_end_secs
        .saturating_sub(session.meta.wall_start_secs);
    if seconds > 0 {
        return format_seconds(seconds);
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(session.meta.wall_start_secs);
    format_seconds(now.saturating_sub(session.meta.wall_start_secs))
}
