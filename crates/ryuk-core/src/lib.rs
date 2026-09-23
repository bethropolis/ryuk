//! Pure logic for ryuk: statistics, downsampling, and baseline math.
//!
//! Non-negotiable invariant (AGENT.md rule 1): this crate has zero I/O,
//! filesystem, or syscall dependencies. Data in, stats out.

pub mod sample;
pub mod stats;
