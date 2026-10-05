use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::symbols::Marker;
use ratatui::text::Line;
use ratatui::widgets::{Axis, Chart, Dataset, GraphType};

use crate::format::{BYTES_PER_MIB, format_seconds, mib};
use crate::model::{Focus, LedgerView};
use crate::theme::Theme;
use crate::ui_state::{Target, TimelineGeometry, UiState};

pub fn render_charts(
    frame: &mut Frame<'_>,
    view: &LedgerView,
    area: Rect,
    theme: &Theme,
    ui: &mut UiState,
) {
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
    // The cursor is valid only against this frame's points: a session
    // switch replaces the list, and clamping happens on reload — but a
    // defensive clamp here costs nothing and a panic costs a terminal.
    let cursor = ui
        .cursor()
        .filter(|index| *index < view.points.len())
        .filter(|_| !view.points.is_empty());
    // A range whose ends outlived its points (session switch mid-render
    // cannot happen — reload clamps — but live growth reorders nothing, so
    // this is belt-and-braces, not a second code path).
    let range = ui
        .range()
        .filter(|(lo, hi)| *hi < view.points.len() && *lo <= *hi)
        .filter(|_| !view.points.is_empty());
    render_cpu_chart(
        frame,
        charts[0],
        &ChartRender {
            view,
            max_x,
            is_focused,
            annotation: &annotation,
            cursor,
            range,
            theme,
        },
    );
    render_rss_chart(
        frame,
        charts[1],
        &ChartRender {
            view,
            max_x,
            is_focused,
            annotation: &annotation,
            cursor,
            range,
            theme,
        },
    );
    // Chart regions shadow the panel region pushed earlier, so a click on a
    // chart positions the cursor instead of merely focusing. Geometry rides
    // along for the column-to-index map.
    ui.hits_mut().push(charts[0], Target::TimelineChart(0));
    ui.hits_mut().push(charts[1], Target::TimelineChart(1));
    ui.set_timeline_geometry(Some(TimelineGeometry {
        charts: [charts[0], charts[1]],
        points: view.points.len(),
    }));
}

/// Title note for a chart: the range summary while a selection is active,
/// else the cursor readout. One at a time — cursor position and range
/// statistics share a title, and two notes would crowd out the chart name
/// on narrow terminals.
///
/// Range statistics are display means over the loaded points, not analysis
/// results: cross-run evidence ranges belong to `ryuk-analysis`, and this
/// says what the viewer is looking at, not what it concluded.
fn title_note(
    view: &LedgerView,
    cursor: Option<usize>,
    range: Option<(usize, usize)>,
    cpu: bool,
) -> String {
    if let Some((lo, hi)) = range {
        let count = hi - lo + 1;
        let (start, end) = (
            view.points
                .get(lo)
                .map(|point| point.elapsed_nanos / 1_000_000_000),
            view.points
                .get(hi)
                .map(|point| point.elapsed_nanos / 1_000_000_000),
        );
        let (Some(start), Some(end)) = (start, end) else {
            return String::new();
        };
        let mean = if cpu {
            let values: Vec<f64> = view.points[lo..=hi]
                .iter()
                .filter_map(|point| point.cpu_percent)
                .collect();
            if values.is_empty() {
                "—".to_string()
            } else {
                format!("{:.1}%", values.iter().sum::<f64>() / values.len() as f64)
            }
        } else {
            let values: Vec<u64> = view.points[lo..=hi]
                .iter()
                .filter_map(|point| point.rss_bytes)
                .collect();
            if values.is_empty() {
                "—".to_string()
            } else {
                let mean_bytes = values.iter().sum::<u64>() as f64 / values.len() as f64;
                format!("{:.0} MiB", mean_bytes / BYTES_PER_MIB as f64)
            }
        };
        return format!(
            "· {}→{} · {count} pts · mean {mean}",
            format_seconds(start),
            format_seconds(end)
        );
    }
    cursor_readout(view, cursor, cpu)
}

/// Cursor readout for a chart title: offset plus the observed value at
/// that index. Absence renders as absence (`—`), never as zero — a cursor
/// on a gap must not read as an idle measurement.
fn cursor_readout(view: &LedgerView, cursor: Option<usize>, cpu: bool) -> String {
    let Some(index) = cursor else {
        return String::new();
    };
    let Some(point) = view.points.get(index) else {
        return String::new();
    };
    let offset = format_seconds(point.elapsed_nanos / 1_000_000_000);
    let value = if cpu {
        point
            .cpu_percent
            .map(|value| format!("{value:.1}%"))
            .unwrap_or_else(|| "—".to_string())
    } else {
        point
            .rss_bytes
            .map(|bytes| format!("{:.0} MiB", mib(bytes)))
            .unwrap_or_else(|| "—".to_string())
    };
    format!("· @{offset} {value}")
}

/// Shared inputs for one chart panel. Bundled because the two panels
/// take the same eight arguments, and eight is one more than the linter
/// allows a function to name.
#[derive(Clone, Copy)]
struct ChartRender<'a> {
    view: &'a LedgerView,
    max_x: f64,
    is_focused: bool,
    annotation: &'a str,
    cursor: Option<usize>,
    range: Option<(usize, usize)>,
    theme: &'a Theme,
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

fn render_cpu_chart(frame: &mut Frame<'_>, area: Rect, ctx: &ChartRender<'_>) {
    let ChartRender {
        view,
        max_x,
        is_focused,
        annotation,
        cursor,
        range,
        theme,
    } = *ctx;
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

    // The cursor line spans the full y range at exactly one observed
    // index — a position marker, never an interpolated value. Declared
    // beside the datasets because both borrow it.
    let cursor_line: Vec<(f64, f64)> = cursor
        .map(|index| vec![(index as f64, 0.0), (index as f64, 100.0)])
        .unwrap_or_default();
    let mut datasets = vec![
        Dataset::default()
            .name("CPU %")
            .marker(Marker::Braille)
            .graph_type(GraphType::Line)
            .style(theme.value(theme.cpu()))
            .data(&points),
    ];
    if !cursor_line.is_empty() {
        datasets.push(
            Dataset::default()
                .marker(Marker::Braille)
                .graph_type(GraphType::Line)
                .style(theme.value(theme.accent()))
                .data(&cursor_line),
        );
    }
    // The selection's bounds mark the range's far ends in a quieter
    // style. Each bound coincident with the cursor is skipped: two lines
    // on one column would read as a single thicker claim.
    let mut anchor_line: Vec<(f64, f64)> = Vec::new();
    if let Some((lo, hi)) = range {
        for bound in [lo, hi] {
            if Some(bound) != cursor {
                anchor_line.push((bound as f64, 0.0));
                anchor_line.push((bound as f64, 100.0));
            }
        }
    }
    if !anchor_line.is_empty() {
        datasets.push(
            Dataset::default()
                .marker(Marker::Braille)
                .graph_type(GraphType::Line)
                .style(theme.muted_style())
                .data(&anchor_line),
        );
    }

    let chart = Chart::new(datasets)
        .block(theme.panel(
            theme.heading(
                &format!(
                    " CPU Dynamics (%){annotation}{} ",
                    title_note(view, cursor, range, true)
                ),
                theme.cpu(),
            ),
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

fn render_rss_chart(frame: &mut Frame<'_>, area: Rect, ctx: &ChartRender<'_>) {
    let ChartRender {
        view,
        max_x,
        is_focused,
        annotation,
        cursor,
        range,
        theme,
    } = *ctx;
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

    let cursor_line: Vec<(f64, f64)> = cursor
        .map(|index| vec![(index as f64, 0.0), (index as f64, max_rss)])
        .unwrap_or_default();
    let mut datasets = vec![
        Dataset::default()
            .name("RSS (MiB)")
            .marker(Marker::Braille)
            .graph_type(GraphType::Line)
            .style(theme.value(theme.memory()))
            .data(&points),
    ];
    if !cursor_line.is_empty() {
        datasets.push(
            Dataset::default()
                .marker(Marker::Braille)
                .graph_type(GraphType::Line)
                .style(theme.value(theme.accent()))
                .data(&cursor_line),
        );
    }
    let mut anchor_line: Vec<(f64, f64)> = Vec::new();
    if let Some((lo, hi)) = range {
        for bound in [lo, hi] {
            if Some(bound) != cursor {
                anchor_line.push((bound as f64, 0.0));
                anchor_line.push((bound as f64, max_rss));
            }
        }
    }
    if !anchor_line.is_empty() {
        datasets.push(
            Dataset::default()
                .marker(Marker::Braille)
                .graph_type(GraphType::Line)
                .style(theme.muted_style())
                .data(&anchor_line),
        );
    }

    let chart = Chart::new(datasets)
        .block(theme.panel(
            theme.heading(
                &format!(
                    " Memory Footprint (MiB){annotation}{} ",
                    title_note(view, cursor, range, false)
                ),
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
