//! UI state: everything the viewer remembers that is not observed data.
//!
//! [`LedgerView`] stays data-only. `UiState` owns the interaction side:
//! hit regions for mouse input today, and later animation, overlays, and
//! viewport state. Render functions record regions; input maps them back to
//! the same [`Action`]s the keyboard produces, so no input is handled twice.

use ratatui::layout::{Position, Rect};

use crate::app::Action;
use crate::model::Focus;
use crate::theme::Theme;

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

/// Interaction state for one viewer.
#[derive(Debug)]
pub struct UiState {
    hits: HitMap,
    theme: Theme,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            hits: HitMap::default(),
            theme: Theme::detect(),
        }
    }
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
        }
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
}
