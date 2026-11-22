//! The viewer's action vocabulary and its single binding table.
//!
//! The footer, help overlay, command palette, and key decoder all read
//! these definitions, so a binding cannot be documented in one place and
//! missing in another.

use crate::model::Focus;
use crate::ui_state::View;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Quit,
    FocusNext,
    FocusPanel(Focus),
    SelectPrevious,
    SelectNext,
    SelectSession(usize),
    Reload,
    Detach,
    ZoomIn,
    ZoomOut,
    CursorLeft,
    CursorRight,
    CursorStart,
    CursorEnd,
    RangeToggle,
    ViewportZoomIn,
    ViewportZoomOut,
    ViewportReset,
    RangeClear,
    NoteNext,
    NotePrev,
    NoteCreate,
    SetBaseline,
    CycleExperiment,
    DivergenceJump,
    SwitchView(View),
    ToggleMaximize,
    FocusAndMaximize(Focus),
    OpenPalette,
    OpenHelp,
}

/// One row of the single action table. The footer, the help overlay, and the
/// command palette all read this table, so a binding cannot be documented in
/// one place and missing in another.
pub struct ActionEntry {
    pub keys: &'static str,
    pub label: &'static str,
    /// Short footer text. The footer shows a subset (`footer`), with terse
    /// labels; help and the palette show the full rows.
    pub short: &'static str,
    pub action: Action,
    pub footer: bool,
}

pub const ACTION_TABLE: &[ActionEntry] = &[
    ActionEntry {
        keys: "Tab",
        label: "Focus next panel",
        short: "Focus",
        action: Action::FocusNext,
        footer: true,
    },
    ActionEntry {
        keys: "↑/↓ j/k",
        label: "Select session",
        short: "Select",
        action: Action::SelectNext,
        footer: true,
    },
    ActionEntry {
        keys: "1/2/3/4/5/6",
        label: "Overview / Timeline / Scheduler / Evidence / Compare / Trend views",
        short: "View",
        action: Action::SwitchView(View::Overview),
        footer: true,
    },
    ActionEntry {
        keys: "z/+/-",
        label: "Zoom in / out",
        short: "Zoom",
        action: Action::ZoomIn,
        footer: true,
    },
    ActionEntry {
        keys: "←/→ h/l",
        label: "Move investigation cursor",
        short: "Cursor",
        action: Action::CursorRight,
        footer: false,
    },
    ActionEntry {
        keys: "e",
        label: "Cycle experiment filter in the session list",
        short: "Experiment",
        action: Action::CycleExperiment,
        footer: false,
    },
    ActionEntry {
        keys: "v",
        label: "Pin/lift range anchor at cursor",
        short: "Range",
        action: Action::RangeToggle,
        footer: false,
    },
    ActionEntry {
        keys: "[/]",
        label: "Zoom viewport out / in",
        short: "View",
        action: Action::ViewportZoomIn,
        footer: false,
    },
    ActionEntry {
        keys: "n/N",
        label: "Jump to next / previous note",
        short: "Notes",
        action: Action::NoteNext,
        footer: false,
    },
    ActionEntry {
        keys: "a",
        label: "Pin a note at cursor or range",
        short: "Annotate",
        action: Action::NoteCreate,
        footer: false,
    },
    ActionEntry {
        keys: "b",
        label: "Set current run as baseline",
        short: "Baseline",
        action: Action::SetBaseline,
        footer: false,
    },
    ActionEntry {
        keys: "g",
        label: "Jump to next divergence region",
        short: "Diverge",
        action: Action::DivergenceJump,
        footer: false,
    },
    ActionEntry {
        keys: "f",
        label: "Maximize focused panel",
        short: "Max",
        action: Action::ToggleMaximize,
        footer: false,
    },
    ActionEntry {
        keys: "r",
        label: "Reload catalog",
        short: "Reload",
        action: Action::Reload,
        footer: true,
    },
    ActionEntry {
        keys: "d",
        label: "Detach observer (asks first)",
        short: "Detach",
        action: Action::Detach,
        footer: true,
    },
    ActionEntry {
        keys: ":",
        label: "Command palette",
        short: "Palette",
        action: Action::OpenPalette,
        footer: false,
    },
    ActionEntry {
        keys: "?",
        label: "Help",
        short: "Help",
        action: Action::OpenHelp,
        footer: true,
    },
    ActionEntry {
        keys: "q/Esc",
        label: "Quit",
        short: "Quit",
        action: Action::Quit,
        footer: true,
    },
];
