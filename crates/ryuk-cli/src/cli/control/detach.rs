//! `ryuk detach` — stop a background observer and wait for finalization.

use super::process::send_term;
use super::*;

#[derive(Args, Debug)]
pub struct Detach {
    /// PID of the observed process (not the observer's PID). See `ryuk list`.
    pub target: TargetSpec,
}

impl<'a> RunWith<&'a crate::settings::Settings> for Detach {
    type Output = std::process::ExitCode;

    fn run_with(self, _settings: &'a crate::settings::Settings) -> Self::Output {
        run_detach(self.target.pid)
    }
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
