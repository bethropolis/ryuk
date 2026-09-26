//! Process-handle liveness: `pidfd_open` + `poll` for exit notification.
//!
//! A pidfd pins the *process*, not the PID number: unlike `/proc/<pid>`
//! re-probing it cannot be fooled by kernel PID reuse. The session uses
//! it only as an early-wakeup hint — the next sample's `(pid,
//! start_time)` check stays the source of truth — so a missing pidfd
//! (old kernel, seccomp, grsecurity) degrades to the plain-deadline loop
//! instead of failing the run.
//!
//! `rustix` wrappers, so this module holds no `unsafe`: opening and
//! polling are memory-safe syscalls through and through.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, PidfdFlags, pidfd_open};

/// An open pidfd for one target process.
#[derive(Debug)]
pub struct PidFd {
    fd: OwnedFd,
}

impl AsFd for PidFd {
    /// The raw pidfd, for registration with an event multiplexer.
    ///
    /// Readable forever once the process exits, which is exactly the
    /// level-triggered edge an `epoll` set wants: the engine learns about
    /// the exit without polling.
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl PidFd {
    /// Open a pidfd for `pid` against the *current* occupant.
    ///
    /// Returns `None` — never an error — when the kernel lacks
    /// `pidfd_open`, the PID is already gone, or permission is denied.
    /// Callers treat `None` as "event-driven hints unavailable" and run
    /// the plain scheduling loop.
    pub fn open(pid: i32) -> Option<Self> {
        // Reject non-positive PIDs before `from_raw`: it returns `None`
        // for zero but debug-asserts on negatives, and this function is
        // total by contract (no callers, no tests, no panics).
        if pid <= 0 {
            return None;
        }
        // `from_raw` is `Some` for every positive value; `pidfd_open`
        // maps every kernel refusal (old kernel, dead PID, no
        // permission) to `None`.
        let pid = Pid::from_raw(pid)?;
        let fd = pidfd_open(pid, PidfdFlags::empty()).ok()?;
        Some(Self { fd })
    }

    /// Wait up to `timeout` for the pinned process to exit.
    ///
    /// Returns `true` when the process has exited (the fd is readable),
    /// `false` on timeout. A `poll` failure fails closed as `false` —
    /// the sampling loop's own liveness check still runs on schedule, so
    /// a missed hint only costs exit-detection latency, never correctness.
    pub fn poll_exit(&self, timeout: Duration) -> bool {
        // `Timespec` out of whole milliseconds: sub-millisecond precision
        // buys nothing for an exit hint, and whole units cannot overflow
        // the fields (clamped far below `i64::MAX` milliseconds).
        let millis = timeout.as_millis().min(i64::MAX as u128);
        let wait = Timespec {
            tv_sec: (millis / 1_000) as i64,
            tv_nsec: ((millis % 1_000) * 1_000_000) as i64,
        };
        let mut fds = [PollFd::new(&self.fd, PollFlags::IN)];
        let ready = poll(&mut fds, Some(&wait)).unwrap_or(0);
        ready > 0 && fds[0].revents().contains(PollFlags::IN)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Non-positive PIDs are rejected without a syscall.
    #[test]
    fn open_rejects_non_positive_pid() {
        assert!(PidFd::open(0).is_none());
        assert!(PidFd::open(-1).is_none());
    }

    /// Our own process is alive: opening succeeds where the kernel
    /// supports pidfds, and a short poll reports no exit. Kernels
    /// without `pidfd_open` (pre-5.3) return `None` instead of failing —
    /// the test passes either way, because absence is a supported state.
    #[test]
    fn own_process_is_not_exited() {
        let Some(pidfd) = PidFd::open(std::process::id() as i32) else {
            eprintln!("pidfd_open unavailable on this kernel; skipping");
            return;
        };
        assert!(
            !pidfd.poll_exit(Duration::from_millis(20)),
            "our own process must not read as exited"
        );
    }

    /// A child that already exited reads as exited: spawn `true`, reap
    /// it (so no zombie lingers), then the pidfd must be readable.
    #[test]
    fn exited_child_reads_as_exited() {
        let pidfd = {
            let mut child = std::process::Command::new("true")
                .spawn()
                .expect("spawn `true` fixture");
            let pid = child.id() as i32;
            let pidfd = PidFd::open(pid);
            let _ = child.wait();
            pidfd
        };
        let Some(pidfd) = pidfd else {
            eprintln!("pidfd_open unavailable on this kernel; skipping");
            return;
        };
        assert!(
            pidfd.poll_exit(Duration::from_secs(5)),
            "a reaped child must read as exited"
        );
    }
}
