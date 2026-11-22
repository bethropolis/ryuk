#![cfg(feature = "tui")]

//! A quiet, read-only view over persisted ryuk sessions.
//!
//! The crate is split by responsibility so the presentation layer never owns
//! data access and the event loop never draws:
//!
//! - [`model`] holds view state and session loading.
//! - [`app`] owns the terminal lifecycle and key mapping.
//! - [`ui`] renders panels and owns no state of its own.
//! - [`theme`] and [`format`] hold shared styling and value formatting.
//! - [`live`] consumes a running session's socket, since its store is
//!   locked and unreadable for the duration.
//! - [`control`] is the only place that signals a running observer.
//! - [`ui_state`] owns interaction state (hit regions today); [`model`]
//!   stays data-only.
//! - [`tween`] interpolates displayed numbers between real measurements;
//!   data never eases toward a point that does not exist yet.
//!
//! Test-only [`fixtures`] and [`snapshots`] build deterministic views and
//! frame dumps, so visual regressions are reviewable snapshot diffs.

mod actions;
mod app;
mod compare;
mod control;
mod error;
mod format;
mod input;
mod live;
mod model;
mod terminal;
mod theme;
mod trend;
mod tween;
mod ui;
mod ui_state;

#[cfg(test)]
mod fixtures;
#[cfg(test)]
mod snapshots;
#[cfg(test)]
mod tests;

pub use actions::{ACTION_TABLE, Action, ActionEntry};
pub use app::run_catalog;
pub use error::TuiError;
pub use live::{Drain, LiveClient, LiveSession, LiveState};
pub use model::{Focus, LedgerView, SessionListItem, load_ledger};
pub use theme::{LayoutMode, Theme, Tier, layout_mode};
pub use ui::render;
pub use ui_state::{HitMap, Overlay, Target, TimelineGeometry, UiState, View};
