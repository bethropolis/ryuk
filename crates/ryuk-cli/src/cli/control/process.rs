//! Shared process helpers for the control subcommands.

use std::time::Duration;

use rustix::process::{Pid, Signal, kill_process};
use signal_hook::consts::{SIGINT, SIGTERM};

use ryuk_runtime::CancellationToken;

use super::super::args::parse_duration;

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
pub(super) fn install_termination_handlers(cancellation: CancellationToken) -> std::io::Result<()> {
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

/// Render a duration for the `daemon` subprocess.
///
/// The child's `parse_duration` accepts `ms`, `s`, `m`, and `h`, but not the
/// human-facing `ui::fmt_duration` output (`5m 0s`, `2d 0h`, `1h` for a
/// one-hour-and-thirty-seconds span). Passing that output made the child
/// exit 1 with its stderr discarded while `attach` reported success.
pub(super) fn daemon_duration_arg(duration: Duration) -> String {
    format!("{}ms", duration.as_millis().min(u128::from(u64::MAX)))
}

pub(super) fn resolve_duration(
    requested: Option<&str>,
    settings: &crate::settings::Settings,
) -> Result<Option<Duration>, String> {
    requested
        .or(settings.duration.as_deref())
        .map(parse_duration)
        .transpose()
}

pub(super) fn send_term(observer_pid: i32) -> std::io::Result<()> {
    let pid = Pid::from_raw(observer_pid).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid observer pid")
    })?;
    Ok(kill_process(pid, Signal::TERM)?)
}
