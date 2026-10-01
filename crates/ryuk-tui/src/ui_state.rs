//! UI state: everything the viewer remembers that is not observed data.
//!
//! [`LedgerView`] stays data-only. `UiState` owns the interaction side:
//! hit regions for mouse input today, and later animation, overlays, and
//! viewport state. Render functions record regions; input maps them back to
//! the same [`Action`]s the keyboard produces, so no input is handled twice.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use ratatui::layout::{Position, Rect};

use crate::app::{ACTION_TABLE, Action};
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
    /// A footer hint or button bound to an existing action.
    Button(Action),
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
/// `1`–`4` switch views. Non-overview views hide the session navigator so
/// the evidence fills the screen; selection still works by keyboard, and the
/// palette lists every session for jumping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum View {
    #[default]
    Overview,
    Timeline,
    Scheduler,
    Evidence,
}

/// A modal layer. Only one at a time; overlays capture clicks by being
/// pushed last, and capture keys by routing input before the global map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    Help,
    Palette(PaletteState),
    /// Detach signals a real observer process, so the key that asks for it
    /// opens this instead of acting: pid and comm on screen first.
    ConfirmDetach {
        pid: i32,
        comm: String,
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
