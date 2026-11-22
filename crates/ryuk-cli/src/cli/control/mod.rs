//! Process control subcommands: attach, daemon, list, detach.
//!
//! Split by subcommand so the shared process helpers have one home and no
//! command has to reach through another's implementation.

mod attach;
mod daemon;
mod detach;
mod list;
mod process;

pub use attach::Attach;
pub use daemon::Daemon;
pub use detach::Detach;
pub use list::List;

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use usage::{Args, RunWith};

use ryuk_collect::process_details;
use ryuk_runtime::CancellationToken;
use ryuk_storage::{
    SessionCatalog, StoragePaths, live_socket, read_tracker, remove_owned_tracker, session_file,
    tracker_path, write_tracker,
};

use super::args::TargetSpec;
use super::observe::{Cancellation, run_attached};
use super::profile::apply_profile;
use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_USAGE, IdentityArgs};
use crate::ui;

// The tracker record itself lives in `ryuk-storage`, beside the run
// directory that holds it, because the TUI reads the same files to discover
// live sessions. Re-exported here so the CLI's own paths stay unchanged.
pub use ryuk_storage::SessionTracker;

#[cfg(test)]
mod tests {
    use super::process::daemon_duration_arg;
    use super::*;
    use crate::cli::args::parse_duration;

    #[test]
    fn daemon_duration_arg_survives_the_child_parser() {
        for (text, duration) in [
            ("900ms", Duration::from_millis(900)),
            ("5m", Duration::from_secs(300)),
            ("48h", Duration::from_secs(172_800)),
            ("1h0m30s", Duration::from_secs(3_630)),
        ] {
            // The left side is what the parent accepted from the user; the
            // right side must reach the child unchanged in meaning.
            assert_eq!(parse_duration(text).expect("valid user duration"), duration);
            let arg = daemon_duration_arg(duration);
            assert_eq!(
                parse_duration(&arg).expect("child must accept the forwarded duration"),
                duration,
                "forwarded {text} as {arg}"
            );
        }
    }
}
