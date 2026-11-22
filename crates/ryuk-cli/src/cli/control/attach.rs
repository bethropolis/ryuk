//! `ryuk attach` — observe an existing process in the background.

use super::process::{daemon_duration_arg, resolve_duration};
use super::*;

/// Attach a background observer to a process.
///
/// The observer daemonizes and keeps recording until `--duration` elapses
/// or `ryuk detach <PID>` stops it. Use `--foreground` to keep it in this
/// terminal instead.
///
/// ```bash
/// ryuk attach 1234 --program my-server --tag nightly
/// ryuk attach 1234 --duration 1h --foreground
/// ```
#[derive(Args, Debug)]
pub struct Attach {
    /// PID of the process to observe.
    pub target: TargetSpec,

    /// Stop after this long, e.g. "30s", "5m", "1h30m". Unset: observe
    /// until the target exits or `ryuk detach` stops it.
    #[usage(long)]
    pub duration: Option<String>,

    /// Keep the observer in this terminal instead of daemonizing.
    #[usage(long, short = 'f')]
    pub foreground: bool,
    /// Publish observations to a local socket while the observer runs, so
    /// `ryuk tui` can watch it live. Overrides `live` from settings.
    /// `--live` alone means true; `--live false` disables it.
    #[usage(long, setting = "live", default_missing = "true")]
    pub live: Option<bool>,

    /// Do not publish observations for this observer, overriding `live`
    /// from settings. Equivalent to `--live false`.
    #[usage(long, conflicts = "--live")]
    pub no_live: bool,
    /// Capture profile: light, balanced, scheduler, evidence, forensic.
    #[usage(long)]
    pub profile: Option<String>,
    /// Logical workload name, e.g. `my-server`. Recorded as user-supplied.
    #[usage(long)]
    pub program: Option<String>,
    /// Version label, e.g. `v2.3.0`. Opaque and unparsed.
    #[usage(long = "program-version")]
    pub version: Option<String>,
    /// Free-form tags, e.g. `--tag release --tag cache-on`.
    #[usage(long)]
    pub tag: Vec<String>,
    /// User-chosen display name. Never overwritten by metadata changes.
    #[usage(long)]
    pub name: Option<String>,
    /// Experiment/group membership, by name.
    #[usage(long)]
    pub experiment: Option<String>,
}

impl<'a> RunWith<&'a crate::settings::Settings> for Attach {
    type Output = std::process::ExitCode;

    fn run_with(self, settings: &'a crate::settings::Settings) -> Self::Output {
        run_attach(self, settings)
    }
}

fn run_attach(args: Attach, settings: &crate::settings::Settings) -> std::process::ExitCode {
    let duration = match resolve_duration(args.duration.as_deref(), settings) {
        Ok(duration) => duration,
        Err(message) => {
            eprintln!("ryuk: {message}");
            return std::process::ExitCode::from(EXIT_USAGE);
        }
    };
    // The flag wins over the resolved setting, for this invocation only.
    let live_enabled = if args.no_live {
        false
    } else {
        args.live.unwrap_or(settings.live)
    };
    let mut settings = (*settings).clone();
    if let Some(profile) = args.profile.as_deref()
        && let Err(message) = apply_profile(&mut settings, profile, None)
    {
        eprintln!("ryuk: {message}");
        return std::process::ExitCode::from(EXIT_USAGE);
    }
    let details = match process_details(args.target.pid) {
        Ok(details) => details,
        Err(error) => {
            eprintln!("ryuk: cannot inspect pid {}: {error}", args.target.pid);
            return std::process::ExitCode::from(EXIT_USAGE);
        }
    };
    let paths = StoragePaths::from_environment();
    if let Err(error) = paths.ensure_sessions_dir() {
        eprintln!("ryuk: cannot create session directory: {error}");
        return std::process::ExitCode::from(EXIT_USAGE);
    }
    // The tracker's identity preview resolves the same steps the finalized
    // record will — process name, then discovery, then explicit flags — so
    // `list` names a running session the way `report` will name it stored.
    // Cloned because the daemon child below takes the originals as argv.
    let tracker_identity = {
        let mut identity = ryuk_core::identity::RunIdentity::from_comm(&details.comm);
        identity.apply_discovery(&ryuk_collect::discover_identity(None));
        IdentityArgs {
            program: args.program.clone(),
            version: args.version.clone(),
            tag: args.tag.clone(),
            name: args.name.clone(),
            experiment: args.experiment.clone(),
            launcher: "attach",
            argv0: None,
        }
        .apply(&mut identity);
        identity
    };
    // The filename helper takes a signed second count; the clock cannot
    // reach the negative half, so this only exists to satisfy the signature.
    let started_at = i64::try_from(ui::unix_secs_now()).unwrap_or(i64::MAX);
    let session_path = session_file(
        &paths,
        started_at,
        args.target.pid,
        details.start_time,
        &details.comm,
        &details.cmdline,
    );
    if args.foreground {
        return run_attached(
            args.target.pid,
            duration,
            session_path.to_string_lossy().as_ref(),
            &settings,
            Cancellation::none(),
            live_enabled,
            IdentityArgs {
                program: args.program,
                version: args.version,
                tag: args.tag,
                name: args.name,
                experiment: args.experiment,
                launcher: "attach",
                argv0: None,
            },
        );
    }

    let executable = match std::env::current_exe() {
        Ok(executable) => executable,
        Err(error) => {
            eprintln!("ryuk: cannot locate the current executable: {error}");
            return std::process::ExitCode::from(EXIT_RUN_FAILED);
        }
    };
    let mut command = Command::new(executable);
    command
        .arg("daemon")
        .arg(args.target.pid.to_string())
        .arg("--store")
        .arg(&session_path)
        // The resolved decision travels to the child rather than being
        // re-resolved there: a parent that was told `--live false` must not
        // spawn a child that re-reads the default and publishes anyway.
        .arg("--live")
        .arg(if live_enabled { "true" } else { "false" })
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(duration) = duration {
        command.arg("--duration").arg(daemon_duration_arg(duration));
    }
    // Identity travels to the child as explicit flags: the daemon writes
    // the session record, so it needs the same values the parent was told.
    if let Some(program) = args.program {
        command.arg("--program").arg(program);
    }
    if let Some(version) = args.version {
        command.arg("--program-version").arg(version);
    }
    for tag in args.tag {
        command.arg("--tag").arg(tag);
    }
    if let Some(name) = args.name {
        command.arg("--name").arg(name);
    }
    if let Some(experiment) = args.experiment {
        command.arg("--experiment").arg(experiment);
    }
    if let Some(profile) = args.profile {
        command.arg("--profile").arg(profile);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            eprintln!("ryuk: cannot start background observer: {error}");
            return std::process::ExitCode::from(EXIT_RUN_FAILED);
        }
    };
    let observer_pid = i32::try_from(child.id()).unwrap_or(i32::MAX);
    let tracker = SessionTracker {
        target_pid: args.target.pid,
        observer_pid,
        session_file: session_path.clone(),
        comm: details.comm.clone(),
        started_at: started_at as u64,
        duration_secs: duration.map(|duration| duration.as_secs()),
        // The path is derived from the target PID, so the parent can record
        // it before the child has bound anything. A viewer that cannot
        // connect concludes the session is not publishing, which is the
        // honest reading of a socket that is not there yet.
        live_socket: settings.live.then(|| live_socket(&paths, args.target.pid)),
        identity: tracker_identity,
    };
    if let Err(error) = write_tracker(&paths, &tracker) {
        let _ = child.kill();
        let _ = child.wait();
        eprintln!("ryuk: cannot write observer tracker: {error}");
        return std::process::ExitCode::from(EXIT_RUN_FAILED);
    }
    // Aligned as a block rather than three loose lines: these four facts
    // are read together, and a column makes the eye find them in one pass.
    println!(
        "{} Bound Ryuk to PID {} ({}) in background",
        ui::ok(),
        ui::paint(ui::Style::Identity, &args.target.pid.to_string()),
        ui::paint(ui::Style::Identity, &details.comm)
    );
    println!(
        "{}",
        ui::field(
            "Observer",
            8,
            &ui::paint(ui::Style::Identity, &observer_pid.to_string()),
            ui::Style::Identity
        )
    );
    println!(
        "{}",
        ui::field(
            "Duration",
            8,
            &match duration {
                Some(duration) => format!("{} (retires automatically)", ui::fmt_duration(duration)),
                None => "indefinite (runs until exit or detach)".to_string(),
            },
            ui::Style::Emphasis,
        )
    );
    // Shown relative to $HOME: the full path is 60+ characters of noise that
    // identifies nothing the reader did not already know.
    println!(
        "{}",
        ui::field(
            "Session",
            8,
            &ui::home_relative(&session_path),
            ui::Style::Muted
        )
    );
    std::process::ExitCode::from(EXIT_OK)
}
