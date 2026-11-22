//! The ryuk CLI: root derives, subcommand dispatch, exit codes.

mod annotate;
mod args;
mod check;
mod config;
mod control;
mod diff;
mod doctor;
mod export;
mod note;
mod observe;
mod profile;
mod report;
mod run;
mod similar;
mod store;
mod store_cmd;
mod timeline;
mod trend;
#[cfg(feature = "tui")]
mod tui;
mod watch;

pub use annotate::Annotate;
pub(crate) use args::IdentityArgs;
pub use check::Check;
pub use config::Config;
pub use control::{Attach, Daemon, Detach, List};
pub use diff::Diff;
pub use doctor::Doctor;
pub use export::Export;
pub use note::Note;
pub use report::Report;
pub use run::Run;
pub use similar::Similar;
pub use store_cmd::Store;
pub use timeline::Timeline;
pub use trend::Trend;
#[cfg(feature = "tui")]
pub use tui::Tui;
pub use watch::Watch;

use crate::settings::Settings;
use usage::{Cli, Subcommands};

/// Exit codes, per the AGENT.md table. Established in Phase 1 —
/// including the codes later phases reach — so nothing renumbers later.
///
/// | code | meaning |
/// |---|---|
/// | 0 | run completed, nothing failed |
/// | 1 | usage error (bad flags, bad config, target not found at start) |
/// | 2 | run failed mid-way (unrecoverable collector error) |
/// | 3 | threshold exceeded by `ryuk check` |
///
/// There is deliberately no code 4: it was documented for a "baseline
/// regression" phase that never landed, and nothing ever returned it.
/// Keeping a documented code no command emits invites CI to depend on
/// a value that can never arrive.
pub const EXIT_OK: u8 = 0;
/// Usage error: bad flags or values, bad config, or the target process
/// not existing at start.
pub const EXIT_USAGE: u8 = 1;
/// The run started but could not finish (collector failure mid-run).
pub const EXIT_RUN_FAILED: u8 = 2;
/// A configured regression threshold was exceeded. Returned only by
/// `ryuk check`; a comparison that cannot be made is not a violation.
pub const EXIT_THRESHOLD: u8 = 3;

/// ryuk — a single-process, long-horizon system profiler.
///
/// Observe one process, keep the evidence, and compare runs later.
#[derive(Cli)]
#[usage(bin = "ryuk", version = "0.1.0", config = Settings, settings)]
pub struct Ryuk {
    /// Print informational logs to stderr.
    #[usage(short = 'v', long, global, count)]
    pub verbose: u8,

    /// Print errors only.
    #[usage(short = 'q', long, global, conflicts = "--verbose")]
    pub quiet: bool,

    /// Disable color even when stdout is a terminal.
    #[usage(long, global)]
    pub no_color: bool,

    /// The subcommand to run.
    #[usage(subcommand)]
    pub command: Commands,
}

/// Every ryuk subcommand. `watch` collects and persists; `report` reads
/// persisted history without attaching to a target.
#[derive(Subcommands)]
#[usage(run_with)]
pub enum Commands {
    /// Watch a process and report its resource usage over a duration.
    Watch(Watch),
    /// Attach a background observer to a process.
    Attach(Attach),
    /// Check a run against a baseline with thresholds, for automation.
    Check(Check),
    /// Show the resolved configuration and where each value came from.
    Config(Config),
    /// Probe procfs, scheduler, and storage capabilities on this machine.
    Doctor(Doctor),
    /// Launch a command under observation and keep the run as evidence.
    Run(Run),
    /// Run the internal background observer worker.
    #[usage(hide)]
    Daemon(Daemon),
    /// List stored runs and active observers.
    #[usage(visible_alias = "sessions")]
    List(List),
    /// Stop the Ryuk observer attached to a process.
    Detach(Detach),
    /// Report persisted history without observing a live process.
    Report(Report),
    /// Edit a run's names, tags, and experiment membership.
    Annotate(Annotate),
    /// Pin a note to a point or interval of a run.
    Note(Note),
    /// Compare two persisted sessions as measurements.
    Diff(Diff),
    /// Export a persisted session as raw JSON evidence.
    Export(Export),
    /// Manage persisted session files.
    Store(Store),
    /// Print a bounded historical timeline.
    Timeline(Timeline),
    Trend(Trend),
    Similar(Similar),
    /// Open the interactive ledger: stored history, and any session that is
    /// recording right now, streamed live.
    ///
    /// A running session has nothing in the store yet, so it is listed from
    /// its tracker and observed over its socket. When it finalizes, the
    /// view reloads from the store.
    ///
    #[cfg(feature = "tui")]
    Tui(Tui),
}
