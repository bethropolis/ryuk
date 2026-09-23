//! End-to-end procfs sampling against real fixture processes.
//!
//! procfs behavior can't be faked (PROJECT_GUIDE §4, Layer 2): these
//! tests spawn real processes, watch them, kill them, and check the
//! watcher's answers — including the PSS cross-check against the raw
//! `smaps_rollup` bytes named in the debugging decision tree.

use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use ryuk_collect::{CollectError, ProcfsWatcher, page_size};
use ryuk_core::plan::ObservationPlan;

/// Serialises fixture-based tests.
///
/// PSS divides shared pages by the number of mappers, so a sibling
/// test's fixture starting or dying moves every other process's PSS.
/// Holding this guard for the whole test means the cross-check tests
/// measure a system that is not changing underneath them. Poisoning is
/// ignored on purpose: one failing assertion must not cascade.
static FIXTURE_GUARD: Mutex<()> = Mutex::new(());

fn fixture_guard() -> std::sync::MutexGuard<'static, ()> {
    FIXTURE_GUARD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A real short-lived fixture process (`sleep 60`), killed and reaped
/// on drop even when an assertion fails mid-test.
struct Fixture(Child);

impl Fixture {
    fn spawn() -> Self {
        let child = Command::new("sleep")
            .arg("60")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn `sleep` fixture (coreutils sleep must exist)");
        // Let exec fault its text pages in: a sample taken inside the
        // fork/exec window can legitimately see RSS/PSS near zero before
        // pages are resident — data-correct, but useless as a test oracle.
        std::thread::sleep(Duration::from_millis(20));
        Self(child)
    }

    fn pid(&self) -> i32 {
        self.0.id() as i32
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Block until the process's RSS has stopped changing.
///
/// The cross-check tests compare two reads of the *same* process taken
/// moments apart, so the fixture has to be genuinely idle first: a
/// fixed sleep after `exec` is a guess, and a guess is flaky under
/// parallel test load. Waiting for five identical consecutive `VmRSS`
/// readings (10ms apart) is a fact instead.
fn wait_until_rss_is_stable(pid: i32) {
    let mut last: Option<u64> = None;
    let mut stable_reads = 0;
    for _ in 0..200 {
        let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
            return;
        };
        let Some(kb) = status
            .lines()
            .find(|line| line.starts_with("VmRSS:"))
            .and_then(|line| line["VmRSS:".len()..].split_whitespace().next())
            .and_then(|value| value.parse::<u64>().ok())
        else {
            return;
        };
        if last == Some(kb) {
            stable_reads += 1;
            if stable_reads >= 5 {
                return;
            }
        } else {
            stable_reads = 0;
            last = Some(kb);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Checklist: sampling a real short-lived fixture process end-to-end.
#[test]
fn samples_a_real_process_end_to_end() {
    let _guard = fixture_guard();
    let fixture = Fixture::spawn();
    let watcher = ProcfsWatcher::attach(fixture.pid()).expect("attach");
    assert!(watcher.start_time() > 0, "starttime pin must be nonzero");

    let first = watcher.sample().expect("first sample");
    assert_eq!(first.tick, 0);
    assert!(
        first.rss_bytes.unwrap_or(0) > 0,
        "a running process has resident memory"
    );

    std::thread::sleep(Duration::from_millis(150));
    let second = watcher.sample().expect("second sample");
    assert_eq!(second.tick, 1);
    assert!(second.rss_bytes.unwrap_or(0) > 0);
    assert!(
        second.timestamp >= first.timestamp,
        "timestamps must not go backwards"
    );
    // Cumulative counters never go backwards; both are bounded by
    // plausible lifetime totals for a 150ms-idle `sleep`.
    assert!(second.voluntary_ctxsw >= first.voluntary_ctxsw);
    assert!(second.nonvoluntary_ctxsw >= first.nonvoluntary_ctxsw);
    // ... and the pair derives a real delta (all collected by default).
    assert!(second.ctxsw_since(&first).is_some());
    assert!(second.voluntary_ctxsw.unwrap_or(u64::MAX) < 1_000_000);
    assert!(second.nonvoluntary_ctxsw.unwrap_or(u64::MAX) < 1_000_000);

    // A plan that disables context switches must skip the `status`
    // read: structurally `None`, not environmentally missing.
    let skipped = watcher
        .sample_with_plan(&ObservationPlan {
            context_switches: false,
            ..ObservationPlan::all()
        })
        .expect("planned sample");
    assert_eq!(skipped.voluntary_ctxsw, None);
    assert_eq!(skipped.nonvoluntary_ctxsw, None);
    // ... while CPU (same `stat` read) still comes back collected.
    assert!(skipped.cpu_ticks.is_some());
}

/// PSS cross-check (debugging tree: "PSS values don't match manual
/// inspection"): our parsed value must equal the raw `Pss:` line of
/// `/proc/<pid>/smaps_rollup` converted kB → bytes.
#[test]
fn pss_matches_raw_smaps_rollup() {
    let _guard = fixture_guard();
    let fixture = Fixture::spawn();
    let pid = fixture.pid();
    let watcher = ProcfsWatcher::attach(pid).expect("attach");
    wait_until_rss_is_stable(pid);

    let raw = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup"));
    let sample = watcher.sample().expect("sample");
    match raw {
        Ok(text) => {
            let line = text
                .lines()
                .find(|l| l.starts_with("Pss:"))
                .expect("Pss: line present");
            let kb: u64 = line["Pss:".len()..]
                .split_whitespace()
                .next()
                .expect("value")
                .parse::<u64>()
                .expect("numeric Pss");
            let expected = kb * 1024;
            let got = sample
                .pss_bytes
                .expect("PSS must be reported when the file is readable");
            // PSS is a *share* of shared pages, so it moves as other
            // processes map and unmap the same libraries — an exact match
            // across two reads is not promised even for an idle process.
            // A unit or off-by-one bug is off by 1000×, not by a few
            // percent, which is what this tolerance still catches.
            let tolerance = expected / 10;
            assert!(
                got.abs_diff(expected) <= tolerance,
                "parsed PSS {got} should be within 10% of raw smaps_rollup {expected}"
            );
        }
        Err(_) => {
            // Older kernel: file absent → None, never an error.
            assert_eq!(sample.pss_bytes, None);
        }
    }
}

/// Checklist: sampling after the fixture process exits returns
/// `CollectError::NoSuchProcess`, not a panic — both on the pinned
/// watcher (identity held across the death) and on a fresh attach.
#[test]
fn sampling_after_exit_returns_no_such_process() {
    let _guard = fixture_guard();
    let fixture = Fixture::spawn();
    let pid = fixture.pid();
    let watcher = ProcfsWatcher::attach(pid).expect("attach");
    drop(fixture); // kill + reap via Drop: the PID is now free

    match watcher.sample() {
        Err(CollectError::NoSuchProcess(p)) => assert_eq!(p, pid),
        // Tiny race: the kernel already handed `pid` to a new process —
        // the start_time pin must catch it instead of sampling it.
        Err(CollectError::ProcessIdentityChanged(p)) => assert_eq!(p, pid),
        other => panic!("expected NoSuchProcess after death, got {other:?}"),
    }

    match ProcfsWatcher::attach(pid) {
        Err(CollectError::NoSuchProcess(p)) => assert_eq!(p, pid),
        // Attach succeeded ⇒ `pid` was recycled: attaching to the *new*
        // process with *its* start_time is correct behavior, not failure.
        Ok(w) => assert_ne!(w.pid(), 0),
        other => panic!("unexpected attach result: {other:?}"),
    }
}

/// RSS sanity (debugging tree: "PSS values don't match manual
/// inspection" — the same class of unit/field mistake applies to RSS).
///
/// Two properties, deliberately not one equality:
/// 1. `stat`'s rss is a *page count*, so the bytes we report must be a
///    whole number of pages (a `pages × 1024` bug fails this).
/// 2. `VmRSS` in `status` spells the same quantity through a different
///    aggregation path, and an idle process's resident set still moves
///    by tens of KiB — so this is a bound, not an equality. It catches
///    reading the wrong field (`vsize` is ~1000× larger).
#[test]
fn rss_is_whole_pages_and_matches_vmrss_within_a_bound() {
    let _guard = fixture_guard();
    let fixture = Fixture::spawn();
    let pid = fixture.pid();
    let watcher = ProcfsWatcher::attach(pid).expect("attach");
    wait_until_rss_is_stable(pid);

    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).expect("read status");
    let sample = watcher.sample().expect("sample");

    let rss = sample
        .rss_bytes
        .expect("RSS collected under the default plan");
    assert_eq!(
        rss % page_size(),
        0,
        "rss_bytes {} must be a whole number of {}-byte pages",
        rss,
        page_size()
    );

    let line = status
        .lines()
        .find(|l| l.starts_with("VmRSS:"))
        .expect("VmRSS line present");
    let kb: u64 = line["VmRSS:".len()..]
        .split_whitespace()
        .next()
        .expect("value")
        .parse::<u64>()
        .expect("numeric VmRSS");
    let expected = kb * 1024;
    assert!(
        rss.abs_diff(expected) <= expected / 5,
        "parsed RSS {} should be within 20% of raw VmRSS {expected}",
        rss
    );
}
