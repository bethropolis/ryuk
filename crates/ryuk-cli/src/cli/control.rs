use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process, test_kill_process};
use signal_hook::consts::{SIGINT, SIGTERM};
use usage::{Args, RunWith};

use ryuk_collect::process_details;
use ryuk_runtime::CancellationToken;
use ryuk_storage::{
    SessionCatalog, StoragePaths, live_socket, read_tracker, remove_owned_tracker, session_file,
    tracker_path, write_tracker,
};

use super::watch::{Cancellation, TargetSpec, parse_duration, run_attached};
use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_USAGE, IdentityArgs};
use crate::ui;

// The tracker record itself lives in `ryuk-storage`, beside the run
// directory that holds it, because the TUI reads the same files to discover
// live sessions. Re-exported here so the CLI's own paths stay unchanged.
pub use ryuk_storage::SessionTracker;

#[derive(Args, Debug)]
pub struct Attach {
    pub target: TargetSpec,
    #[usage(long)]
    pub duration: Option<String>,
    #[usage(long, short = 'f')]
    pub foreground: bool,
    /// Publish observations to a local socket while the observer runs, so
    /// `ryuk tui` can watch it live. Overrides `live` from settings.
    #[usage(long, setting = "live")]
    pub live: Option<bool>,
    /// Capture profile: light, balanced, scheduler, evidence, forensic.
    #[usage(long)]
    pub profile: Option<String>,
    /// Logical workload name, e.g. `my-server`. Recorded as user-supplied.
    #[usage(long)]
    pub program: Option<String>,
    /// Version label, e.g. `v2.3.0`. Opaque and unparsed.
    #[usage(long)]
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
#[derive(Args, Debug)]
pub struct List {
    /// Only runs whose program name contains this text (case-insensitive).
    #[usage(long)]
    pub program: Option<String>,

    /// Only runs carrying this tag (normalized like tags are).
    #[usage(long)]
    pub tag: Option<String>,

    /// Only runs in this experiment (case-insensitive substring).
    #[usage(long)]
    pub experiment: Option<String>,

    /// How many runs to show, newest first. 0 means all.
    #[usage(long)]
    pub limit: Option<u64>,
}

impl<'a> RunWith<&'a crate::settings::Settings> for List {
    type Output = std::process::ExitCode;

    fn run_with(self, _settings: &'a crate::settings::Settings) -> Self::Output {
        run_list(self)
    }
}

#[derive(Args, Debug)]
pub struct Detach {
    pub target: TargetSpec,
}

impl<'a> RunWith<&'a crate::settings::Settings> for Detach {
    type Output = std::process::ExitCode;

    fn run_with(self, _settings: &'a crate::settings::Settings) -> Self::Output {
        run_detach(self.target.pid)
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
    let live_enabled = args.live.unwrap_or(settings.live);
    let mut settings = (*settings).clone();
    if let Some(profile) = args.profile.as_deref()
        && let Err(message) = super::watch::apply_profile(&mut settings, profile, None)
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
        command.arg("--version").arg(version);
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
        && let Err(message) = super::watch::apply_profile(&mut settings, profile, None)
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

/// Route `SIGTERM`/`SIGINT` into `cancellation`.
///
/// The handler thread spends its life parked in the kernel waiting for a
/// signal, so it costs no CPU between signals — the one thing an idle
/// observer must not spend.
///
/// `CancellationToken::cancel` is the whole handler body, and it does two
/// things on purpose: it sets the flag the degraded (sliced-sleep) path
/// reads, and it writes the eventfd the kernel wait is parked on. A
/// write-only endpoint here would have woken the fast path while leaving a
/// fallback that only knows how to poll completely deaf to `SIGTERM`.
///
/// The direct alternative, `signal_hook::low_level::register`, is an
/// `unsafe fn`, and this workspace forbids `unsafe` outright
/// (`[workspace.lints.rust] unsafe_code = "forbid"`). Trading one parked
/// thread for staying inside that rule is the right way round: the rule
/// exists so the low-level syscall layer stays reviewable, and a profiler
/// that cannot compile is a profiler that cannot ship. This is also not a
/// signal handler in the async-signal-safety sense — `Signals` delivers
/// signals to this thread through the kernel — so an ordinary method call
/// is perfectly safe here.
fn install_termination_handlers(cancellation: CancellationToken) -> std::io::Result<()> {
    let mut signals = signal_hook::iterator::Signals::new([SIGTERM, SIGINT])?;
    std::thread::Builder::new()
        .name("ryuk-signals".to_string())
        .spawn(move || {
            for received in signals.forever() {
                tracing::debug!(signal = received, "termination signal received");
                cancellation.cancel();
            }
        })
        .map(|_| ())
}

/// Runs shown when no `--limit` is given. The catalog behind the list is
/// bounded; the display is bounded too — `list` is a human glance, and
/// precise selection is what run references are for.
const DEFAULT_LIST_LIMIT: u64 = 30;

/// One ledger line, stored or live. Owned strings throughout: the rows
/// outlive both the catalog borrow and the tracker vec they are built from.
struct LedgerRow {
    run: String,
    version: String,
    tags: String,
    /// Lowercased experiment name, empty when the run belongs to none.
    /// Carried (not rendered) so the experiment filter reads the value,
    /// not the display.
    experiment: String,
    status: &'static str,
    started_at: u64,
    duration_secs: u64,
    reference: String,
}

fn run_list(args: List) -> std::process::ExitCode {
    let paths = StoragePaths::from_environment();
    let now = ui::unix_secs_now();
    let limit = args.limit.unwrap_or(DEFAULT_LIST_LIMIT);

    // Observers first: a dead observer's tracker is removed, exactly as
    // before — a stale file must not render as a live session.
    let mut observers = Vec::new();
    match std::fs::read_dir(paths.run_dir()) {
        Ok(entries) => {
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        eprintln!("ryuk: skipping tracker entry: {error}");
                        continue;
                    }
                };
                let path = entry.path();
                if path.extension().and_then(|extension| extension.to_str()) != Some("pid") {
                    continue;
                }
                let tracker = match read_tracker(&path) {
                    Ok(tracker) => tracker,
                    Err(error) => {
                        eprintln!(
                            "ryuk: removing malformed tracker {}: {error}",
                            path.display()
                        );
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                };
                if !observer_is_alive(tracker.observer_pid) {
                    let _ = std::fs::remove_file(&path);
                    continue;
                }
                observers.push(tracker);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            eprintln!("ryuk: cannot read observer directory: {error}");
            return std::process::ExitCode::from(EXIT_RUN_FAILED);
        }
    }

    // Stored history beside it. An unreadable catalog hides the ledger,
    // never the observers — one bad file must not blind the control plane.
    let catalog = match SessionCatalog::discover(paths.sessions_dir()) {
        Ok(catalog) => catalog,
        Err(error) => {
            eprintln!("ryuk: cannot discover session history: {error}");
            SessionCatalog::default()
        }
    };

    // One ledger, two sources, newest first: a recording session and its
    // future stored self sort by the same clock, so finishing a run moves
    // it within the list rather than to a different one.
    let mut rows: Vec<LedgerRow> = Vec::new();
    for session in catalog.sessions() {
        let meta = &session.meta;
        rows.push(LedgerRow {
            run: meta.label(),
            version: meta
                .identity
                .program_version
                .as_ref()
                .map(|version| version.value.trim().to_string())
                .filter(|version| !version.is_empty())
                .unwrap_or_else(|| "—".to_string()),
            tags: if meta.identity.tags.is_empty() {
                "—".to_string()
            } else {
                meta.identity.tags.display()
            },
            experiment: meta
                .identity
                .experiment
                .as_ref()
                .map(|experiment| experiment.value.to_lowercase())
                .unwrap_or_default(),
            status: "done",
            started_at: meta.wall_start_secs,
            duration_secs: meta.wall_end_secs.saturating_sub(meta.wall_start_secs),
            reference: format!("session:{}", meta.id),
        });
    }
    for tracker in &observers {
        // The tracker's identity preview names the run the way the stored
        // record will; a pre-identity tracker falls back to the process,
        // never to an invented name.
        let run = if tracker.identity.is_anonymous() {
            if tracker.comm.trim().is_empty() {
                format!("pid {}", tracker.target_pid)
            } else {
                tracker.comm.clone()
            }
        } else {
            tracker.identity.label()
        };
        rows.push(LedgerRow {
            run,
            version: tracker
                .identity
                .program_version
                .as_ref()
                .map(|version| version.value.trim().to_string())
                .filter(|version| !version.is_empty())
                .unwrap_or_else(|| "—".to_string()),
            tags: if tracker.identity.tags.is_empty() {
                "—".to_string()
            } else {
                tracker.identity.tags.display()
            },
            experiment: tracker
                .identity
                .experiment
                .as_ref()
                .map(|experiment| experiment.value.to_lowercase())
                .unwrap_or_default(),
            status: "live",
            started_at: tracker.started_at,
            duration_secs: now.saturating_sub(tracker.started_at),
            reference: format!("pid:{}", tracker.target_pid),
        });
    }
    rows.sort_by_key(|row| std::cmp::Reverse(row.started_at));

    // Filters select runs, never observers: the control plane below always
    // lists everything stoppable. Program and experiment match
    // case-insensitive substrings; tags match one normalized tag exactly.
    let program_filter = args.program.as_deref().map(|filter| filter.to_lowercase());
    let experiment_filter = args
        .experiment
        .as_deref()
        .map(|filter| filter.to_lowercase());
    let rows: Vec<LedgerRow> = rows
        .into_iter()
        .filter(|row| {
            program_filter
                .as_ref()
                .is_none_or(|filter| filter.is_empty() || row.run.to_lowercase().contains(filter))
        })
        .filter(|row| {
            args.tag.as_deref().is_none_or(|filter| {
                row.tags
                    .split(", ")
                    .any(|tag| tag.eq_ignore_ascii_case(filter.trim()))
            })
        })
        .filter(|row| {
            experiment_filter
                .as_ref()
                .is_none_or(|filter| filter.is_empty() || row.experiment.contains(filter))
        })
        .collect();

    let total = rows.len();
    let rows: Vec<LedgerRow> = if limit == 0 {
        rows
    } else {
        rows.into_iter().take(limit as usize).collect()
    };

    if rows.is_empty() && observers.is_empty() {
        println!("{}", ui::paint(ui::Style::Muted, "No recorded runs."));
        return std::process::ExitCode::from(EXIT_OK);
    }

    println!(
        "{}",
        ui::paint(
            ui::Style::Muted,
            &format!(
                "  RUNS ({total}{})",
                if limit != 0 && total > rows.len() {
                    format!(", showing {}", rows.len())
                } else {
                    String::new()
                }
            )
        )
    );
    println!(
        "{}",
        ui::paint(
            ui::Style::Muted,
            "  RUN                            VERSION      TAGS                 STATUS  STARTED    DURATION  REF"
        )
    );
    println!("  {}", ui::rule(100));
    for row in &rows {
        let status = if row.status == "live" {
            ui::paint(ui::Style::Good, "live  ").to_string()
        } else {
            ui::paint(ui::Style::Muted, "done  ").to_string()
        };
        println!(
            "  {:<30.30} {:<12.12} {:<20.20} {} {:<10} {:<9} {}",
            row.run,
            row.version,
            row.tags,
            status,
            ui::fmt_relative_from(row.started_at, now),
            ui::fmt_duration(std::time::Duration::from_secs(row.duration_secs)),
            ui::paint(ui::Style::Identity, &row.reference),
        );
    }
    if !catalog.issues().is_empty() {
        println!(
            "  {}",
            ui::paint(
                ui::Style::Caveat,
                &format!(
                    "{} catalog file(s) unreadable; the ledger above is incomplete",
                    catalog.issues().len()
                )
            )
        );
    }

    println!(
        "{}",
        ui::paint(
            ui::Style::Muted,
            &format!("  OBSERVERS ({})", observers.len())
        )
    );
    if observers.is_empty() {
        println!("  {}", ui::paint(ui::Style::Muted, "none"));
        return std::process::ExitCode::from(EXIT_OK);
    }
    println!(
        "{}",
        ui::paint(
            ui::Style::Muted,
            "  TARGET   COMM            OBSERVER   ATTACHED   DURATION   LIVE   LEDGER STORE"
        )
    );
    println!("  {}", ui::rule(92));
    for tracker in &observers {
        // "live" only when the socket is actually there: a tracker written
        // before the child bound it would otherwise claim a stream nobody
        // can connect to. The indicator is painted here rather than inside
        // `ui::live` so the plain labels share one code path.
        let live = match &tracker.live_socket {
            Some(socket) if socket.exists() => format!("{} live", ui::live()),
            Some(_) => ui::paint(ui::Style::Caveat, "◌ starting"),
            None => ui::paint(ui::Style::Muted, "off"),
        };
        println!(
            "{} {}  {:<15} {:<10} {:<10} {:<9} {:<10} {}",
            ui::paint(ui::Style::Muted, " "),
            ui::paint(ui::Style::Identity, &tracker.target_pid.to_string()),
            tracker.comm,
            tracker.observer_pid,
            ui::fmt_relative_from(tracker.started_at, ui::unix_secs_now()),
            tracker.duration_secs.map_or_else(
                || "indef".to_string(),
                |seconds| ui::fmt_duration(std::time::Duration::from_secs(seconds)),
            ),
            live,
            ui::paint(
                ui::Style::Muted,
                tracker
                    .session_file
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("unknown")
            )
        );
    }
    std::process::ExitCode::from(EXIT_OK)
}

/// How long `detach` waits for the observer to finalize before giving up.
///
/// Bounded so a wedged observer cannot hang the command. See the comment at
/// the call site for why this is not a tight value.
const FINALIZE_TIMEOUT: Duration = Duration::from_secs(10);

fn run_detach(target_pid: i32) -> std::process::ExitCode {
    let paths = StoragePaths::from_environment();
    let path = tracker_path(&paths, target_pid);
    let tracker = match read_tracker(&path) {
        Ok(tracker) => tracker,
        Err(error) => {
            eprintln!("ryuk: no active observer for PID {target_pid}: {error}");
            return std::process::ExitCode::from(EXIT_USAGE);
        }
    };
    if tracker.target_pid != target_pid {
        eprintln!("ryuk: tracker identity mismatch for PID {target_pid}");
        return std::process::ExitCode::from(EXIT_USAGE);
    }
    if let Err(error) = send_term(tracker.observer_pid) {
        if error.kind() == std::io::ErrorKind::NotFound {
            let _ = std::fs::remove_file(&path);
            println!(
                "{} Ryuk was already detached from PID {}.",
                ui::ok(),
                ui::paint(ui::Style::Identity, &target_pid.to_string())
            );
            return std::process::ExitCode::from(EXIT_OK);
        }
        eprintln!(
            "ryuk: cannot stop observer {}: {error}",
            tracker.observer_pid
        );
        return std::process::ExitCode::from(EXIT_RUN_FAILED);
    }
    // Wait for the observer to finalize, bounded so a wedged one cannot hang
    // the command forever.
    //
    // The bound is 10s, not the 2s this previously hard-coded. Measured
    // finalize latency on this machine is 130ms idle and 765ms with eight
    // spinners competing, so 2s was only ever a guess — and a guess that
    // turns a *successful* detach into exit 2 ("run failed") whenever the
    // machine is busier than the guess assumed. The detach did happen: the
    // signal was delivered. A slow flush is not a failure, and a bound tight
    // enough to trip under load reports it as one.
    let deadline = Instant::now() + FINALIZE_TIMEOUT;
    while path.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    if path.exists() {
        eprintln!(
            "ryuk: observer {} was signalled but has not finalized after {}s; \
             the session is still being written",
            tracker.observer_pid,
            FINALIZE_TIMEOUT.as_secs()
        );
        return std::process::ExitCode::from(EXIT_RUN_FAILED);
    }
    println!(
        "{} Detached Ryuk from PID {}. Session finalized.",
        ui::ok(),
        ui::paint(ui::Style::Identity, &target_pid.to_string())
    );
    std::process::ExitCode::from(EXIT_OK)
}

/// Render a duration for the `daemon` subprocess.
///
/// The child's `parse_duration` accepts `ms`, `s`, `m`, and `h`, but not the
/// human-facing `ui::fmt_duration` output (`5m 0s`, `2d 0h`, `1h` for a
/// one-hour-and-thirty-seconds span). Passing that output made the child
/// exit 1 with its stderr discarded while `attach` reported success.
fn daemon_duration_arg(duration: Duration) -> String {
    format!("{}ms", duration.as_millis().min(u128::from(u64::MAX)))
}

fn resolve_duration(
    requested: Option<&str>,
    settings: &crate::settings::Settings,
) -> Result<Option<Duration>, String> {
    requested
        .or(settings.duration.as_deref())
        .map(parse_duration)
        .transpose()
}

fn observer_is_alive(observer_pid: i32) -> bool {
    Pid::from_raw(observer_pid).is_some_and(|pid| test_kill_process(pid).is_ok())
}

fn send_term(observer_pid: i32) -> std::io::Result<()> {
    let pid = Pid::from_raw(observer_pid).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid observer pid")
    })?;
    Ok(kill_process(pid, Signal::TERM)?)
}

#[cfg(test)]
mod tests {
    use super::*;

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
