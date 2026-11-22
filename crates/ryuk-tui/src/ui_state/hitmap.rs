//! Hit regions and the chart geometry that maps clicks to observations.

use ratatui::layout::{Position, Rect};

use crate::actions::Action;
use crate::model::Focus;

/// What a mouse click can land on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// A session row, by list index.
    Session(usize),
    /// A panel, focusing it.
    Panel(Focus),
    /// A timeline chart (0 = CPU, 1 = memory): a click positions the
    /// investigation cursor. The column maps to a point through the
    /// geometry the renderer recorded; the point selected is always an
    /// exact observed index, never an interpolation.
    TimelineChart(u8),
    /// The minimap strip: a click jumps the cursor to that fraction of
    /// the run. Same exact-index contract as the charts.
    Minimap,
    /// A footer hint or button bound to an existing action.
    Button(Action),
    /// A per-thread delay row in the scheduler panel, by thread id.
    Thread(i32),
}

/// Clickable regions recorded during one render pass.
///
/// Cleared at the start of every frame. Last pushed wins, so regions pushed
/// later (rows over their panel, overlays over everything) shadow what is
/// beneath them.
#[derive(Debug, Default)]
pub struct HitMap(Vec<(Rect, Target)>);

impl HitMap {
    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn push(&mut self, area: Rect, target: Target) {
        if area.width > 0 && area.height > 0 {
            self.0.push((area, target));
        }
    }

    pub fn at(&self, x: u16, y: u16) -> Option<Target> {
        let position = Position { x, y };
        self.0
            .iter()
            .rev()
            .find(|(area, _)| area.contains(position))
            .map(|(_, target)| *target)
    }
}

/// Where the timeline charts drew, and how many points they drew.
///
/// Recorded by the renderer, read by the click handler: a click column
/// maps proportionally onto point indices. Borders and axis labels make
/// the mapping approximate at the edges — which is fine, because the
/// *selection* is exact (an observed index) and the readout names it.
/// Keyboard stepping stays the precise path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimelineGeometry {
    pub charts: [Rect; 2],
    pub minimap: Rect,
    pub points: usize,
    /// The visible index window when zoomed (inclusive start, exclusive end).
    /// A chart click maps onto this, not onto the whole run — otherwise a
    /// zoomed click jumps the cursor off-screen (REVIEW §3.5).
    pub window: Option<(usize, usize)>,
}

impl TimelineGeometry {
    /// Click column to point index. `None` when there is nothing to point at.
    pub fn index_at(&self, chart: u8, column: u16) -> Option<usize> {
        if self.points == 0 {
            return None;
        }
        let area = self.charts.get(chart as usize)?;
        let (lo, last) = match self.window {
            // The stored window's end is exclusive; the last clickable
            // point is the one before it.
            Some((lo, hi)) => (lo, hi.saturating_sub(1).max(lo)),
            None => (0, self.points - 1),
        };
        self.column_to_index(area, column, lo, last)
    }

    /// Minimap click to point index: the whole strip is the whole run, so
    /// a click jumps the cursor there regardless of the chart's viewport.
    /// Same approximation contract as [`Self::index_at`].
    pub fn minimap_index_at(&self, column: u16) -> Option<usize> {
        if self.points == 0 || self.minimap.width <= 2 {
            return None;
        }
        self.column_to_index(&self.minimap, column, 0, self.points - 1)
    }

    fn column_to_index(&self, area: &Rect, column: u16, lo: usize, hi: usize) -> Option<usize> {
        if area.width <= 2 {
            return None;
        }
        let inside = column.saturating_sub(area.x.saturating_add(1)) as f64;
        let width = area.width.saturating_sub(2).max(1) as f64;
        let frac = (inside / width).clamp(0.0, 1.0);
        Some(lo + (frac * (hi.saturating_sub(lo)) as f64).round() as usize)
    }
}
