//! Filesystem free-space readings for the retention floor.
//!
//! One `statvfs` call per sealed chunk (roughly once a minute) —
//! negligible next to the chunk write itself. Unknown (a failed call)
//! is `None`, and `None` never blocks a write: the policy floor applies
//! only to a known reading (AGENTS.md §3.5).

use std::path::Path;

/// Bytes free for unprivileged writers on `path`'s filesystem
/// (`f_bavail`, not `f_bfree` — reserved root blocks are not ours to
/// spend), or `None` when the kernel cannot say (bad path, interior NUL,
/// unstatable mount — all map to unknown, never zero).
pub fn free_bytes(path: &Path) -> Option<u64> {
    let stat = rustix::fs::statvfs(path).ok()?;
    Some(stat.f_bavail.saturating_mul(stat.f_frsize))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The filesystem holding the temp dir reports *some* free space —
    /// and it is sanely bounded (more than zero, less than a zebibyte).
    #[test]
    fn tempdir_filesystem_reports_free_space() {
        let free = free_bytes(&std::env::temp_dir()).expect("statvfs on tmpdir");
        assert!(free > 0, "a usable tmpdir has free space");
        assert!(
            free < u64::MAX / 2,
            "implausible free-space reading: {free}"
        );
    }

    /// A path that cannot exist yields unknown, not zero.
    #[test]
    fn missing_path_is_unknown_not_zero() {
        assert_eq!(
            free_bytes(std::path::Path::new("/proc/ryuk-definitely-missing-xyz")),
            None
        );
    }
}
