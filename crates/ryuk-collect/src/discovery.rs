//! Metadata discovery hooks: everything below explicit CLI flags.
//!
//! The precedence (RYUK_FEATURE_GUIDE §5.2) is explicit CLI/config >
//! automatic discovery > process metadata > generated fallback. What each
//! level *means* and how levels merge is pure domain logic in
//! [`ryuk_core::identity`]; this module only performs the impure half —
//! reading environment variables, asking the kernel its release, probing
//! the working directory's git state — and hands the findings back as data.
//!
//! Every probe fails toward `None`, never toward a fabricated value, and
//! git is asked read-only questions that cannot prompt, lock, or mutate.

use std::path::Path;
use std::process::Command;

use ryuk_core::identity::{Discovery, RunEnvironment, discover_identity as from_env};

/// Discover identity from `RYUK_*` variables and, for a launched command,
/// its `argv[0]` basename.
///
/// `RYUK_PROGRAM` wins over `argv[0]`; an absent-or-empty everything yields
/// an empty [`Discovery`], which changes nothing downstream.
pub fn discover_identity(argv0: Option<&str>) -> Discovery {
    from_env(|name| std::env::var(name).ok(), argv0)
}

/// Capture the context this run is measured under.
///
/// `launcher` names the command that created the run (`run`, `watch`,
/// `attach`, `daemon`) — record provenance, not a metric. Expensive parts
/// are absent: three read-only git subprocesses and one `uname`, once per
/// run, never per tick.
pub fn discover_environment(launcher: &str) -> RunEnvironment {
    let dir = std::env::current_dir().ok();
    RunEnvironment {
        kernel_release: kernel_release(),
        git_commit: dir
            .as_deref()
            .and_then(|dir| git_output(dir, &["rev-parse", "HEAD"])),
        git_branch: dir
            .as_deref()
            .and_then(|dir| git_output(dir, &["branch", "--show-current"])),
        git_clean: dir.as_deref().and_then(git_clean),
        launcher: Some(launcher.to_string()),
        ryuk_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        // The cadence and watcher set are decided by the caller at
        // finalize, not discovered: discovery reports context, the record
        // path reports the profile it chose.
        interval_ms: None,
        watchers: None,
    }
}

/// `uname -r`: the kernel two runs must share to be naively comparable.
/// Absent on platforms without a release string — which is information,
///
/// not an error.
fn kernel_release() -> Option<String> {
    let uname = rustix::system::uname();
    uname
        .release()
        .to_str()
        .ok()
        .map(str::trim)
        .filter(|release| !release.is_empty())
        .map(str::to_string)
}

/// One read-only git question, asked of `dir`. Anything goes wrong — no
/// git binary, not a repository, detached HEAD for the branch question —
/// the answer is `None`, never an error propagated into the run.
fn git_output(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir.as_os_str())
        .args(args)
        // These questions never prompt, but say so explicitly: a discovery
        // hook must not hang a run waiting on credentials.
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout)
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

/// Whether the working tree is clean. `Some(true)` is clean, `Some(false)`
/// is dirty, `None` is "could not ask" — which must not render as either.
fn git_clean(dir: &Path) -> Option<bool> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir.as_os_str())
        .arg("status")
        .arg("--porcelain")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(output.stdout.iter().all(u8::is_ascii_whitespace))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_capture_never_fails_the_run() {
        // Whatever the machine offers — kernel string on Linux, git state
        // in a checkout, nothing in a bare temp dir — capturing it must
        // succeed. The launcher and ryuk version are always known.
        let environment = discover_environment("run");
        assert_eq!(environment.launcher.as_deref(), Some("run"));
        assert!(environment.ryuk_version.as_deref().is_some());
    }

    #[test]
    fn git_probe_outside_a_repository_says_none() {
        let dir = std::env::temp_dir().join(format!("ryuk-no-repo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        // Absolute temp dir, no cwd mutation: other tests in this process
        // keep whatever working directory they started with.
        assert_eq!(git_output(&dir, &["rev-parse", "HEAD"]), None);
        assert_eq!(git_clean(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_probe_inside_a_repository_reports_state() {
        // The ryuk checkout itself: a commit hash must come back, and the
        // cleanliness answer must be a real bool rather than unknown.
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..");
        let commit = git_output(&repo, &["rev-parse", "HEAD"]);
        assert!(
            commit.is_some_and(|commit| commit.len() == 40),
            "expected a full commit hash"
        );
        assert!(git_clean(&repo).is_some());
    }
}
