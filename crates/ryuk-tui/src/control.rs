use std::io;

use rustix::process::{Pid, Signal, kill_process};

use ryuk_storage::StoragePaths;

/// Asks the background observer tracking `target_pid` to stop.
///
/// The tracker file is the authority here: the observer PID is read from disk
/// rather than inferred from the session list, so a stale catalog entry can
/// never be used to signal an unrelated process.
pub fn detach(target_pid: i32) -> io::Result<()> {
    let paths = StoragePaths::from_environment();
    let tracker_path = paths.run_dir().join(format!("{target_pid}.pid"));
    let bytes = std::fs::read(tracker_path)?;
    let value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let observer_pid = value
        .get("observer_pid")
        .and_then(serde_json::Value::as_i64)
        .and_then(|pid| i32::try_from(pid).ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "tracker has no observer PID"))?;
    let pid = Pid::from_raw(observer_pid)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid observer PID"))?;
    kill_process(pid, Signal::TERM).map_err(io::Error::from)
}
