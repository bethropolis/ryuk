//! UI state: everything the viewer remembers that is not observed data.
//!
//! [`LedgerView`] stays data-only. `UiState` owns the interaction side:
//! hit regions for mouse input today, and later animation, overlays, and
//! viewport state. Render functions record regions; input maps them back to
//! the same [`Action`]s the keyboard produces, so no input is handled twice.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use ratatui::layout::{Position, Rect};

use crate::actions::{ACTION_TABLE, Action};
use crate::model::{Focus, SessionListItem};
use crate::theme::Theme;
use crate::tween::Tween;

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

/// Which arrangement the workspace shows. Tab still cycles panel focus;
///
/// `1`–`6` switch views. Non-overview views hide the session navigator so
/// the evidence fills the screen; selection still works by keyboard, and the
/// palette lists every session for jumping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum View {
    #[default]
    Overview,
    Timeline,
    Scheduler,
    Evidence,
    Compare,
    Trend,
}

/// A modal layer. Only one at a time; overlays capture clicks by being
/// pushed last, and capture keys by routing input before the global map.
///
/// `PartialEq` without `Eq`: a note draft carries offsets, and floats do
/// not do total equality.
#[derive(Debug, Clone, PartialEq)]
pub enum Overlay {
    Help,
    Palette(PaletteState),
    /// Detach signals a real observer process, so the key that asks for it
    /// opens this instead of acting: pid and comm on screen first.
    ConfirmDetach {
        pid: i32,
        comm: String,
    },
    /// A note being composed. Offsets freeze when the draft opens — live
    /// growth moves indices, but seconds from the run start stay put.
    NoteDraft {
        text: String,
        start_secs: f64,
        end_secs: Option<f64>,
    },
}

/// Command-palette input state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PaletteState {
    pub query: String,
    pub selected: usize,
}

impl PaletteState {
    /// Substring filter over entries, in table order. Exact and
    /// dependency-free: at a dozen rows fuzzy ranking buys nothing over a
    /// plain match, and a match that cannot surprise is what a palette for
    /// destructive actions wants.
    pub fn filter(&self, entries: &[PaletteEntry]) -> Vec<usize> {
        let query = self.query.to_lowercase();
        entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                query.is_empty()
                    || entry.label.to_lowercase().contains(&query)
                    || entry.keys.to_lowercase().contains(&query)
            })
            .map(|(index, _)| index)
            .collect()
    }
}

/// One row the palette can run: an action, or a jump to a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteEntry {
    pub keys: &'static str,
    pub label: String,
    pub run: PaletteRun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteRun {
    Action(Action),
    Session(usize),
}

/// Every runnable palette row, built once and shared by the list on screen
/// and the runner on Enter: the two cannot disagree about what runs.
pub fn palette_rows(sessions: &[SessionListItem]) -> Vec<PaletteEntry> {
    let mut rows: Vec<PaletteEntry> = ACTION_TABLE
        .iter()
        .map(|entry| PaletteEntry {
            keys: entry.keys,
            label: entry.label.to_string(),
            run: PaletteRun::Action(entry.action),
        })
        .collect();
    for (index, session) in sessions.iter().enumerate() {
        rows.push(PaletteEntry {
            keys: "session",
            label: format!("{} (PID {})", session.meta.comm, session.meta.pid),
            run: PaletteRun::Session(index),
        });
    }
    rows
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
/// A transient notice. Toasts fade by age; they never stack, never block,
/// and never carry the only copy of a fact the ledger already shows.
#[derive(Debug, Clone)]
pub struct Toast {
    pub text: String,
    pub born: Instant,
}

const TOAST_LIFE: Duration = Duration::from_secs(3);

/// Interaction state for one viewer.
#[derive(Debug)]
pub struct UiState {
    hits: HitMap,
    theme: Theme,
    view: View,
    maximized: bool,
    overlay: Option<Overlay>,
    toasts: Vec<Toast>,
    last_click: Option<(Target, Instant)>,
    /// Motion kill-switch: `--no-motion` or a reduced-motion environment.
    /// Snapshots always render with motion off through [`UiState::still`].
    motion: bool,
    /// Displayed-number tweens by card key. The tweened value is always a
    /// real interpolation between two real measurements — and absence snaps
    /// immediately instead of gliding toward a number that was never measured.
    numbers: HashMap<&'static str, Tween>,
    /// Investigation cursor over the timeline points, as a point index.
    /// `None` until the user moves or clicks: no cursor, no readout, no
    /// line on the charts. Session switches keep the index (clamped), so
    /// returning to a run returns to its position.
    timeline_cursor: Option<usize>,
    /// Range anchor, as a point index. With a cursor it bounds the
    /// selected evidence (`anchor..=cursor` in either direction); alone
    /// it is invisible. Toggled by `v`, clamped like the cursor.
    timeline_anchor: Option<usize>,
    /// Chart geometry from the last render, for click-to-cursor mapping.
    timeline_geometry: Option<TimelineGeometry>,
    /// Visible window as run fractions. `None` is the whole run; fractions
    /// (not indices) so the window survives reloads and live growth.
    viewport: Option<(f64, f64)>,
    /// Experiment name the navigator is narrowed to. A view over the
    /// catalog, not a grouping that copies session data.
    experiment_filter: Option<String>,
    /// Thread whose evidence is highlighted in the scheduler panel.
    selected_thread: Option<i32>,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            hits: HitMap::default(),
            theme: Theme::detect(),
            view: View::Overview,
            maximized: false,
            overlay: None,
            toasts: Vec::new(),
            last_click: None,
            motion: motion_from_env(),
            numbers: HashMap::new(),
            timeline_cursor: None,
            timeline_anchor: None,
            timeline_geometry: None,
            viewport: None,
            experiment_filter: None,
            selected_thread: None,
        }
    }
}

/// Motion unless the environment asks otherwise. `NO_MOTION` follows the
/// community convention for reduced-motion requests; anything else would be
/// an invented standard. The CLI flag overrides this per run.
fn motion_from_env() -> bool {
    motion_unless(std::env::var("NO_MOTION").ok().as_deref())
}

fn motion_unless(no_motion: Option<&str>) -> bool {
    no_motion.map(|value| value.is_empty()).unwrap_or(true)
}

impl UiState {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub fn with_theme(theme: Theme) -> Self {
        Self {
            hits: HitMap::default(),
            theme,
            view: View::Overview,
            maximized: false,
            overlay: None,
            toasts: Vec::new(),
            last_click: None,
            motion: false,
            numbers: HashMap::new(),
            timeline_cursor: None,
            timeline_anchor: None,
            timeline_geometry: None,
            viewport: None,
            experiment_filter: None,
            selected_thread: None,
        }
    }

    /// Snapshots and motion-off runs share this: final states, no tweens,
    /// no pulse, no fade. A snapshot taken with motion on would be a clock
    /// reading, not a regression test.
    #[cfg(test)]
    pub fn still() -> Self {
        Self::with_theme(Theme::truecolor())
    }

    /// Start a frame: last frame's regions are stale the moment layout or
    /// selection changes.
    pub fn begin_frame(&mut self) {
        self.hits.clear();
    }

    pub fn hits(&self) -> &HitMap {
        &self.hits
    }

    pub fn hits_mut(&mut self) -> &mut HitMap {
        &mut self.hits
    }

    pub fn theme(&self) -> Theme {
        self.theme
    }

    /// The experiment name the navigator is narrowed to, when any.
    pub fn experiment_filter(&self) -> Option<&str> {
        self.experiment_filter.as_deref()
    }

    pub fn set_experiment_filter(&mut self, filter: Option<String>) {
        self.experiment_filter = filter;
    }

    pub fn selected_thread(&self) -> Option<i32> {
        self.selected_thread
    }

    pub fn select_thread(&mut self, tid: Option<i32>) {
        self.selected_thread = tid;
    }

    pub fn view(&self) -> View {
        self.view
    }

    pub fn set_view(&mut self, view: View) {
        self.view = view;
    }

    pub fn maximized(&self) -> bool {
        self.maximized
    }
    pub fn toggle_maximize(&mut self) {
        self.maximized = !self.maximized;
    }

    /// Investigation cursor, as a point index. `None` until placed.
    pub fn cursor(&self) -> Option<usize> {
        self.timeline_cursor
    }

    /// Place the cursor exactly. Out-of-range indices clamp — a session
    /// switch must not strand the cursor past the end of a shorter run.
    pub fn set_cursor(&mut self, index: Option<usize>, points: usize) {
        self.timeline_cursor = index.map(|index| index.min(points.saturating_sub(1)));
        if points == 0 {
            self.timeline_cursor = None;
        }
    }

    /// Step the cursor, clamping at both ends. From `None`, right starts
    /// at the first point and left at the last — the direction of travel
    /// decides the entry point.
    pub fn move_cursor(&mut self, delta: isize, points: usize) {
        if points == 0 {
            self.timeline_cursor = None;
            return;
        }
        let last = points - 1;
        self.timeline_cursor = Some(match self.timeline_cursor {
            Some(index) => (index as isize + delta).clamp(0, last as isize) as usize,
            None if delta >= 0 => 0,
            None => last,
        });
    }

    /// Keep the cursor inside a freshly loaded point list.
    pub fn clamp_cursor(&mut self, points: usize) {
        self.set_cursor(self.timeline_cursor, points);
        self.set_anchor(self.timeline_anchor, points);
    }

    /// Range anchor, as a point index. `None` means no selection.
    pub fn anchor(&self) -> Option<usize> {
        self.timeline_anchor
    }

    /// Place or clear the anchor. Like the cursor, out-of-range clamps
    /// and an empty point list clears.
    pub fn set_anchor(&mut self, index: Option<usize>, points: usize) {
        self.timeline_anchor = index.map(|index| index.min(points.saturating_sub(1)));
        if points == 0 {
            self.timeline_anchor = None;
        }
    }

    /// Toggle the selection: no anchor pins one at the cursor (placing
    /// the cursor first when it does not exist yet); an anchor lifts.
    pub fn toggle_anchor(&mut self, points: usize) {
        if self.timeline_anchor.is_some() {
            self.timeline_anchor = None;
            return;
        }
        if self.timeline_cursor.is_none() {
            self.set_cursor(Some(0), points);
        }
        self.timeline_anchor = self.timeline_cursor;
        if points == 0 {
            self.timeline_anchor = None;
        }
    }

    /// The selected evidence, cursor and anchor in either direction,
    /// inclusive on both ends. `None` without a complete pair.
    pub fn range(&self) -> Option<(usize, usize)> {
        match (self.timeline_anchor, self.timeline_cursor) {
            (Some(anchor), Some(cursor)) => Some((anchor.min(cursor), anchor.max(cursor))),
            _ => None,
        }
    }

    /// Chart geometry from the last render, for click mapping.
    pub fn timeline_geometry(&self) -> Option<TimelineGeometry> {
        self.timeline_geometry
    }

    pub fn set_timeline_geometry(&mut self, geometry: Option<TimelineGeometry>) {
        self.timeline_geometry = geometry;
    }

    /// Visible window as run fractions, or `None` for the whole run.
    /// Fractions, not indices, so the window survives reloads, session
    /// switches, and live growth: a zoomed position is a place in the
    /// run's life, not a row number.
    pub fn viewport(&self) -> Option<(f64, f64)> {
        self.viewport
    }

    /// Indices of the visible window for a point list. `None` means draw
    /// everything; otherwise an inclusive start and an exclusive end,
    /// always at least two points wide.
    pub fn viewport_indices(&self, points: usize) -> Option<(usize, usize)> {
        let (lo, hi) = self.viewport?;
        if points < 2 {
            return None;
        }
        let last = points - 1;
        let start = (lo.clamp(0.0, 1.0) * last as f64).floor() as usize;
        let end = ((hi.clamp(0.0, 1.0) * last as f64).ceil() as usize + 1).min(points);
        if end <= start + 1 {
            return None;
        }
        Some((start, end))
    }

    /// Zoom the viewport around a fractional center. A factor above one
    /// narrows (zoom in), below one widens (zoom out). Widening back to
    /// the full run clears the viewport instead of keeping a 99% window
    /// that behaves identically but renders brackets everywhere.
    pub fn zoom_viewport(&mut self, center: Option<f64>, factor: f64, points: usize) {
        if points < 2 || !factor.is_finite() || factor <= 0.0 {
            return;
        }
        // A NaN center is not a position: ignore the gesture rather than
        // poisoning the window with uncomparable bounds.
        let center = match center.unwrap_or(0.5) {
            center if center.is_finite() => center.clamp(0.0, 1.0),
            _ => return,
        };
        let (lo, hi) = self.viewport.unwrap_or((0.0, 1.0));
        let half = (hi - lo) / 2.0 / factor;
        // Never narrower than two points, never outside the run.
        let min_half = 1.0 / (points - 1) as f64;
        let half = half.max(min_half);
        let mut lo = (center - half).max(0.0);
        let mut hi = (center + half).min(1.0);
        if hi - lo < min_half * 2.0 {
            if lo == 0.0 {
                hi = (min_half * 2.0).min(1.0);
            } else {
                lo = (1.0 - min_half * 2.0).max(0.0);
                hi = 1.0;
            }
        }
        if hi - lo >= 0.999 {
            self.viewport = None;
        } else {
            self.viewport = Some((lo, hi));
        }
    }

    /// Back to the whole run.
    pub fn clear_viewport(&mut self) {
        self.viewport = None;
    }

    pub fn overlay(&self) -> Option<&Overlay> {
        self.overlay.as_ref()
    }

    pub fn open_overlay(&mut self, overlay: Overlay) {
        self.overlay = Some(overlay);
    }

    pub fn close_overlay(&mut self) {
        self.overlay = None;
    }

    /// A second left-click on the same target within the double-click window
    /// is a maximize gesture; anything else is a fresh first click.
    pub fn double_clicked(&mut self, target: Target) -> bool {
        const DOUBLE_CLICK: Duration = Duration::from_millis(400);
        let now = Instant::now();
        let doubled = self.last_click.is_some_and(|(previous, at)| {
            previous == target && now.duration_since(at) < DOUBLE_CLICK
        });
        self.last_click = Some((target, now));
        doubled
    }

    pub fn toast(&mut self, text: impl Into<String>) {
        self.toasts.push(Toast {
            text: text.into(),
            born: Instant::now(),
        });
        // Toasts are notices, not a log: keep only the latest few so a
        // reconnect storm cannot grow viewer memory.
        if self.toasts.len() > 4 {
            self.toasts.remove(0);
        }
    }

    /// The newest toast still alive, if any.
    pub fn fresh_toast(&self) -> Option<&str> {
        self.toasts
            .last()
            .filter(|toast| toast.born.elapsed() < TOAST_LIFE)
            .map(|toast| toast.text.as_str())
    }

    /// Whether a fresh toast is in its fade-out second. Fading is style-only
    /// (bold to dim), so glyphs never move under the reader.
    pub fn toast_fading(&self) -> bool {
        self.toasts.last().is_some_and(|toast| {
            let age = toast.born.elapsed();
            age < TOAST_LIFE && age >= TOAST_LIFE - Duration::from_secs(1)
        })
    }

    pub fn motion(&self) -> bool {
        self.motion
    }

    pub fn set_motion(&mut self, motion: bool) {
        self.motion = motion;
    }

    /// How long the loop may sleep: fast only while something is actually
    /// moving (a fading toast, a live number tween). Everything else — pulse
    /// included — is sampled on the existing 50 ms wakeups, so motion never
    /// raises the idle frame rate on its own.
    pub fn poll_timeout(&self) -> Duration {
        let now = Instant::now();
        let moving = self.motion
            && (self.toast_fading() || self.numbers.values().any(|tween| tween.active_at(now)));
        if moving {
            Duration::from_millis(16)
        } else {
            Duration::from_millis(50)
        }
    }

    /// Glide a displayed number toward its new measurement over 150 ms of
    /// ease-out. `None` — absent data — snaps immediately and clears any
    /// tween: gliding toward a number that was never measured is the exact
    /// fabrication this viewer refuses everywhere else.
    pub fn tweened(&mut self, key: &'static str, value: Option<f64>) -> Option<f64> {
        let now = Instant::now();
        let Some(value) = value else {
            self.numbers.remove(key);
            return None;
        };
        if !self.motion {
            self.numbers.remove(key);
            return Some(value);
        }
        let shown = match self.numbers.get(key) {
            // Same measurement: keep gliding (or resting) toward it. The
            // epsilon is exact-equality's honest form — re-feeding an
            // unchanged value must not restart the tween every frame.
            Some(tween) if (tween.target() - value).abs() < f64::EPSILON => tween.value_at(now),
            Some(tween) => {
                let from = tween.value_at(now);
                self.numbers
                    .insert(key, Tween::new(from, value, Duration::from_millis(150)));
                from
            }
            None => {
                self.numbers
                    .insert(key, Tween::new(value, value, Duration::from_millis(150)));
                value
            }
        };
        Some(shown)
    }

    /// LIVE pulse phase, 0 or 1, flipping twice a second. Style-only: the
    /// dot stays a dot, its emphasis breathes.
    pub fn pulse_phase(&self) -> u8 {
        if !self.motion {
            return 0;
        }
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis())
            .unwrap_or(0);
        ((millis / 500) % 2) as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_regions_shadow_earlier_ones() {
        let mut hits = HitMap::default();
        let panel = Rect::new(0, 0, 30, 10);
        let row = Rect::new(1, 2, 28, 2);
        hits.push(panel, Target::Panel(Focus::Sessions));
        hits.push(row, Target::Session(3));
        assert_eq!(hits.at(2, 3), Some(Target::Session(3)));
        assert_eq!(hits.at(2, 5), Some(Target::Panel(Focus::Sessions)));
        assert_eq!(hits.at(29, 9), Some(Target::Panel(Focus::Sessions)));
        assert_eq!(hits.at(30, 0), None);
    }

    #[test]
    fn empty_regions_are_never_hit_testable() {
        let mut hits = HitMap::default();
        hits.push(Rect::new(5, 5, 0, 2), Target::Session(0));
        assert_eq!(hits.at(5, 5), None);
    }

    #[test]
    fn motion_env_disables_motion() {
        assert!(motion_unless(None));
        assert!(motion_unless(Some("")));
        assert!(!motion_unless(Some("1")));
    }

    #[test]
    fn still_viewers_poll_slow_and_hold_phase() {
        let mut ui = UiState::still();
        assert!(!ui.motion());
        assert_eq!(ui.poll_timeout(), Duration::from_millis(50));
        assert_eq!(ui.pulse_phase(), 0);
        ui.set_motion(true);
        assert!(ui.motion());
    }
}
