//! Pure logic for ryuk: statistics, downsampling, and baseline math.
//!
//! Non-negotiable invariant (AGENT.md rule 1): this crate has zero I/O,
//! filesystem, or syscall dependencies. Data in, stats out. Time is
//! captured *outside* this crate and passed in as data.

pub mod identity;
pub mod live;
pub mod plan;
pub mod runref;
pub mod sample;
pub mod scheduler;
pub mod sink;
pub mod stats;
pub mod time;
