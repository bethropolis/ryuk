//! Shared overlay series for both charts: cursor, range bounds, note dots.
//!
//! CPU and memory differ only in their primary series and y-axis units.
//! Keeping the overlay math in one place is what stops the two charts from
//! drifting into subtly different cursor/range/note behaviour.

use ratatui::symbols::Marker;
use ratatui::widgets::{Dataset, GraphType};

use crate::model::LedgerView;
use crate::theme::Theme;

/// Overlay coordinates at a chart's own y ceiling.
pub(super) struct OverlayPoints {
    cursor: Vec<(f64, f64)>,
    anchors: Vec<(f64, f64)>,
    notes: Vec<(f64, f64)>,
}

/// Build the cursor line, range bounds, and note dots for one chart.
pub(super) fn overlays(
    view: &LedgerView,
    cursor: Option<usize>,
    range: Option<(usize, usize)>,
    y_max: f64,
) -> OverlayPoints {
    // A line at exactly one observed index — a position marker, never an
    // interpolated value.
    let cursor_line = cursor
        .map(|index| vec![(index as f64, 0.0), (index as f64, y_max)])
        .unwrap_or_default();
    // Each bound coincident with the cursor is skipped: two lines on one
    // column would read as a single thicker claim.
    let mut anchors = Vec::new();
    if let Some((lo, hi)) = range {
        for bound in [lo, hi] {
            if Some(bound) != cursor {
                anchors.push((bound as f64, 0.0));
                anchors.push((bound as f64, y_max));
            }
        }
    }
    // One dot per note end at the chart's top edge. Dots, not glyphs or
    // labels: the titles and evidence ledger carry the text.
    let notes = crate::model::note_point_indices(
        view.sessions
            .get(view.selected)
            .map(|session| session.meta.notes.as_slice())
            .unwrap_or_default(),
        &view.points,
    )
    .into_iter()
    .map(|index| (index as f64, y_max))
    .collect();
    OverlayPoints {
        cursor: cursor_line,
        anchors,
        notes,
    }
}

/// Append the overlay datasets, borrowing `points` for the chart's lifetime.
pub(super) fn push<'a>(datasets: &mut Vec<Dataset<'a>>, points: &'a OverlayPoints, theme: &Theme) {
    if !points.cursor.is_empty() {
        datasets.push(
            Dataset::default()
                .marker(Marker::Braille)
                .graph_type(GraphType::Line)
                .style(theme.value(theme.accent()))
                .data(&points.cursor),
        );
    }
    if !points.anchors.is_empty() {
        datasets.push(
            Dataset::default()
                .marker(Marker::Braille)
                .graph_type(GraphType::Line)
                .style(theme.muted_style())
                .data(&points.anchors),
        );
    }
    if !points.notes.is_empty() {
        datasets.push(
            Dataset::default()
                .marker(Marker::Braille)
                // Independent positions, not a line connecting unrelated
                // events along the chart's top edge.
                .graph_type(GraphType::Scatter)
                .style(theme.value(theme.white()))
                .data(&points.notes),
        );
    }
}
