//! `ryuk doctor` — say what this machine can actually observe.

use std::process::ExitCode;

use usage::{Args, RunWith};

use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_USAGE};
use crate::settings::Settings;
use crate::ui;

#[derive(Args, Debug)]
/// Probe the collection surface this machine exposes.
///
/// Read-only: it checks procfs, PSS, `/proc/<pid>/io`, the scheduler
/// build and tracefs, the session directory, and observer trackers. It
/// does not load eBPF, create directories, or remove stale trackers.
///
/// ```bash
/// ryuk doctor
/// ryuk doctor --json
/// ```
pub struct Doctor {
    /// Machine-readable JSON.
    #[usage(long)]
    pub json: bool,
}

impl<'a> RunWith<&'a Settings> for Doctor {
    type Output = ExitCode;

    fn run_with(self, _settings: &'a Settings) -> Self::Output {
        run(self)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Ok,
    Caveat,
    Fail,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Caveat => "CAVEAT",
            Self::Fail => "FAIL",
        }
    }

    fn style(self) -> ui::Style {
        match self {
            Self::Ok => ui::Style::Good,
            Self::Caveat => ui::Style::Caveat,
            Self::Fail => ui::Style::Loss,
        }
    }
}

struct Check {
    name: &'static str,
    status: Status,
    detail: String,
}

fn check(name: &'static str, ok: bool, detail: impl Into<String>) -> Check {
    Check {
        name,
        status: if ok { Status::Ok } else { Status::Caveat },
        detail: detail.into(),
    }
}

fn run(args: Doctor) -> ExitCode {
    let pid = i32::try_from(std::process::id()).unwrap_or(i32::MAX);
    let mut checks = Vec::new();

    match ryuk_collect::process_details(pid) {
        Ok(details) => checks.push(check(
            "procfs",
            true,
            format!(
                "read pid {pid} ({}), start tick {}",
                details.comm, details.start_time
            ),
        )),
        Err(error) => checks.push(Check {
            name: "procfs",
            status: Status::Fail,
            detail: format!("cannot read /proc/{pid}: {error}"),
        }),
    }

    match std::fs::read_to_string("/proc/self/smaps_rollup") {
        Ok(text) if text.contains("Pss:") => {
            checks.push(check("pss", true, "smaps_rollup readable"));
        }
        Ok(_) => checks.push(check("pss", false, "smaps_rollup has no Pss line")),
        Err(error) => checks.push(check("pss", false, format!("smaps_rollup: {error}"))),
    }

    match std::fs::read_to_string("/proc/self/io") {
        Ok(_) => checks.push(check("io", true, "/proc/<pid>/io readable")),
        Err(error) => checks.push(check("io", false, format!("/proc/<pid>/io: {error}"))),
    }

    let scan = ryuk_collect::scan_task_tids(pid);
    checks.push(check(
        "threads",
        !scan.is_partial(),
        if scan.failed {
            "cannot read /proc/<pid>/task".to_string()
        } else if scan.unreadable > 0 {
            format!("partial scan: {} unreadable entries", scan.unreadable)
        } else {
            format!("{} thread(s) visible", scan.tids.len())
        },
    ));

    if cfg!(feature = "ebpf") {
        let euid = rustix::process::geteuid();
        let caps = capabilities();
        let privileged = euid == rustix::process::Uid::ROOT
            || caps.is_some_and(|caps| {
                caps & (1u64 << 39) != 0 // CAP_BPF
                    || caps & (1u64 << 38) != 0 // CAP_PERFMON
                    || caps & (1u64 << 21) != 0 // CAP_SYS_ADMIN
            });
        checks.push(check("scheduler build", true, "eBPF loader compiled"));
        checks.push(check(
            "scheduler privilege",
            privileged,
            if privileged {
                "root or CAP_BPF/CAP_PERFMON/CAP_SYS_ADMIN present".to_string()
            } else {
                "no CAP_BPF, CAP_PERFMON, or CAP_SYS_ADMIN; scheduler data will be absent"
                    .to_string()
            },
        ));
    } else {
        checks.push(check(
            "scheduler build",
            false,
            "not compiled; rebuild with --features ebpf for scheduler telemetry",
        ));
    }

    let abi = ryuk_collect::tracefs::check_tracepoint_abi();
    checks.push(Check {
        name: "tracefs",
        status: if abi.verified() {
            Status::Ok
        } else if abi.access == ryuk_collect::tracefs::TracefsAccess::Read {
            Status::Fail
        } else {
            Status::Caveat
        },
        detail: if abi.verified() {
            "scheduler tracepoint ABI verified".to_string()
        } else if abi.access == ryuk_collect::tracefs::TracefsAccess::Read {
            format!(
                "ABI mismatch or missing field: {} mismatch(es), {} missing",
                abi.mismatches.len(),
                abi.missing.len()
            )
        } else {
            format!("not verified: {}", abi.access)
        },
    });

    let paths = ryuk_storage::StoragePaths::from_environment();
    let sessions = paths.sessions_dir();
    checks.push(check(
        "sessions",
        sessions.is_dir(),
        if sessions.is_dir() {
            ui::home_relative(sessions).to_string()
        } else {
            format!(
                "{} does not exist yet; run and attach create it",
                ui::home_relative(sessions)
            )
        },
    ));

    let trackers = ryuk_storage::read_trackers(&paths);
    let alive = trackers
        .iter()
        .filter(|tracker| tracker.observer_alive())
        .count();
    let stale = trackers.len().saturating_sub(alive);
    checks.push(Check {
        name: "observers",
        status: if stale > 0 {
            Status::Caveat
        } else {
            Status::Ok
        },
        detail: if trackers.is_empty() {
            "no trackers".to_string()
        } else if stale > 0 {
            format!("{alive} active, {stale} stale tracker(s) (list removes them)")
        } else {
            format!("{alive} active")
        },
    });

    let failed = checks.iter().any(|check| check.status == Status::Fail);
    if args.json {
        let output = serde_json::json!({
            "format_version": 1,
            "checks": checks.iter().map(|check| serde_json::json!({
                "name": check.name,
                "status": check.status.label(),
                "detail": check.detail,
            })).collect::<Vec<_>>(),
        });
        match serde_json::to_string(&output) {
            Ok(json) => println!("{json}"),
            Err(error) => {
                eprintln!("ryuk: cannot serialize doctor: {error}");
                return ExitCode::from(EXIT_USAGE);
            }
        }
    } else {
        println!("{}", ui::paint(ui::Style::Emphasis, "RYUK DOCTOR"));
        println!("{}", ui::rule(78));
        for check in &checks {
            println!(
                "  {:<17} {:<7} {}",
                ui::paint(ui::Style::Muted, check.name),
                ui::paint(check.status.style(), check.status.label()),
                ui::paint(ui::Style::Muted, &check.detail)
            );
        }
        println!("{}", ui::rule(78));
        if failed {
            println!(
                "  {}",
                ui::paint(ui::Style::Loss, "collection is missing a required surface")
            );
        } else {
            println!(
                "  {} {}",
                ui::ok(),
                ui::paint(ui::Style::Good, "procfs observation is available")
            );
        }
    }
    ExitCode::from(if failed { EXIT_RUN_FAILED } else { EXIT_OK })
}

fn capabilities() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(value) = line.strip_prefix("CapEff:") {
            return u64::from_str_radix(value.trim(), 16).ok();
        }
    }
    None
}
