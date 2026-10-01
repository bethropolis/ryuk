# PLAN — Ryuk

> Ryuk is a very quiet witness that stays beside one Linux process for a long time and remembers what happened.

This plan preserves the completed observation engine and replaces the old single-store, explicit-store interaction model with the architecture specified in `REVIEW.md`.

## Current status

Phases 0–24 are implemented. "Implemented" is the *lowest* claim here, and
this section exists to keep the higher ones honest — the taxonomy below is
the point, because the previous version of this file said "all planned
phases are complete" over a benchmark that was `#[ignore]`d and therefore
never executed.

| claim | meaning |
|---|---|
| Implemented | the code exists and compiles |
| Unit-tested | covered by a test that does not need privilege or a real target |
| Integration-tested | covered by a test that runs the real binary or a real store |
| Verified on a real kernel | exercised against a live kernel's actual behaviour |
| Verified with privileges | exercised with root/CAP_BPF, so privileged paths really ran |
| Benchmarked | a measurement exists, with the environment recorded |
| Known limitation | a real gap, named rather than implied away |

### Where each subsystem actually stands

**Scheduler telemetry (eBPF)** — verified with privileges on kernel
7.2.5-4-omarchy, lockdown `[none]`, tracefs mounted, BTF present.

| area | status |
|---|---|
| BPF program compiles (`clang -target bpf`, BTF present) | Verified on a real kernel |
| Tracepoint ABI pinned by `_Static_assert` on every offset read | Verified on a real kernel |
| Tracepoint ABI re-checked against the live kernel's `format` files | **Verified on a real kernel** — read as root, `sched_wakeup.pid` at 24 and `sched_switch.next_pid` at 56 both match |
| Program **load and attach** | **Verified with privileges** |
| Event flow over a real tracepoint | **Verified with privileges** — 493 wakeups, 493 paired, 0 unpaired, 0 lost |
| TID filter reconciliation, retry, coverage accounting | Unit-tested (root-free, 15 tests) |
| Reconciliation under *real* map failures (`E2BIG`, refused insert/remove) | **Not verified** — needs a target with more threads than the filter, or fault injection into a live map |
| Incomplete-coverage display on a real run | **Not verified** — coverage was complete, so the limitation line never had to render |

The end-to-end evidence, from a `time.sleep(0.01)` target observed for 5s at
a 200ms cadence:

```text
Wakeups    493 wakeups (98.6/s) — 493 paired, 0 unpaired
Delay      p50 8.876µs   p99 72.11µs
Ctx switch 98.4/s (20 peak)          (reported separately, not conflated)
```

Read back from the store after the run, so the numbers are persisted rather
than merely printed:

```text
Wakeups  493 wakeups (493 paired, 0 unpaired)
Delay    P50 8µs   P99 72µs
```

Two things about those figures are worth stating rather than leaving
implied. The wakeup rate (98.6/s) and the procfs context-switch rate
(98.4/s) agree because they *should*: a 10ms sleep loop produces one wakeup
and one context switch per cycle. Their agreement is a consistency check on
the two independent sources, not evidence of one contaminating the other —
and the report deliberately keeps them on separate lines for exactly that
reason. The delay percentiles (P50 8.9µs on a mostly-idle CPU) are the
plausible shape for a process that is asleep almost all the time.

Reproduce with `scripts/verify.sh` as root, or the focused sequence in
`crates/ryuk-collect`'s `ebpf` and `tracefs` test modules.

**Thread identity.** The filter is keyed on a bare numeric TID; a tracepoint
exposes nothing else. The exposure window is at most one sampling interval,
and is only extended by a failed removal, which is now retried and reported
as a coverage limitation. There is no kernel-side identity check, by choice.

**Storage**

| area | status |
|---|---|
| Chunking, retention, degraded writes | Integration-tested against a real redb file |
| Bounded pending chunk, retry in chronological order | Unit-tested, including the seven failure-injection scenarios |
| Boot-namespaced chunk keys, two-boot isolation | Integration-tested (4 tests) |
| Pre-namespacing history still readable | Integration-tested |
| Age retention over pre-namespacing chunks | **Known limitation**: no boot was recorded, so its age is not computable. Size bounding still applies and the reason is logged. |

**History across reboots.** Chunks are keyed by `(boot id, monotonic start)`.
A session record carries the boot it was written on; a record without one
reads the pre-namespacing table rather than being treated as the current
boot. The compatibility policy is "absent means unknown".

**Observer effect**

| area | status |
|---|---|
| Harness: repetitions, median, p95, alternating order, warm-up, exact `VmHWM`, normalized CPU | Unit-tested |
| Harness asserts no invented threshold | Unit-tested |
| Measurement on this machine | Benchmarked — see below |

Measured on kernel 7.2.5-4-omarchy, x86_64, 4 CPUs, unprivileged, 5
repetitions of 1.5 s at a 100 ms cadence, procfs collection only (no eBPF
source without privileges):

| fixture | target CPU delta | voluntary ctxsw delta |
|---|---|---|
| sleepy (idle) | +0.00 pp of wall | 0 → 0 |
| cpu (saturated) | +0.05 pp | 0 → 0 |
| io (syscall throughput) | −2.85 pp | 0 → 0 |
| memory | +0.02 pp | 57 → 58 |
| threads (32) | +0.10 pp | 1 → 1 |
| wakeups (10 ms sleeps) | +0.66 pp | 146 → 146 |
| fork (churn) | −0.74 pp | 478 → 483 |

Baseline and observed ranges overlap in every fixture, and the two largest
deltas are negative — the signature of run-to-run noise rather than an
effect. Voluntary context switches, the target-side signal for a
profiler-induced wakeup, are unchanged. Reproduce with
`scripts/bench-observer-effect.sh`.

**Candidate budgets — UNVALIDATED.** These are targets to argue *from* a
broader set of machines, not gates that currently pass:

| quantity | proposed budget | basis |
|---|---|---|
| target voluntary ctxsw delta at any cadence | ≤ 1 per second | measured: 0 across every fixture here |
| target CPU delta | ≤ 0.5 pp of wall | measured: within ±0.1 pp on five of seven |
| ryuk CPU while observing an idle target | ≤ 0.5 pp of wall | **measured once, see below** — 0.66% of wall on a sleepy target |
| memory overhead | ≤ 4 MiB | **measured once, see below** — 9.5 MiB peak RSS, debug binary |

The last two rows now have one measurement each, on this machine only.
They stay unvalidated: a budget argued from one machine is a hope, and the
memory figure is from an unoptimized debug binary, which is the honest
context for reading 9.5 against a 4 MiB proposal.

Measured on kernel 7.2.5-4-omarchy, x86_64, 4 CPUs, unprivileged, 5
repetitions of 1.5 s at a 100 ms cadence, procfs collection only. The
observer's own CPU (from the outside, same window, same units) and peak RSS
(`VmHWM`) per fixture, medians:

| fixture | ryuk CPU | ryuk peak RSS |
|---|---|---|
| sleepy (idle) | 0.66% of wall | 9.48 MiB |
| cpu (saturated) | 0.66% of wall | 9.52 MiB |
| io (syscall throughput) | 0.66% of wall | 9.52 MiB |
| memory | 0.66% of wall | 9.52 MiB |
| threads (32) | 0.66% of wall | 9.52 MiB |
| wakeups (10 ms sleeps) | 0.66% of wall | 9.54 MiB |
| fork (churn) | 0.66% of wall | 9.46 MiB |

Two things about the CPU column are worth stating. 0.66% of a 1.5 s window
is a single 10 ms tick: the figure is the measurement floor, not a claim of
exactly two-thirds of a percent, and per-run min-max lines in the raw output
show 0.00–0.67% on several fixtures — quantization, reported as such. And
the figure is flat across fixtures because at a 100 ms cadence the
observer's cost is dominated by waking up, not by what the target does;
a faster cadence would be a different measurement. Reproduce with
`scripts/bench-observer-effect.sh`.

No row is unmeasured anymore, but only on this machine, once, unprivileged,
and — for memory — on a debug binary. The gaps are visible above, not
covered.

**Verification script.** `scripts/verify.sh` (renamed from
`check-linux-matrix.sh`, which claimed a kernel matrix it never ran). It
exercises three feature combinations on **one** kernel. Its header states
what it does not cover, and the closing line reports the kernel and whether
privileges were available.

## Non-negotiable principles

1. Ryuk observes; it never controls the target.
2. Telemetry cost must be paid only when useful.
3. Raw evidence remains separate from derived analysis.
4. Unknown, unavailable, unsupported, permission-denied, dropped, and zero remain distinct.
5. Historical memory and disk usage remain bounded.
6. Storage failure must not harm the target.
7. The CLI configures and launches the runtime; it does not own the runtime architecture.
8. The TUI is a reader and controller of Ryuk sessions, not a profiler.
9. `d` may terminate the Ryuk observer, never the target process.
10. Existing behavior remains compatible unless this plan explicitly replaces it.

## Target architecture

```text
XDG paths
├── data/ryuk/sessions/    isolated session databases
├── state/ryuk/run/        live observer trackers
└── config/ryuk/           user configuration

CLI
├── attach                  validate and launch an observer
├── daemon                  internal foreground worker
├── list                    discover live observers
├── detach                  stop an observer
├── watch                   explicit foreground compatibility command
├── report/timeline/diff/export
└── tui                     zero-argument Ledger dashboard

runtime
├── attach/identity
├── absolute-deadline loop
├── bounded ingestion
├── cancellation
├── pidfd lifecycle
└── finalization

storage
├── RedbStore per session
├── read-only session catalog
├── chunk retention
├── metadata/events
└── legacy-store compatibility

analysis
├── summaries
├── anomalies
├── scheduler statistics
└── bounded timeline/evidence queries
```

## Design decisions

- `watch` remains an explicit foreground command.
- `attach` is non-blocking by default.
- `--foreground` uses the same runtime implementation as `daemon`.
- New sessions use one `.redb` file per session.
- External session identity is the file path plus `(pid, start_time)`.
- `SessionMeta.id` remains for compatibility; new per-session files do not depend on globally unique numeric IDs.
- Existing monolithic `history.redb` files remain readable.
- XDG resolution uses `std::env`; no `dirs` dependency is required.
- `signal-hook` is the only expected new production dependency for daemon cancellation.
- System PSI, if collected, is explicitly labeled as system-wide contextual data.
- Missing scheduler, PSI, or read-only data is shown as unavailable, never as zero.

---

# Phase 17 — XDG Paths and Per-Session Storage

**Status: COMPLETE**

## Goal

Replace implicit single-file storage assumptions with XDG-compliant isolated session storage.

## Tasks

### 17.1 XDG path resolution

Provide:

```text
$XDG_DATA_HOME/ryuk/sessions/
$XDG_STATE_HOME/ryuk/run/
$XDG_CONFIG_HOME/ryuk/ryuk.toml
```

Fallbacks:

```text
~/.local/share/ryuk/sessions/
~/.local/state/ryuk/run/
~/.config/ryuk/ryuk.toml
/tmp/ryuk/sessions/
/tmp/ryuk/run/
```

The resolver must:

- ignore relative XDG values according to the XDG specification;
- avoid creating directories until requested;
- avoid reading or writing the target process;
- be unit-testable without mutating process-wide environment variables.

### 17.2 Session filenames

Use:

```text
YYYYMMDD_HHMMSS_p<PID>_<SHORT_HASH>.redb
```

Hash input:

```text
pid:start_time:comm:cmdline
```

Use the existing FNV-1a implementation and format the first 8 hexadecimal characters.

### 17.3 Isolated writes

Each session owns a separate redb file, eliminating cross-session write-lock conflicts.

The existing `RedbStore` remains the chunk and metadata backend, but callers select one file per session.

### 17.4 Read-only opening

Add a read-only `RedbStore` constructor for:

- session discovery;
- TUI inspection;
- reports;
- concurrent inspection of a live session.

Opening a missing read-only path must fail rather than create a file or schema.

## Exit criteria

- two concurrent observers can write without database lock conflicts;
- session filenames are deterministic and collision-resistant;
- XDG resolution is tested;
- explicit legacy store paths still open;
- discovery does not require an unbounded database scan;
- read-only inspection does not create or initialize a store.

---

# Phase 18 — Session Catalog, Metadata, and Compatibility

**Status: COMPLETE**

## Goal

Make sessions discoverable by directory and PID without requiring users to know database paths.

## Tasks

### 18.1 Extended `SessionMeta`

Add:

```rust
pub comm: String;
pub cmdline: String;
```

Use serde defaults for older session records.

Metadata will eventually contain:

- PID and kernel start time;
- process name and command line;
- wall and monotonic start/end anchors;
- outcome;
- sample and drop counts;
- scheduler telemetry status;
- storage/telemetry loss;
- chunk format version.

### 18.2 Session catalog

Introduce a storage catalog that:

- discovers XDG session files;
- sorts newest first;
- filters by PID;
- loads metadata read-only;
- exposes file-backed session references;
- reports unreadable or corrupt files without hiding unrelated sessions.

### 18.3 Legacy history

Continue supporting:

- explicit legacy `--store path` values;
- `history.redb` files created by the old implementation;
- old metadata without monotonic anchors or new process fields.

New writes use per-session files.

### 18.4 Session lifecycle metadata

Write provisional metadata when observation begins so live sessions can appear in the catalog.

Finalization updates:

- end time;
- outcome;
- sample count;
- dropped telemetry;
- scheduler summary;
- loss information.

### 18.5 File-level retention

Extend retention so complete old session files can be removed directly when they exceed:

- age limits;
- payload limits;
- configured session-count limits.

Never remove a file referenced by a live tracker unless the tracker is confirmed stale or the user explicitly detaches it.

## Exit criteria

- session discovery works without explicit paths;
- numeric PID selection works;
- live and finished sessions are distinguishable;
- legacy files remain readable;
- file-level pruning works without redb compaction;
- corrupt metadata does not hide unrelated sessions.

---

# Phase 19 — Cancellation-Aware Runtime and Daemon Worker

**Status: COMPLETE**

## Goal

Allow one runtime to support finite foreground runs and indefinite daemon runs.

## Tasks

### 19.1 Optional duration

Change the runtime session API from mandatory `Duration` to:

```text
Some(duration) → stop at deadline
None           → run until target exit, SIGTERM, or SIGINT
```

The CLI remains responsible for parsing duration strings.

### 19.2 Runtime cancellation

Add a cancellation primitive that:

- keeps signal handling out of `ryuk-core`;
- avoids process-global signal state in tests;
- is checked at deadlines and lifecycle waits;
- causes clean finalization.

### 19.3 Daemon signals

`ryuk daemon` handles:

```text
SIGTERM
SIGINT
```

Signal handling must not panic, harm the target, or skip finalization.

### 19.4 Shared finalization

Extract stored-session finalization from `watch.rs` and share it among:

- `watch`;
- `daemon`;
- foreground `attach`.

Every path seals the final chunk, writes metadata, records loss, and removes the tracker exactly once.

## Exit criteria

- indefinite sessions run without busy waiting;
- SIGTERM and SIGINT finalize cleanly;
- target exit still ends promptly;
- foreground and daemon behavior share implementation;
- repeated finalization is harmless.

---

# Phase 20 — Background Session Management CLI

**Status: COMPLETE**

## Commands

### 20.1 `ryuk attach <PID>`

Default behavior:

1. Validate PID readability and process identity.
2. Read `comm`, `cmdline`, and start time.
3. Create the XDG session path.
4. Spawn detached `ryuk daemon` through `current_exe()`.
5. Redirect child stdin/stdout/stderr.
6. Write the tracker record.
7. Print confirmation.
8. Return immediately.

Options:

```text
--duration <TIME>
--foreground / -f
```

### 20.2 Tracker files

Use:

```text
$XDG_STATE_HOME/ryuk/run/<target_pid>.pid
```

Store:

```json
{
  "target_pid": 1337,
  "observer_pid": 9481,
  "session_file": "...",
  "comm": "my-daemon",
  "started_at": 1790296452,
  "duration_secs": 86400
}
```

Tracker writes are atomic. Tracker deletion verifies ownership.

### 20.3 `ryuk list`

Scan tracker files, check observer liveness with `rustix::process::kill`, remove stale entries, and print:

- target PID;
- process name;
- observer PID;
- uptime;
- duration or indefinite;
- session filename.

Malformed trackers are reported without stopping the complete listing.

### 20.4 `ryuk detach <PID>`

1. Load the tracker.
2. Validate the target/observer relationship.
3. Send `SIGTERM` to the Ryuk observer.
4. Wait up to two seconds for tracker removal.
5. Report success, timeout, or already-finished state.

Never signal the target PID.

### 20.5 CLI behavior

- Hide `daemon` from normal help.
- Keep `watch` available as an explicit foreground command.
- Ensure detached observation does not hold the shell open.
- Add CLI integration coverage for attach, list, detach, stale trackers, target exit, and duration expiration.

## Exit criteria

- `attach` returns immediately;
- `list` identifies live and stale observers;
- `detach` finalizes the session and never signals the target;
- trackers survive shell exit;
- malformed trackers do not break commands.

---

# Phase 21 — Persisted Evidence for Ledger Analysis

**Status: COMPLETE**

## Goal

Provide durable, bounded evidence for the TUI without loading complete historical sessions into memory.

## Tasks

### 21.1 Scheduler summaries

Persist:

- wakeup event count;
- unpaired wakeup count;
- paired delay count;
- bounded delay histogram;
- P50/P99 delay;
- dropped scheduler events;
- source availability.

Do not persist an unbounded vector of every wakeup event.

### 21.2 Lifecycle evidence

Persist bounded records for:

- suspected `comm` changes;
- suspected exec events;
- sampling gaps;
- suspend suspicion;
- target exit;
- PID identity change.

If event volume exceeds its bound, preserve the dropped count.

### 21.3 Optional PSI context

If useful to the requested view, collect low-cadence system PSI from `/proc/pressure`.

PSI must be:

- explicitly labeled system-wide;
- optional;
- unavailable when absent or unreadable;
- never presented as target-specific CPU or I/O usage.

### 21.4 Bounded analysis

TUI and reader code use:

- bounded `read_window`;
- persisted summaries for full-session values;
- streaming or chunk-wise analysis where possible;
- explicit truncation metadata.

No TUI path loads an entire multi-week history into a `Vec`.

### 21.5 Analysis coverage

Support:

- CPU mean/P95/peak;
- RSS/PSS growth;
- wakeup rate and latency;
- PSI summary;
- memory drift;
- scheduler excursions;
- I/O trends;
- timing gaps;
- event evidence;
- anomaly markers linked to stored ranges.

## Exit criteria

- finished sessions retain scheduler and lifecycle evidence;
- the TUI can render summaries without full-history reads;
- PSI absence is explicit;
- telemetry loss is visible;
- event and sample retention remains bounded.

---

# Phase 22 — Option 1: The Ledger TUI

**Status: COMPLETE**

## Goal

Replace the current single timeline view with a zero-argument multi-session dashboard.

## Launch behavior

`ryuk tui` without `--store` must:

1. discover XDG session files;
2. load session metadata read-only;
3. inspect XDG tracker files;
4. mark sessions live or finished;
5. select the newest session;
6. render immediately;
7. retry temporarily unreadable files.

## Layout

```text
┌─ Ryuk Ledger ───────────────────────────────────────────────┐
│ [Sessions] │ [CPU] [Memory] [Wakeups] [System PSI]         │
│            │ [CPU/RSS Braille chart]                        │
│            │ [Latency histogram] [Evidence ledger]         │
├────────────────────────────────────────────────────────────┤
│ Tab focus   ↑/↓ or j/k select   z zoom   d detach   q quit  │
└────────────────────────────────────────────────────────────┘
```

## Required widgets

### Session drawer

Display:

- target PID;
- `comm`;
- live/finished state;
- uptime;
- anomaly badge;
- session age.

### KPI cards

Display:

- CPU mean/P95/peak;
- RSS/PSS and growth;
- wakeup rate/P50/P99;
- system PSI or unavailable;
- explicit loss indicators.

### Chart

Use Ratatui `Chart` with:

```text
symbols::Marker::Braille
```

Datasets:

- CPU percentage;
- RSS in MiB.

Scale bounds and timestamps are dynamic and bounded.

### Latency histogram

Use bounded buckets:

```text
<50us
50–100us
100–500us
500us–1ms
1–5ms
>5ms
```

### Evidence ledger

Display:

- CPU excursions;
- scheduler latency excursions;
- memory drift;
- suspected exec/comm changes;
- timing gaps;
- storage/telemetry loss.

## Keyboard controls

```text
Tab       cycle panes
↑/↓ j/k   scroll or select
z         zoom
d         detach selected live observer
r         reload catalog and metrics
q/Esc     restore terminal and exit
```

`d` signals only the Ryuk observer PID.

## Exit criteria

- zero-argument launch works;
- live sessions are identified;
- multiple sessions can be selected;
- chart and histogram render through Ratatui tests;
- unavailable values remain visible;
- terminal is restored on quit and errors.

---

# Phase 23 — Reader Commands and Migration

**Status: COMPLETE**

## Goal

Make all existing historical commands work naturally with per-session files.

Update:

```text
ryuk report
ryuk timeline
ryuk diff
ryuk export
```

Without `--store`:

- default to the newest XDG session;
- numeric PID selects the newest matching session;
- no match reports an honest empty result.

With explicit paths:

- continue supporting legacy monolithic stores;
- continue supporting individual session files;
- reject ambiguous or invalid paths clearly.

Migration policy:

- do not rewrite old files automatically;
- preserve old data in place;
- write new sessions per file;
- use read-only compatibility adapters;
- add an explicit migration utility only if later required.

## Exit criteria

- report, timeline, diff, and export work with zero configuration;
- PID selection works;
- legacy stores remain usable;
- explicit paths continue to work;
- no command assumes multiple sessions share one redb file.

---

# Phase 24 — Verification and Operational Polish

**Status: COMPLETE for what this phase covers; privileged paths unverified here**

## Automated checks

```bash
./scripts/verify.sh
```

Which is:

```bash
cargo test --workspace
cargo test --workspace --features ryuk-cli/ebpf
cargo test --workspace --all-features
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo doc --workspace --no-deps
cargo fmt --all -- --check
git diff --check
```

This is three feature combinations on one kernel, not a kernel matrix. The
script says so in its own header, and reports the kernel and privilege state
when it finishes.

The observer-effect benchmark is separate and takes minutes, so it is not in
the above:

```bash
./scripts/bench-observer-effect.sh
```

## Integration coverage

Test:

- attach returns immediately;
- daemon remains live after the parent shell exits;
- list identifies live sessions;
- stale trackers are removed;
- detach finalizes cleanly;
- target exit finalizes the session;
- duration expiration finalizes the session;
- SIGINT and SIGTERM finalize the session;
- concurrent sessions do not lock each other;
- a connected live viewer receives samples before the observer exits;
- `export` stays machine-readable while every human surface is formatted;
- a refused chunk write is held and retried rather than dropped;
- a store that stays full keeps observation going with bounded memory;
- two boot sessions in one file do not collide, cross-read, or prune
  each other;
- a live TUI session survives reload, zoom, and selection changes.

## Not covered by this phase

- eBPF **attach** and event flow. Requires `CAP_BPF`; the tests skip
  themselves with a message rather than passing silently. A green
  `verify.sh` on an unprivileged machine says the program compiles and the
  unprivileged paths pass — not that a tracepoint ever fired.
- The tracepoint ABI on a live kernel, for the same reason: the check reads
  tracefs `format` files and reports "not checked" without access.
- Any kernel, architecture, or distribution other than the host.

# Current execution order

```text
17  XDG paths and per-session files
18  Session catalog and metadata compatibility
19  Cancellation-aware runtime
20  attach / daemon / list / detach
21  Persisted scheduler, event, and PSI evidence
22  Ledger TUI
23  Reader commands and migration
24  Full verification
```

Only one phase is active at a time.

# Open work

Nothing is mid-flight. What remains is a short list of *verification* gaps
rather than missing code, and the largest one has since been closed.

**Closed since the last review: eBPF attach and event flow.** Verified with
privileges on kernel 7.2.5-4-omarchy — the program loads, both tracepoints
attach, 493 wakeups paired with 0 unpaired and 0 lost, and the summary
round-trips through the store. The tracepoint ABI cross-check also passed
against the live kernel's own `format` files, which is what confirms the
corrected struct offsets rather than merely asserting them.

Closed since the last review:

- **Scheduler coverage persistence and display (M1).** The runtime's
  coverage reaches the stored record on both the store and no-store paths,
  and `watch`, `report`, and the TUI ledger state the limitation where the
  percentiles are. Live snapshots still carry none.
- **Observer-side overhead (M3).** The benchmark keeps and publishes the
  observer's own CPU and peak RSS; one measurement exists, budgets stay
  unvalidated.
- **TUI evolution (R0–R5, in `REVIEW.md`'s order, constrained by
  `AGENTS.md`).** Deterministic fixtures with frame-dump snapshots;
  `UiState`/hit-testing/mouse with panic-safe terminal restore; tokenized
  theme with capability tiers; status chips, truthful histogram buckets,
  and chart annotations; action table with help/palette overlays, detach
  confirmation, views, and toasts; budgeted motion with `--no-motion`.
  Deferred, not dropped: pixel mode, extra themes, fuzzy palette matching,
  draggable splitters, full canvas charts, and the latency heatmap.

Still open, in rough order of how much they would matter:

1. **Reconciliation under real map failures.** The desired-versus-actual
   reconciler is unit-tested against a fake that can refuse inserts,
   removals, and report a full map, and the `E2BIG`-to-capacity
   classification is read from the errno aya surfaces. None of that has run
   against a live BPF map, because doing so needs either a target with more
   than 4096 threads or fault injection into a live map. The logic is
   tested; the kernel's behaviour under those conditions is not.
   Since written: two root-gated tests exist and skip loudly without
   privileges — `live_map_reports_full_at_capacity` (fills our own freshly
   loaded tids map with synthetic keys to force a real E2BIG, then requires
   the reconciler to converge) and `filter_converges_under_thread_churn`
   (waves of short-lived threads through the real map, then requires
   complete coverage). Neither has *run* anywhere yet; a privileged run is
   still the missing evidence.
2. **The incomplete-coverage display path.** Coverage was complete on the
   one real run, so no real run has shown the limitation line to a user.
   The path itself now renders: persisted coverage reaches `watch`,
   `report`, and the TUI ledger (M1), covered by storage round-trip,
   helper, and view tests against synthetic incomplete coverage. What is
   still unverified is that display on a genuine partial-filter run. Live
   scheduler snapshots still carry no coverage at all; extending the wire
   protocol is a deferred, explicitly compatible-or-not decision.
3. **The TID-reuse window in practice.** Documented and bounded, never
   observed. Provoking a thread-id reuse inside one sampling interval would
   need a fixture that churns thread ids faster than the cadence.
4. **Observer effect on more than one machine.** Ryuk's own CPU and memory
   overhead are now measured — once, on this machine, unprivileged, debug
   binary (M3): ~1 tick per 1.5 s window, ~9.5 MiB peak RSS. The budgets stay
   unvalidated until more hardware has argued them, and the memory figure
   needs a release-binary measurement before it can argue anything.
5. **Age retention for pre-namespacing history — decided: no migration.**
   Not computable, because those chunks carry no boot to compare against;
   size bounding still applies. Repairing it would mean rewriting legacy
   records with a boot id inferred from wall-clock age, and that is refused
   on purpose: inferring a boot is exactly the kind of guess
   boot-namespacing exists to prevent, and the migration policy forbids
   automatic rewrites of history. A pre-namespacing chunk keeps its data,
   is pruned by size, and never claims an age it cannot prove. Closed.
6. **Cross-reboot behaviour on real hardware — open, procedure specified.**
   The two-boot isolation is integration-tested against a real redb file
   with two injected boot ids, but no session has actually been recorded,
   rebooted, and read back. Rebooting a development workstation mid-session
   is not that test. When dedicated hardware exists, the run is: record a
   session with the scheduler watcher on, reboot, record a second session,
   read back both, and require boot isolation, no cross-reads, and intact
   pre-reboot history. Until then this stays open rather than half-closed.
