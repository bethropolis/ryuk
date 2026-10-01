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
    render_cpu_chart(frame, view, charts[0], max_x, is_focused, theme);
    render_rss_chart(frame, view, charts[1], max_x, is_focused, theme);
}

fn render_cpu_chart(
    frame: &mut Frame<'_>,
    view: &LedgerView,
    area: Rect,
    max_x: f64,
    is_focused: bool,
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
        .block(theme.panel(theme.heading(" CPU Dynamics (%) ", theme.cpu()), is_focused))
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
            theme.heading(" Memory Footprint (MiB) ", theme.memory()),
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
