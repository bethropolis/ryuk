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

/// The sessions currently shown, in catalog order, with their original
/// indices so clicks still select the right run. An experiment filter is
/// a view over references — it never copies or groups session data.
pub fn visible_sessions<'a>(
    view: &'a LedgerView,
    ui: &UiState,
) -> Vec<(usize, &'a SessionListItem)> {
    view.sessions
        .iter()
        .enumerate()
        .filter(|(_, session)| {
            ui.experiment_filter().is_none_or(|filter| {
                session
                    .meta
                    .identity
                    .experiment
                    .as_ref()
                    .is_some_and(|experiment| experiment.value.eq_ignore_ascii_case(filter))
            })
        })
        .collect()
}

pub fn render_sessions(frame: &mut Frame<'_>, view: &LedgerView, area: Rect, ui: &mut UiState) {
    let theme = ui.theme();
    let visible = visible_sessions(view, ui);
    let heights: Vec<u16> = visible
        .iter()
        .map(|(_, session)| if has_identity_line(session) { 3 } else { 2 })
        .collect();
    // Render only the rows that fit. An unscrolled list drew items past the
    // panel and left their hit regions outside it, so clicks landed on
    // whatever panel happened to be below (REVIEW §3.6).
    let capacity = area.height.saturating_sub(2) as usize;
    let selected_pos = visible
        .iter()
        .position(|(index, _)| *index == view.selected);
    let mut start = 0;
    let mut used = 0;
    for (pos, height) in heights.iter().enumerate() {
        used += *height as usize;
        if selected_pos == Some(pos) && used > capacity {
            while used > capacity && start < pos {
                used -= heights[start] as usize;
                start += 1;
            }
            break;
        }
    }
    let mut end = start;
    used = 0;
    while end < heights.len() {
        if used + heights[end] as usize > capacity && end > start {
            break;
        }
        used += heights[end] as usize;
        end += 1;
    }
    let shown = &visible[start..end];
    let items = shown
        .iter()
        .map(|(index, session)| session_item(&theme, session, *index == view.selected))
        .collect::<Vec<_>>();

    let title = match ui.experiment_filter() {
        Some(filter) => format!(" Sessions [{}] · exp:{filter} ", visible.len()),
        None => format!(" Sessions [{}] ", visible.len()),
    };
    let block = theme.panel(
        theme.heading(&title, theme.accent()),
        view.focus == Focus::Sessions,
    );

    // Panel first, rows after: a click on a row selects the session, a click
    // elsewhere in the panel focuses the navigator. Rows are two lines, or
    // three when the run carries an identity line — the regions track the
    // same heights the items render, or a click would land on the wrong run.
    ui.hits_mut().push(area, Target::Panel(Focus::Sessions));
    let row_x = area.x.saturating_add(1);
    let row_width = area.width.saturating_sub(2);
    let mut row_y = area.y.saturating_add(1);
    for ((index, _), height) in shown.iter().zip(heights[start..end].iter()) {
        let available = area.bottom().saturating_sub(row_y);
        if available == 0 {
            break;
        }
        ui.hits_mut().push(
            Rect::new(row_x, row_y, row_width, (*height).min(available)),
            Target::Session(*index),
        );
        row_y = row_y.saturating_add(*height);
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

    // The run's logical identity, not its process instance: program and
    // version when the run has them, tags when it carries any. Pre-identity
    // records show only the duration line, never an invented name.
    let identity = identity_line(session);

    let mut rows = vec![heading];
    if let Some(identity) = identity {
        rows.push(Line::from(vec![
            Span::raw("    "),
            Span::styled(truncate(&identity, 24), theme.muted_style()),
        ]));
    }
    rows.push(Line::from(vec![
        Span::raw("    "),
        Span::styled(
            format!(
                "{} · {} samples",
                observed_duration(session),
                session.meta.samples
            ),
            theme.muted_style(),
        ),
    ]));

    let item = ListItem::new(rows);
    if is_selected {
        item.style(Style::default().bg(theme.selected_background()))
    } else {
        item
    }
}

fn identity_line(session: &SessionListItem) -> Option<String> {
    let program = session.meta.identity.program.value.trim();
    let version = session
        .meta
        .identity
        .program_version
        .as_ref()
        .map(|version| version.value.trim())
        .filter(|version| !version.is_empty());
    let tags =
        (!session.meta.identity.tags.is_empty()).then(|| session.meta.identity.tags.display());
    let experiment = session
        .meta
        .identity
        .experiment
        .as_ref()
        .map(|experiment| format!("exp:{}", experiment.value.trim()))
        .filter(|_| {
            !session
                .meta
                .identity
                .experiment
                .as_ref()
                .is_some_and(|e| e.value.trim().is_empty())
        });
    let mut parts = Vec::new();
    if !program.is_empty() {
        parts.push(program.to_string());
    }
    if let Some(version) = version {
        parts.push(version.to_string());
    }
    if let Some(tags) = tags {
        parts.push(format!("[{tags}]"));
    }
    if let Some(experiment) = experiment {
        parts.push(experiment);
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// Whether this row renders the extra identity line. The hit map reads the
/// same function the renderer does, so regions and rows cannot disagree.
fn has_identity_line(session: &SessionListItem) -> bool {
    identity_line(session).is_some()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_line_names_the_experiment_when_present() {
        let mut session = crate::fixtures::view(crate::fixtures::Fixture::Steady)
            .sessions
            .remove(0);
        session.meta.identity.experiment = None;
        assert!(identity_line(&session).is_some_and(|line| !line.contains("exp:")));
        session.meta.identity.experiment = Some(ryuk_core::identity::Attributed::user("cache-on"));
        let line = identity_line(&session).expect("identity line");
        assert!(line.contains("exp:cache-on"), "{line}");
    }
}
