use std::process::{Command, ExitCode};
use std::sync::{Arc, Mutex};

use ryuk_collect::process_details;
use ryuk_storage::{StoragePaths, session_file};
use usage::{Args, RunWith};

use super::args::{IdentityArgs, parse_duration};
use super::observe::{Cancellation, run_attached};
use super::profile::apply_profile;
use super::{EXIT_RUN_FAILED, EXIT_USAGE};
use crate::settings::Settings;
use crate::ui;

/// Launch a command under observation and keep the run as evidence.
///
/// `ryuk run` spawns the workload itself instead of attaching to an
/// already-running PID, then observes it with exactly the same sampling,
/// storage, and reporting machinery as `watch` and `attach` — there is
/// no second profiler implementation.
///
/// ```bash
/// ryuk run --program my-server --program-version v2.3.0 --tag release -- ./server --config prod.toml
/// ```
///
/// The run ends when the child exits or `--duration` elapses, whichever
/// comes first. Ending observation never kills the child: if the duration
/// elapses first, the child keeps running and the report says so. Ryuk's
/// own exit code reports the observation, not the child's status — the
/// child's exit status is printed, and regression gating is Stage I's
/// `ryuk check`, not this command.
#[derive(Args, Debug)]
pub struct Run {
    /// How long to observe, e.g. "10s", "5m". Unset: observe until the
    /// child exits. Overrides `duration` from settings for this run.
    #[usage(long)]
    pub duration: Option<String>,

    /// Milliseconds between samples, overriding `interval_ms` from
    /// settings for this run.
    #[usage(long, setting = "interval_ms")]
    pub interval_ms: Option<u64>,

    /// Persist chunked history to this redb file, overriding `store`
    /// from settings for this run. Unset (flag and setting both absent):
    /// a session file under the sessions directory, like `attach`.
    #[usage(long, setting = "store")]
    pub store: Option<String>,

    /// Publish observations to a local socket while the run proceeds, so
    /// `ryuk tui` can watch it live. Overrides `live` from settings.
    /// `--live` alone means true; `--live false` disables it.
    #[usage(long, setting = "live", default_missing = "true")]
    pub live: Option<bool>,

    /// Do not publish observations for this run, overriding `live` from
    /// settings. Equivalent to `--live false`.
    #[usage(long, conflicts = "--live")]
    pub no_live: bool,

    /// Capture profile: light, balanced, scheduler, evidence, forensic.
    #[usage(long)]
    pub profile: Option<String>,

    /// Logical workload name, e.g. `my-server`. Recorded as user-supplied;
    /// without it the program name falls back to the process name.
    #[usage(long)]
    pub program: Option<String>,

    /// Version label, e.g. `v2.3.0`. Opaque and unparsed — any string.
    #[usage(long = "program-version")]
    pub version: Option<String>,

    /// Free-form tags, e.g. `--tag release --tag cache-on`. Normalized to
    /// lowercase; duplicates collapse.
    #[usage(long)]
    pub tag: Vec<String>,

    /// User-chosen display name. Never overwritten by metadata changes.
    #[usage(long)]
    pub name: Option<String>,

    /// Experiment/group membership, by name. A reference, not a copy.
    #[usage(long)]
    pub experiment: Option<String>,

    /// The command to launch and observe, with its arguments. Everything
    /// after the first command word is handed to the child untouched, so
    /// `ryuk run ./server --port 8080` forwards `--port 8080`; an explicit
    /// `--` separator works too.
    #[usage(value_name = "COMMAND", double_dash = "automatic")]
    pub command: Vec<String>,
}

impl<'a> RunWith<&'a Settings> for Run {
    type Output = ExitCode;

    fn run_with(self, settings: &'a Settings) -> Self::Output {
        run(self, settings)
    }
}

fn run(args: Run, settings: &Settings) -> ExitCode {
    if args.command.is_empty() {
        eprintln!("ryuk: `run` needs a command to launch, e.g. `ryuk run -- ./server`");
        return ExitCode::from(EXIT_USAGE);
    }
    let duration = match args
        .duration
        .as_deref()
        .or(settings.duration.as_deref())
        .map(parse_duration)
        .transpose()
    {
        Ok(duration) => duration,
        Err(message) => {
            eprintln!("ryuk: {message}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let live_enabled = if args.no_live {
        false
    } else {
        args.live.unwrap_or(settings.live)
    };
    let mut settings = (*settings).clone();
    if let Some(profile) = args.profile.as_deref()
        && let Err(message) = apply_profile(&mut settings, profile, args.interval_ms)
    {
        eprintln!("ryuk: {message}");
        return ExitCode::from(EXIT_USAGE);
    }

    // The child inherits stdio, so an interactive workload behaves as if
    // launched directly; ryuk only watches. Spawn failure (no such
    // executable, permission) is a usage error: the target never existed.
    let mut child = match Command::new(&args.command[0])
        .args(&args.command[1..])
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            eprintln!("ryuk: cannot launch `{}`: {error}", args.command[0]);
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let pid = i32::try_from(child.id()).unwrap_or(i32::MAX);
    let details = match process_details(pid) {
        Ok(details) => details,
        // The child exited between spawn and inspection: there is no
        // evidence to keep, and a session record without a kernel identity
        // would be fabrication, so none is stored.
        Err(_) => match child.wait() {
            Ok(status) => {
                eprintln!(
                    "ryuk: child exited before observation began (status {status}); nothing observed, no session stored"
                );
                return ExitCode::from(EXIT_USAGE);
            }
            Err(error) => {
                eprintln!("ryuk: cannot inspect pid {pid}: {error}");
                return ExitCode::from(EXIT_USAGE);
            }
        },
    };

    // Unset store means the sessions directory, exactly like `attach`: a
    // `run` is kept as history by default, not observed ephemerally.
    let default_path;
    let store_path = match args.store.as_deref().or(settings.store.as_deref()) {
        Some(path) => path,
        None => {
            let paths = StoragePaths::from_environment();
            if let Err(error) = paths.ensure_sessions_dir() {
                eprintln!("ryuk: cannot create session directory: {error}");
                let _ = child.wait();
                return ExitCode::from(EXIT_USAGE);
            }
            // The filename helper takes a signed second count; the clock
            // cannot reach the negative half, so this only satisfies the
            // signature.
            let started_at = i64::try_from(ui::unix_secs_now()).unwrap_or(i64::MAX);
            default_path = session_file(
                &paths,
                started_at,
                pid,
                details.start_time,
                &details.comm,
                &details.cmdline,
            )
            .to_string_lossy()
            .into_owned();
            &default_path
        }
    };

    // Ryuk is the child's parent, so an exited child stays a zombie with
    // `/proc/<pid>` present until someone reaps it — and the sampler reads
    // a zombie as alive (frozen counters, no error). Without a reaper the
    // session would never notice the exit. One thread blocked in `wait()`
    // reaps promptly; the reaped PID's `/proc` vanishes and the existing
    // `NoSuchProcess → TargetExited` path ends the run. The thread holds
    // no observation state: it only records how the child died.
    let exit_slot: Arc<Mutex<Option<std::process::ExitStatus>>> = Arc::new(Mutex::new(None));
    let waiter = Arc::clone(&exit_slot);
    if let Err(error) = std::thread::Builder::new()
        .name("ryuk-child-reaper".to_string())
        .spawn(move || {
            if let Ok(status) = child.wait()
                && let Ok(mut slot) = waiter.lock()
            {
                *slot = Some(status);
            }
        })
    {
        eprintln!("ryuk: cannot reap child pid {pid}: {error}");
        return ExitCode::from(EXIT_RUN_FAILED);
    }

    let code = run_attached(
        pid,
        duration,
        store_path,
        &settings,
        Cancellation::none(),
        live_enabled,
        IdentityArgs {
            program: args.program,
            version: args.version,
            tag: args.tag,
            name: args.name,
            experiment: args.experiment,
            launcher: "run",
            argv0: Some(args.command[0].clone()),
        },
    );

    // The reaper owns the `Child` handle, so the exit status comes back
    // through the slot: `Some` means the child died (and was reaped, so
    // no zombie lingers), `None` means it is still running because the
    // duration elapsed first. Ending observation never kills: a live
    // child is left alone, and the report already said it was running.
    // (If ryuk itself exits here, the blocked reaper thread dies with
    // the process and the child reparents to init — normal Unix.)
    match exit_slot.lock().ok().and_then(|slot| *slot) {
        Some(status) => {
            eprintln!("ryuk: child exited with status {status}");
            code
        }
        None => {
            eprintln!(
                "ryuk: child (pid {pid}) still running; observation ended, process left alone"
            );
            code
        }
    }
}
