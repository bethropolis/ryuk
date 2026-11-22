//! Redb store integration tests: one binary, modules by concern.
//!
//! Top-level `tests/*.rs` files each link a separate executable, so the
//! suite keeps one `main.rs` and shares fixtures through `common`.

mod boots;
mod catalog;
mod chunks;
mod common;
mod retention;
