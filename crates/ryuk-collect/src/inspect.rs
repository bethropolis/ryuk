//! Process inspection: identity details and the thread-group scan.

use procfs::process::Process;

use crate::procfs_backend::{CollectError, map_proc_err};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessDetails {
    pub comm: String,
    pub cmdline: String,
    pub start_time: u64,
}

pub fn process_details(pid: i32) -> Result<ProcessDetails, CollectError> {
    let process = Process::new(pid).map_err(|error| map_proc_err(pid, error))?;
    let stat = process.stat().map_err(|error| map_proc_err(pid, error))?;
    let arguments = process
        .cmdline()
        .map_err(|error| map_proc_err(pid, error))?;
    let cmdline = if arguments.is_empty() {
        stat.comm.clone()
    } else {
        arguments.join(" ")
    };
    Ok(ProcessDetails {
        comm: stat.comm,
        cmdline,
        start_time: stat.starttime,
    })
}

/// The result of reading `/proc/<pid>/task`.
///
/// Whether the read was *complete* is part of the answer, and that is the
/// point. A scan that saw three of a target's nine threads is not a scan
/// that says "six threads died", and the eBPF tid filter must not be told
/// that: acting on a partial read silently disarms live threads, which
/// looks exactly like a target that stopped generating scheduler events.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TidScan {
    /// The tids actually seen.
    pub tids: Vec<u32>,
    /// Directory entries that could not be turned into a tid — an
    /// unreadable entry, or a name that is not a tid. Non-zero means the
    /// scan is partial.
    pub unreadable: usize,
    /// The task directory itself could not be opened: the target exited,
    /// or permissions changed. Distinct from "no threads", and from
    /// "partial".
    pub failed: bool,
}

impl TidScan {
    /// A scan whose result must not be treated as authoritative.
    pub fn is_partial(&self) -> bool {
        self.failed || self.unreadable > 0
    }
}

/// Read `pid`'s thread ids from `/proc/<pid>/task`.
///
/// The eBPF loader refreshes its in-kernel tid filter from this once per
/// tick: new threads become visible within one interval, dead ones stop
/// matching.
pub fn scan_task_tids(pid: i32) -> TidScan {
    let entries = match std::fs::read_dir(format!("/proc/{pid}/task")) {
        Ok(entries) => entries,
        Err(_) => {
            return TidScan {
                tids: Vec::new(),
                unreadable: 0,
                failed: true,
            };
        }
    };
    let mut scan = TidScan::default();
    // A read_dir iterator that itself errors mid-way is a partial read, not
    // the end of the list: `flatten()` would swallow that and quietly
    // shrink the result.
    for entry in entries {
        match entry {
            Ok(entry) => {
                let name = entry.file_name();
                let Some(text) = name.to_str() else {
                    scan.unreadable += 1;
                    continue;
                };
                match text.parse::<u32>() {
                    Ok(tid) => scan.tids.push(tid),
                    Err(_) => scan.unreadable += 1,
                }
            }
            Err(_) => scan.unreadable += 1,
        }
    }
    scan
}

/// Thread ids of `pid`'s thread group, from `/proc/<pid>/task`.
///
/// A thin wrapper for callers that only need the ids and do not reconcile
/// anything. The eBPF loader uses [`scan_task_tids`] instead, because it
/// needs to know whether the list is trustworthy.
pub fn task_tids(pid: i32) -> Vec<u32> {
    let scan = scan_task_tids(pid);
    if scan.is_partial() {
        return Vec::new();
    }
    scan.tids
}
