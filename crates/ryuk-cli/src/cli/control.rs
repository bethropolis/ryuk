use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::process::{Pid, Signal, kill_process, test_kill_process};
use serde::{Deserialize, Serialize};
use signal_hook::consts::{SIGINT, SIGTERM};
use usage::{Args, RunWith};

use ryuk_collect::process_details;
use ryuk_runtime::{CancelSignal, CancellationToken};
use ryuk_storage::{StoragePaths, session_file};

use super::watch::{Cancellation, TargetSpec, parse_duration, run_attached};
use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_USAGE};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionTracker {
    pub target_pid: i32,
    pub observer_pid: i32,
    pub session_file: PathBuf,
    pub comm: String,
    pub started_at: u64,
    pub duration_secs: Option<u64>,
}

#[derive(Args, Debug)]
pub struct Attach {
    pub target: TargetSpec,
    #[usage(long)]
    pub duration: Option<String>,
    #[usage(long, short = 'f')]
    pub foreground: bool,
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
}

impl<'a> RunWith<&'a crate::settings::Settings> for Daemon {
    type Output = std::process::ExitCode;

    fn run_with(self, settings: &'a crate::settings::Settings) -> Self::Output {
        run_daemon(self, settings)
    }
}

#[derive(Args, Debug)]
pub struct List;

impl<'a> RunWith<&'a crate::settings::Settings> for List {
    type Output = std::process::ExitCode;

    fn run_with(self, _settings: &'a crate::settings::Settings) -> Self::Output {
        run_list()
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
    let started_at = unix_secs_now();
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
            settings,
            Cancellation::none(),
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
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(duration) = duration {
        command.arg("--duration").arg(format_duration(duration));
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
    };
    if let Err(error) = write_tracker(&paths, &tracker) {
        let _ = child.kill();
        let _ = child.wait();
        eprintln!("ryuk: cannot write observer tracker: {error}");
        return std::process::ExitCode::from(EXIT_RUN_FAILED);
    }
    println!(
        "Ryuk bound to PID {} ({}) in background [Observer PID: {}]",
        args.target.pid, details.comm, observer_pid
    );
    println!("Session: {}", session_path.display());
    match duration {
        Some(duration) => println!(
            "Duration: {} (retires automatically)",
            format_duration(duration)
        ),
        None => println!("Duration: indefinite"),
    }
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
    // One cancellation endpoint, two holders: the session's engine waits on
    // it, and the signal handler writes to it. The handler does one
    // `write(2)` and nothing else — no lock, no allocation — so it is
    // async-signal-safe, and a `SIGTERM` unblocks a session parked in
    // `epoll_wait` immediately instead of at its next tick.
    let signal = match CancelSignal::new() {
        Ok(signal) => signal,
        Err(error) => {
            eprintln!("ryuk: cannot create cancellation endpoint: {error}");
            return std::process::ExitCode::from(EXIT_RUN_FAILED);
        }
    };
    if let Err(error) = install_termination_handlers(signal.clone()) {
        eprintln!("ryuk: cannot install SIGTERM handler: {error}");
        return std::process::ExitCode::from(EXIT_RUN_FAILED);
    }
    let result = run_attached(
        args.target.pid,
        duration,
        &args.store,
        settings,
        Cancellation::with_signal(cancellation, signal),
    );
    let paths = StoragePaths::from_environment();
    let tracker_path = tracker_path(&paths, args.target.pid);
    let _ = remove_owned_tracker(
        &tracker_path,
        i32::try_from(std::process::id()).unwrap_or(i32::MAX),
    );
    result
}

/// Route `SIGTERM`/`SIGINT` into `signal`.
///
/// The handler thread spends its life parked in the kernel waiting for a
/// signal, so it costs no CPU between signals — the one thing an idle
/// observer must not spend.
///
/// The direct alternative, `signal_hook::low_level::register`, is an
/// `unsafe fn`, and this workspace forbids `unsafe` outright
/// (`[workspace.lints.rust] unsafe_code = "forbid"`). Trading one parked
/// thread for staying inside that rule is the right way round: the rule
/// exists so the low-level syscall layer stays reviewable, and a profiler
/// that cannot compile is a profiler that cannot ship.
fn install_termination_handlers(signal: CancelSignal) -> std::io::Result<()> {
    let mut signals = signal_hook::iterator::Signals::new([SIGTERM, SIGINT])?;
    std::thread::Builder::new()
        .name("ryuk-signals".to_string())
        .spawn(move || {
            for received in signals.forever() {
                tracing::debug!(signal = received, "termination signal received");
                signal.wake();
            }
        })
        .map(|_| ())
}

fn run_list() -> std::process::ExitCode {
    let paths = StoragePaths::from_environment();
    let entries = match std::fs::read_dir(paths.run_dir()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            println!("No active Ryuk observers.");
            return std::process::ExitCode::from(EXIT_OK);
        }
        Err(error) => {
            eprintln!("ryuk: cannot read observer directory: {error}");
            return std::process::ExitCode::from(EXIT_RUN_FAILED);
        }
    };
    println!(
        "TARGET PID   COMM              OBSERVER PID   STARTED        DURATION   SESSION STORE"
    );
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
        println!(
            "{:<11} {:<17} {:<14} {:<14} {:<10} {}",
            tracker.target_pid,
            tracker.comm,
            tracker.observer_pid,
            elapsed_label(tracker.started_at),
            tracker
                .duration_secs
                .map_or_else(|| "indef".to_string(), |seconds| format!("{seconds}s")),
            tracker
                .session_file
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("unknown")
        );
    }
    std::process::ExitCode::from(EXIT_OK)
}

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
            println!("Ryuk was already detached from PID {target_pid}.");
            return std::process::ExitCode::from(EXIT_OK);
        }
        eprintln!(
            "ryuk: cannot stop observer {}: {error}",
            tracker.observer_pid
        );
        return std::process::ExitCode::from(EXIT_RUN_FAILED);
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while path.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    if path.exists() {
        eprintln!("ryuk: observer did not finalize within two seconds");
        return std::process::ExitCode::from(EXIT_RUN_FAILED);
    }
    println!("Detached Ryuk from PID {target_pid}. Session finalized.");
    std::process::ExitCode::from(EXIT_OK)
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

fn format_duration(duration: Duration) -> String {
    if duration.subsec_nanos() == 0 {
        format!("{}s", duration.as_secs())
    } else {
        format!("{}ms", duration.as_millis())
    }
}

fn unix_secs_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn tracker_path(paths: &StoragePaths, target_pid: i32) -> PathBuf {
    paths.run_dir().join(format!("{target_pid}.pid"))
}

fn write_tracker(paths: &StoragePaths, tracker: &SessionTracker) -> Result<(), String> {
    paths.ensure_run_dir().map_err(|error| error.to_string())?;
    let path = tracker_path(paths, tracker.target_pid);
    if path.exists() {
        return Err(format!("PID {} is already tracked", tracker.target_pid));
    }
    let temporary = path.with_extension(format!("tmp-{}", tracker.observer_pid));
    let bytes = serde_json::to_vec(tracker).map_err(|error| error.to_string())?;
    std::fs::write(&temporary, bytes).map_err(|error| error.to_string())?;
    std::fs::rename(&temporary, &path).map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        error.to_string()
    })
}

fn read_tracker(path: &Path) -> Result<SessionTracker, String> {
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    serde_json::from_slice(&bytes).map_err(|error| error.to_string())
}

fn remove_owned_tracker(path: &Path, observer_pid: i32) -> Result<(), String> {
    let tracker = read_tracker(path)?;
    if tracker.observer_pid != observer_pid {
        return Err("tracker belongs to another observer".to_string());
    }
    std::fs::remove_file(path).map_err(|error| error.to_string())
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

fn elapsed_label(started_at: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(started_at);
    let seconds = now.saturating_sub(started_at);
    if seconds < 60 {
        format!("{seconds}s ago")
    } else if seconds < 3_600 {
        format!("{}m ago", seconds / 60)
    } else {
        format!("{}h ago", seconds / 3_600)
    }
}
