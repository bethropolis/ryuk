//! CLI-level integration tests: the compiled `ryuk` binary, end to end.
//!
//! One test binary, several modules: top-level `tests/*.rs` files each link
//! a separate executable, which is why this suite keeps a single `main.rs`
//! and shares fixtures through `common`.

use std::process::Command;
use std::time::Duration;

mod analysis;
mod common;

pub use common::seed_one_session;
mod control;
mod exit_codes;
mod metadata;
mod output;
mod run;
mod ux;
mod watch;
