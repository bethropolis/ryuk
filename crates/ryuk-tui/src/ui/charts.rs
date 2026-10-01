use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::symbols::Marker;
use ratatui::text::Line;
use ratatui::widgets::{Axis, Chart, Dataset, GraphType};

use crate::format::mib;
use crate::model::{Focus, LedgerView};
use crate::theme::Theme;

pub fn render_charts(frame: &mut Frame<'_>, view: &LedgerView, area: Rect, theme: &Theme) {
    let is_focused = view.focus == Focus::Timeline;
    let charts = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(area);

    let max_x = view.points.len().saturating_sub(1).max(1) as f64;
    // Gaps and events cannot be placed honestly on a stock line chart — the
    // view holds derived points, not the tick-to-index map — so they are
    // named in the titles rather than drawn at guessed positions. A count in
    // the title is evidence; a marker at the wrong x would be fabrication.
    let annotation = chart_annotation(view);
    render_cpu_chart(
        frame,
        view,
        charts[0],
        max_x,
        is_focused,
        &annotation,
        theme,
    );
    render_rss_chart(
        frame,
        view,
        charts[1],
        max_x,
        is_focused,
        &annotation,
        theme,
    );
}

/// What the titles admit: how many gaps and lifecycle events this view
/// knows about, from the stream while live and from the record once stored.
fn chart_annotation(view: &LedgerView) -> String {
    let (mut gaps, mut events) = (0u64, 0u64);
    if let Some(live) = view.live.as_ref() {
        gaps = live.gaps().len() as u64 + live.gaps_dropped();
        events = live.events().len() as u64 + live.events_dropped();
    }
    if let Some(session) = view.sessions.get(view.selected) {
        events += session.meta.events.len() as u64 + session.meta.events_dropped;
    }
    let mut parts = Vec::new();
    if gaps > 0 {
        parts.push(if gaps == 1 {
            "1 gap".to_string()
        } else {
            format!("{gaps} gaps")
        });
    }
    if events > 0 {
        parts.push(if events == 1 {
            "1 event".to_string()
        } else {
            format!("{events} events")
        });
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" · {}", parts.join(" · "))
    }
}

fn render_cpu_chart(
    frame: &mut Frame<'_>,
    view: &LedgerView,
    area: Rect,
    max_x: f64,
    is_focused: bool,
    annotation: &str,
    theme: &Theme,
) {
    let points = view
        .points
        .iter()
        .enumerate()
        .filter_map(|(index, point)| {
            point
                .cpu_percent
                .map(|value| (index as f64, value.clamp(0.0, 100.0)))
        })
        .collect::<Vec<_>>();

    let dataset = vec![
        Dataset::default()
            .name("CPU %")
            .marker(Marker::Braille)
            .graph_type(GraphType::Line)
            .style(theme.value(theme.cpu()))
            .data(&points),
    ];

    let chart = Chart::new(dataset)
        .block(theme.panel(
            theme.heading(&format!(" CPU Dynamics (%){annotation} "), theme.cpu()),
            is_focused,
        ))
        .x_axis(
            Axis::default()
                .title("timeline")
                .bounds([0.0, max_x])
                .labels(vec![Line::from("start"), Line::from("now")]),
        )
        .y_axis(Axis::default().bounds([0.0, 100.0]).labels(vec![
            Line::from("0%"),
            Line::from("50%"),
            Line::from("100%"),
        ]));
    frame.render_widget(chart, area);
}

fn render_rss_chart(
    frame: &mut Frame<'_>,
    view: &LedgerView,
    area: Rect,
    max_x: f64,
    is_focused: bool,
    annotation: &str,
    theme: &Theme,
) {
    let points = view
        .points
        .iter()
        .enumerate()
        .filter_map(|(index, point)| point.rss_bytes.map(|bytes| (index as f64, mib(bytes))))
        .collect::<Vec<_>>();

    let max_rss = points
        .iter()
        .map(|(_, value)| *value)
        .fold(10.0_f64, f64::max)
        * 1.1;

    let dataset = vec![
        Dataset::default()
            .name("RSS (MiB)")
            .marker(Marker::Braille)
            .graph_type(GraphType::Line)
            .style(theme.value(theme.memory()))
            .data(&points),
    ];

    let chart = Chart::new(dataset)
        .block(theme.panel(
            theme.heading(
                &format!(" Memory Footprint (MiB){annotation} "),
                theme.memory(),
            ),
            is_focused,
        ))
        .x_axis(
            Axis::default()
                .title("timeline")
                .bounds([0.0, max_x])
                .labels(vec![Line::from("start"), Line::from("now")]),
        )
        .y_axis(Axis::default().bounds([0.0, max_rss]).labels(vec![
            Line::from("0"),
            Line::from(format!("{:.0}M", max_rss / 2.0)),
            Line::from(format!("{:.0}M", max_rss)),
        ]));
    frame.render_widget(chart, area);
}
