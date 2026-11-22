//! Views, modal overlays, and the command palette.

use crate::actions::{ACTION_TABLE, Action};
use crate::model::SessionListItem;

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
