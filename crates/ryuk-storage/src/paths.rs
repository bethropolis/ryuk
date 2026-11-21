use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::chunk::fnv1a64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoragePaths {
    sessions_dir: PathBuf,
    run_dir: PathBuf,
    config_file: PathBuf,
}

impl StoragePaths {
    pub fn from_environment() -> Self {
        Self::from_values(
            std::env::var_os("XDG_DATA_HOME").as_deref(),
            std::env::var_os("XDG_STATE_HOME").as_deref(),
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )
    }

    pub fn from_values(
        data_home: Option<&OsStr>,
        state_home: Option<&OsStr>,
        config_home: Option<&OsStr>,
        home: Option<&OsStr>,
    ) -> Self {
        let home = home.map(PathBuf::from);
        let data = xdg_or_fallback(
            data_home,
            home.as_deref(),
            "sessions",
            ".local/share/ryuk/sessions",
        );
        let state = xdg_or_fallback(state_home, home.as_deref(), "run", ".local/state/ryuk/run");
        let config = xdg_or_fallback(
            config_home,
            home.as_deref(),
            "ryuk.toml",
            ".config/ryuk/ryuk.toml",
        );
        Self {
            sessions_dir: data,
            run_dir: state,
            config_file: config,
        }
    }

    pub fn sessions_dir(&self) -> &Path {
        &self.sessions_dir
    }

    /// Read history from an explicit directory instead of the XDG one.
    ///
    /// Used by `--store <file>`: the catalog scans that file's parent, not
    /// the ambient session directory.
    #[must_use]
    pub fn with_sessions_dir(mut self, dir: PathBuf) -> Self {
        self.sessions_dir = dir;
        self
    }

    pub fn run_dir(&self) -> &Path {
        &self.run_dir
    }

    pub fn config_file(&self) -> &Path {
        &self.config_file
    }

    pub fn ensure_sessions_dir(&self) -> std::io::Result<&Path> {
        std::fs::create_dir_all(&self.sessions_dir)?;
        Ok(&self.sessions_dir)
    }

    pub fn ensure_run_dir(&self) -> std::io::Result<&Path> {
        std::fs::create_dir_all(&self.run_dir)?;
        Ok(&self.run_dir)
    }
}

pub fn session_filename(
    wall_start_secs: i64,
    pid: i32,
    process_start_time: u64,
    comm: &str,
    cmdline: &str,
) -> String {
    let (year, month, day, hour, minute, second) = civil_from_unix(wall_start_secs);
    let identity = format!("{pid}:{process_start_time}:{comm}:{cmdline}");
    let hash = format!("{:08x}", fnv1a64(identity.as_bytes()) & 0xffff_ffff);
    format!("{year:04}{month:02}{day:02}_{hour:02}{minute:02}{second:02}_p{pid}_{hash}.redb")
}

pub fn session_file(
    paths: &StoragePaths,
    wall_start_secs: i64,
    pid: i32,
    process_start_time: u64,
    comm: &str,
    cmdline: &str,
) -> PathBuf {
    paths.sessions_dir().join(session_filename(
        wall_start_secs,
        pid,
        process_start_time,
        comm,
        cmdline,
    ))
}

/// The live socket a session for `target_pid` serves.
///
/// One socket per observed process, in the state directory next to the
/// tracker files: the socket is runtime state, and it must be gone when the
/// observer exits, so it does not belong in the sessions directory where
/// retention counts files.
///
/// The path is *derived*, never negotiated. A client that finds nothing
/// there concludes the session is not publishing, rather than waiting for a
/// handshake that a crashed observer will never send.
pub fn live_socket(paths: &StoragePaths, target_pid: i32) -> PathBuf {
    paths
        .run_dir()
        .join("live")
        .join(format!("{target_pid}.sock"))
}

fn xdg_or_fallback(
    value: Option<&OsStr>,
    home: Option<&Path>,
    xdg_tail: &str,
    home_suffix: &str,
) -> PathBuf {
    if let Some(value) = value {
        let path = PathBuf::from(value);
        if path.is_absolute() {
            return path.join("ryuk").join(xdg_tail);
        }
    }
    home.map_or_else(
        || PathBuf::from("/tmp/ryuk").join(xdg_tail),
        |home| home.join(home_suffix),
    )
}

fn civil_from_unix(seconds: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = seconds.div_euclid(86_400);
    let time = seconds.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    let hour = (time / 3_600) as u32;
    let minute = (time % 3_600 / 60) as u32;
    let second = (time % 60) as u32;
    (year, month as u32, day as u32, hour, minute, second)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn xdg_values_override_home_fallbacks() {
        let paths = StoragePaths::from_values(
            Some(OsString::from("/data").as_os_str()),
            Some(OsString::from("/state").as_os_str()),
            Some(OsString::from("/config").as_os_str()),
            Some(OsString::from("/home/bet").as_os_str()),
        );
        assert_eq!(paths.sessions_dir(), Path::new("/data/ryuk/sessions"));
        assert_eq!(paths.run_dir(), Path::new("/state/ryuk/run"));
        assert_eq!(paths.config_file(), Path::new("/config/ryuk/ryuk.toml"));
    }

    #[test]
    fn relative_xdg_values_are_ignored() {
        let paths = StoragePaths::from_values(
            Some(OsString::from("relative/data").as_os_str()),
            Some(OsString::from("relative/state").as_os_str()),
            Some(OsString::from("relative/config").as_os_str()),
            Some(OsString::from("/home/bet").as_os_str()),
        );
        assert_eq!(
            paths.sessions_dir(),
            Path::new("/home/bet/.local/share/ryuk/sessions")
        );
        assert_eq!(
            paths.run_dir(),
            Path::new("/home/bet/.local/state/ryuk/run")
        );
        assert_eq!(
            paths.config_file(),
            Path::new("/home/bet/.config/ryuk/ryuk.toml")
        );
    }

    #[test]
    fn missing_home_uses_tmp_fallback() {
        let paths = StoragePaths::from_values(None, None, None, None);
        assert_eq!(paths.sessions_dir(), Path::new("/tmp/ryuk/sessions"));
        assert_eq!(paths.run_dir(), Path::new("/tmp/ryuk/run"));
        assert_eq!(paths.config_file(), Path::new("/tmp/ryuk/ryuk.toml"));
    }

    /// The live socket is derived from the target PID, so any observer
    /// process can find it without a handshake.
    #[test]
    fn live_socket_is_derived_from_the_target_pid() {
        let paths = StoragePaths::from_values(
            Some(OsString::from("/state").as_os_str()),
            Some(OsString::from("/state").as_os_str()),
            Some(OsString::from("/config").as_os_str()),
            Some(OsString::from("/home/bet").as_os_str()),
        );
        assert_eq!(
            live_socket(&paths, 1337),
            Path::new("/state/ryuk/run/live/1337.sock")
        );
        // Distinct targets never share a socket.
        assert_ne!(live_socket(&paths, 1337), live_socket(&paths, 1338));
    }

    #[test]
    fn session_filename_uses_utc_and_identity_hash() {
        let name = session_filename(1_767_225_852, 1337, 42, "worker", "worker --serve");
        assert!(name.starts_with("20260101_"));
        assert!(name.contains("_p1337_"));
        assert!(name.ends_with(".redb"));
    }
}
