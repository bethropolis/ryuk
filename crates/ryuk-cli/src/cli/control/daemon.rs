//! `ryuk daemon` — the hidden child that records a background observer.

use super::process::{install_termination_handlers, resolve_duration};
use super::*;

#[derive(Args, Debug)]
pub struct Daemon {
    pub target: TargetSpec,
    #[usage(long)]
    pub duration: Option<String>,
    #[usage(long)]
    pub store: String,
    /// Publish observations to a local socket while the observer runs.
    /// Overrides `live` from settings.
    #[usage(long, setting = "live")]
    pub live: Option<bool>,
    /// Capture profile. Passed through from `attach`.
    #[usage(long)]
    pub profile: Option<String>,
    /// Logical workload name. Passed through from `attach`.
    #[usage(long)]
    pub program: Option<String>,
    /// Version label. Passed through from `attach`.
    #[usage(long)]
    pub version: Option<String>,
    /// Free-form tags. Passed through from `attach`.
    #[usage(long)]
    pub tag: Vec<String>,
    /// User-chosen display name. Passed through from `attach`.
    #[usage(long)]
    pub name: Option<String>,
    /// Experiment/group membership. Passed through from `attach`.
    #[usage(long)]
    pub experiment: Option<String>,
}

impl<'a> RunWith<&'a crate::settings::Settings> for Daemon {
    type Output = std::process::ExitCode;

    fn run_with(self, settings: &'a crate::settings::Settings) -> Self::Output {
        run_daemon(self, settings)
    }
}

/// List the performance history: stored runs and sessions recording now.
///
/// Two sections because they answer different questions. RUNS is the
/// ledger — every run newest-first, each with a REF that pastes straight
/// into `report`, `diff`, or `annotate`. OBSERVERS is the control plane —
/// background observers that `detach` can stop.
///
/// Status words describe, never judge (AGENTS.md §24 overrides the
/// guide's checkmarks here): a memory increase is not a fault, so no run
/// is stamped good or bad. Roles like `known-good` travel as tags, shown
/// in TAGS, filterable with `--tag`.
fn run_daemon(args: Daemon, settings: &crate::settings::Settings) -> std::process::ExitCode {
    let duration = match resolve_duration(args.duration.as_deref(), settings) {
        Ok(duration) => duration,
        Err(message) => {
            eprintln!("ryuk: {message}");
            return std::process::ExitCode::from(EXIT_USAGE);
        }
    };
    let cancellation = CancellationToken::new();
    if let Err(error) = install_termination_handlers(cancellation.clone()) {
        eprintln!("ryuk: cannot install SIGTERM handler: {error}");
        return std::process::ExitCode::from(EXIT_RUN_FAILED);
    }
    let live_enabled = args.live.unwrap_or(settings.live);
    let mut settings = (*settings).clone();
    if let Some(profile) = args.profile.as_deref()
        && let Err(message) = apply_profile(&mut settings, profile, None)
    {
        eprintln!("ryuk: {message}");
        return std::process::ExitCode::from(EXIT_USAGE);
    }
    let result = run_attached(
        args.target.pid,
        duration,
        &args.store,
        &settings,
        Cancellation::with_token(cancellation),
        live_enabled,
        IdentityArgs {
            program: args.program,
            version: args.version,
            tag: args.tag,
            name: args.name,
            experiment: args.experiment,
            launcher: "daemon",
            argv0: None,
        },
    );
    let paths = StoragePaths::from_environment();
    let tracker_path = tracker_path(&paths, args.target.pid);
    let _ = remove_owned_tracker(
        &tracker_path,
        i32::try_from(std::process::id()).unwrap_or(i32::MAX),
    );
    result
}
