# ryuk — Agent Instructions

Instructions for AI coding agents, and a fast orientation for human
contributors. Product overview: [README.md](README.md). The code and this
file are the contract; there is no separate planning document.

---

## Project Identity

**`ryuk`** is a Linux-only, single-target, long-horizon profiler. It attaches
to one process, observes it at very low disturbance, preserves the evidence,
and answers questions about that process hours or days later.

- **One binary:** `ryuk`, with subcommands for observing, reading, comparing,
  annotating, and exporting runs.
- **Language:** Rust 1.98, edition 2024. The workspace has seven crates:
  `ryuk-core`, `ryuk-collect`, `ryuk-runtime`, `ryuk-storage`,
  `ryuk-analysis`, `ryuk-cli`, and the optional `ryuk-tui`.
- **License:** MIT OR Apache-2.0.
- **Optional features:** `ryuk-cli/ebpf` (scheduler events via eBPF) and
  `ryuk-cli/tui` (interactive ledger). Neither may be required for a default
  unprivileged build.
- **Core constraints:** observe only, bounded memory, bounded disk, explicit
  telemetry loss, and a default build that needs neither root nor a C
  toolchain.

The question ryuk exists to answer is not “what is this process doing right
now?” It is “what has this process been doing over the last hour, day, or
week?” The interesting evidence is often the event that happens once every
few hours.

---

## Absolute Rules

Never violate these. If a change would break one, stop and reconsider the
approach.

1. **Observe, never control.** ryuk must not kill, restart, throttle,
   reprioritize, or otherwise influence the target. `ryuk detach` signals the
   observer named in the tracker, never the observed process.
2. **`ryuk-core` is zero-I/O.** No files, sockets, subprocesses, syscalls,
   or ambient clock reads. Domain data goes in and derived data comes out;
   time is captured by a collector and passed in as a value.
3. **Missing is not zero.** Use `Option`/`None` for unavailable evidence and
   render it with `ui::unavailable`. Never substitute a fallback constant for
   a measurement that was not collected.
4. **A PID is not an identity.** Process identity is `(pid, start_time)`;
   prefer pidfds where the runtime already uses them. Never attach a recycled
   PID’s telemetry to the previous process’s history.
5. **Bound every buffer.** Runtime and storage paths must use the bounded
   pipeline/chunk/sink machinery. An unbounded `Vec<Observation>` is a bug,
   not a convenience. Count dropped telemetry; never hide it.
6. **Deadlines, not sleeps.** The session loop anchors samples on absolute
   deadlines. A delayed tick records a `SamplingGap`; it must not pretend the
   missing observations existed or fire a catch-up burst.
7. **Raw evidence is immutable.** Samples and chunks are append-only.
   `annotate` and `note` rewrite only the session record, never sample data.
8. **Configuration changes work, not just output.** Watchers, PSS/IO
   cadences, profiles, and live streaming all drive collection. Disabling a
   metric must stop reading it; hiding a line in the report is not enough.
9. **Context switches are not wakeups.** Procfs counters are a scheduling
   proxy. Use `ContextSwitches`/“context switches” for them. Scheduler
   wakeups and wakeup delay come from the scheduler source and stay separate.
10. **eBPF stays behind the collector boundary.** No `aya` types in
    `ryuk-core`, `ryuk-analysis`, `ryuk-storage`, or the CLI. The domain sees
    `WakeupEvent`, `SchedulerCoverage`, and loss counts, not a loader.
11. **Event loss is evidence.** Ring-buffer drops, unpaired wakeups, missing
    coverage, and dropped samples are recorded and reported. Unknown never
    becomes zero.
12. **No `unsafe`.** The workspace forbids it. Low-level Linux work goes
    through `rustix`, pidfds, and the collector layer.
13. **The default build must degrade honestly.** No root, no clang, no
    `aya`, no `ratatui` by default. A capability that is absent is reported
    absent; it is not faked from a weaker source.
14. **Human output goes through `ui`; machine output stays raw.** No ANSI
    escapes in a pipe, no `MiB` in JSON, no raw epoch seconds or naked byte
    counts in human output. Color is semantic, never a verdict.
15. **Storage formats are versioned.** Do not silently change a chunk or
    session shape. Add serde defaults for new optional fields and bump a
    format version when the meaning changes. Writes must remain crash-safe.
16. **One writer per store file.** redb holds an exclusive lock; a live
    session’s store is expected to be unreadable. Readers open read-only, and
    retention must never delete a file an observer is writing.
17. **Comments explain why.** Do not narrate changes (`used to`, `now`),
    cite phases, planning documents, review IDs, or removed files, or leave
    `TODO`/`FIXME` markers. Git history owns process; comments own reasons.
18. **Keep dependencies pointed inward.** No dependency cycles, no optional
    dependency leaking into a default path, and no new crate without a reason
    the architecture can state.

---

## Architecture Invariants

| Crate | Owns | May depend on | Must not depend on |
|---|---|---|---|
| `ryuk-core` | Observation, identity, plans, scheduler and live types, run references, stats, time values | `serde`, `thiserror` | anything doing I/O, clocks, storage, or rendering |
| `ryuk-collect` | procfs reading, pidfds, thread filtering, tracefs ABI, scheduler sources | `ryuk-core`, `procfs`, `rustix`, optional `aya` | runtime, storage, analysis, CLI |
| `ryuk-runtime` | Attach → sample → finalize, cancellation, bounded pipeline, event engine, live broadcaster | `ryuk-core`, `ryuk-collect`, `ryuk-analysis`, `rustix` | storage, CLI, TUI |
| `ryuk-storage` | Chunks, session records, retention, catalogs, trackers, redb implementation | `ryuk-core`, `ryuk-collect` (clocks), `redb`, `rustix` | runtime, analysis, CLI |
| `ryuk-analysis` | Summaries, windows, comparisons, divergence, fingerprints, anomaly policy | `ryuk-core`, `ryuk-storage` | collectors, runtime, CLI |
| `ryuk-cli` | Argument parsing, settings, dispatch, human/machine reports, observers | all of the above, optional `ryuk-tui` | owning the sampler loop or raw `aya` details |
| `ryuk-tui` | Interactive ledger: app loop, hit testing, rendering, snapshots | `ryuk-core`, `ryuk-storage`, `ryuk-analysis`, optional `ratatui` | runtime, collectors, CLI |

Further invariants:

- The domain model comes first. `redb` is an implementation detail behind
  `ChunkStore`; `ratatui` is an implementation detail of `ryuk-tui`; `aya`
  is an implementation detail of the scheduler source.
- The CLI parses and reports. Observation lifecycle belongs to
  `ryuk-runtime::Session`, not to a subcommand.
- Analysis consumes stored evidence. It does not define what gets collected.
- A running session has no finalized session record. It is represented by a
  tracker file plus a live socket until it finalizes.

---

## Repository Map

| Path | What lives there |
|---|---|
| `crates/ryuk-core/src/` | `sample.rs`, `identity.rs`, `plan.rs`, `scheduler.rs`, `live.rs`, `runref.rs`, `stats.rs`, `time.rs` |
| `crates/ryuk-collect/src/` | `procfs_backend.rs`, `clock.rs`, `inspect.rs`, `pidfd.rs`, `tidfilter.rs`, `tracefs.rs`, `scheduler.rs`, optional `ebpf.rs` |
| `crates/ryuk-runtime/src/` | `session.rs` (lifecycle), `engine.rs` (epoll/timerfd/pidfd), `pipeline.rs`, `cancel.rs`, `delays.rs`, `events.rs`, `broadcaster.rs` |
| `crates/ryuk-storage/src/` | `store.rs` (traits), `chunk.rs`, `sink.rs`, `session.rs`, `scheduler_summary.rs`, `catalog.rs`, `paths.rs`, `tracker.rs`, `redb_store/` |
| `crates/ryuk-analysis/src/` | `summary.rs`, `history.rs`, `window.rs`, `comparison.rs`, `comparability.rs`, `divergence.rs`, `baseline.rs`, `anomaly.rs`, `adaptive.rs`, `fingerprint.rs`, `timeline.rs` |
| `crates/ryuk-cli/src/` | `main.rs`, `settings.rs`, `ui.rs`, `cli/{watch,run,attach,detach,list,report,diff,timeline,trend,similar,check,annotate,note,export,config,doctor}.rs`, `cli/observe/`, `cli/control/` |
| `crates/ryuk-tui/src/` | `app/`, `ui/`, `ui_state/`, `model.rs`, `live.rs`, `control.rs`, `tests/`, `snapshots.rs` |
| `crates/ryuk-cli/tests/cli/` | End-to-end CLI tests in one binary: `main.rs` plus modules |
| `crates/ryuk-storage/tests/redb_store/` | Storage integration tests in one binary |
| `scripts/verify.sh` | fmt + clippy + test matrix + rustdoc |
| `scripts/bench-observer-effect.sh` | Observer-overhead benchmark (not part of verify) |
| `ryuk.toml.example` | Documented configuration surface |

---

## Observation Lifecycle

```text
ryuk watch/run/attach
        │
        ▼
cli::observe::run_attached / run_with_store
        │  builds ObservationPlan from watchers + cadences
        ▼
ryuk-runtime::Session::attach
        │  sampler thread (calling thread) + consumer
        ├── engine: epoll over timerfd, pidfd, cancel eventfd, scheduler fd
        ├── ProcfsWatcher / SchedulerSource
        ├── Pipeline (bounded producer → consumer)
        └── StorageSink → RedbStore chunks → session record
        │
        ├── live broadcaster → Unix socket → `ryuk tui`
        └── report / analysis reads persisted history back
```

Rules for this path:

- Attach pins identity and fails before sampling if the process is absent.
- The sampler records events for lifecycle changes; it does not poll for
  “process is gone” when a pidfd can answer.
- A mid-run collector failure is `EXIT_RUN_FAILED`; a target that exits is a
  normal finalized outcome.
- The report reads the persisted range back through the same reader later
  commands use. Do not report from an in-memory shadow copy.

---

## Storage, Identity, and References

| Purpose | Path |
|---|---|
| Persisted sessions | `$XDG_DATA_HOME/ryuk/sessions` (`~/.local/share/ryuk/sessions`) |
| Observer state | `$XDG_STATE_HOME/ryuk/run` (`~/.local/state/ryuk/run`) |
| Tracker per target | `run/<target-pid>.pid` |
| Live socket per target | `run/live/<target-pid>.sock` |
| Default config lookup | `ryuk.toml` upward from CWD; then `$XDG_CONFIG_HOME/ryuk/ryuk.toml` |

- `run` and `attach` write one redb file per session, named with the start
  timestamp, PID, and an 8-hex identity hash.
- Session IDs restart at `0` inside every per-run file. Use `run:<hash>` for
  one of those files; `session:<id>` is for a shared `--store` file that holds
  several sessions.
- `live` names a session still recording. Its store is locked; read the
  tracker and live socket instead of opening the file.
- Chunk retention defaults: 7 days, 1 GiB payload, 256 MiB free-space floor.
  `ryuk store prune` is the explicit file-count/age bound, and must protect
  files named by live trackers.
- A boot id scopes monotonic ranges. Never compare or join ranges across
  boots on the same axis.

---

## CLI Surface

Commands: `watch`, `attach`, `run`, `detach`, `list` (alias `sessions`),
`report`, `diff`, `timeline`, `trend`, `similar`, `check`, `annotate`, `note`,
`export`, `store prune`, `config`, `doctor`, and optional `tui`.

- `watch <pid>` is foreground and bounded by `--duration`.
- `attach <pid>` daemonizes unless `--foreground`, and runs until duration,
  target exit, or `detach`.
- `run -- <cmd>` launches the workload and keeps the run by default.
- `report`/`diff`/`timeline`/`trend`/`similar` read history; `check` gates a
  comparison and exits `3` on a threshold violation.
- `config` prints resolved settings and their provenance; `doctor` is a
  read-only capability probe.

Exit codes:

| Code | Meaning |
|---|---|
| `0` | Success; no threshold violated |
| `1` | Usage/configuration/target-at-start error |
| `2` | Observation started but could not finish, or analysis could not complete |
| `3` | `check` threshold violated |

Profiles: `light`, `balanced`, `scheduler`, `evidence`, `forensic`. They
resolve to a cadence and watcher set; explicit flags still win.

Reference grammar: `latest`, `run:<hash>`, `session:<id>`, `pid:<pid>`,
`program:name`, `program:name@version`, `tag:tag`, `experiment:name`,
`name:"display"`, and `live`. A reference resolves to exactly one run or
shows its candidates; never guess.

Output contract:

- Human output: `ui` formatters, semantic color only on a TTY, no color in a
  pipe, no naked bytes/epochs, absence stated as absence.
- Machine output: `--json` and `export` are raw JSON on stdout with no ANSI.
- Logs go to stderr. Default is `warn`; `-v` raises to `info`, `-q` lowers to
  `error`, and `RYUK_LOG` overrides both.

---

## Code Conventions

- **Errors:** `thiserror` for typed domain/storage errors; CLI-facing
  messages start with `ryuk:` and name the failing object. Do not panic on
  target, config, or storage input.
- **Options:** optional data stays `Option`; do not invent sentinel values.
  A zero-length vector, a missing field, and “not collected” are distinct.
- **Modules:** split by responsibility, not by line count. Keep cohesive,
  test-heavy files together; do not create a crate merely to satisfy a
  diagram.
- **Tests:** unit tests live beside the code. Integration tests use one
  `tests/<suite>/main.rs` binary with modules, so adding a case does not add
  a linked executable.
- **Logging:** lowercase subsystem-prefixed messages, snake_case keys,
  once-per-run warnings for conditions that can repeat every tick. Never log
  command lines, environment secrets, file contents, or note text at `info`.
- **Threads:** the runtime is thread-light. Every spawned thread has a clear
  owner and is joined before the session returns. Do not add per-tick threads.
- **Timers:** no idle ticker. The engine waits on the kernel; a fallback path
  may sleep, but it must still honor cancellation and deadlines.
- **Dependencies:** stdlib first. A new dependency needs a stated role and
  must not appear in a default build unless the feature is on.

---

## Testing

```bash
cargo test -p ryuk-core
cargo test -p ryuk-runtime
cargo test -p ryuk-storage
cargo test -p ryuk-cli
cargo test -p ryuk-tui --features tui
```

- Use synthetic targets and synthetic scheduler sources where possible.
  Do not use `sleep` to wait for a goroutine or a socket.
- Test lifecycle cases: short-lived process, long-running process, target
  exit, PID reuse, exec, CPU burner, memory growth, many threads, I/O,
  wakeup-heavy and sleepy workloads, event storms, storage pressure, disk
  full, telemetry loss, and suspend/resume.
- Test the profiler’s own overhead when changing collection. The ignored
  observer-effect benchmark is
  `cargo test -p ryuk-cli --test observer_effect -- --ignored --nocapture`
  or `scripts/bench-observer-effect.sh`.
- A bug fix comes with a test that fails without it. Missing evidence needs
  an absence test, not just a happy-path test.
- TUI frame changes must update or add an `insta` snapshot. A visual change
  without a reviewable snapshot diff is incomplete.

---

## Verification

Run before committing:

```bash
./scripts/verify.sh
```

It checks the default, `ebpf`, and all-feature test matrices; clippy with
warnings denied; rustdoc; rustfmt; and whitespace. It does **not** prove that
eBPF attached or that a tracepoint fired. Those privileged paths skip
themselves on an unprivileged machine, and `ryuk doctor` is the honest
runtime answer.

If a check fails, report its output. Never claim a check passed without
running it.

---

## Known Gaps

| Area | Status |
|---|---|
| Scheduler telemetry without `--features ebpf` | Not available; the report says so and `doctor` shows the missing build. |
| eBPF attach without privilege | Refused; `CAP_BPF`/`CAP_PERFMON` (or root) is required. `doctor` reports the capability, not a guarantee. |
| Tracefs ABI on an unprivileged host | Unknown; `doctor` says “not verified”, never “compatible”. |
| Reading a live session’s store | Locked by the observer. Use the tracker, live socket, or `report live`; finalize before historical reads. |
| `session:<id>` across per-run files | Ids restart in every file. Use `run:<hash>` unless the sessions share one `--store`. |
| PSS on an old/restricted kernel | Unavailable and reported as such; RSS and CPU still work. |
| `check` with missing data | Metrics are `SKIP`/`NOT_COMPARED`, not `PASS`. Use `--require-all` for CI. |

---

## Common Issues

| Symptom | Cause | Check/fix |
|---|---|---|
| `no scheduler source attached` | Default build or no privilege | `ryuk doctor`; build `--features ebpf` and grant `CAP_BPF`/`CAP_PERFMON`. |
| `report` says no sessions | Custom `--store`, or no finalized run | `ryuk list --store <file>` or `ryuk list`. |
| `session:0` is ambiguous | One file per run, each id starts at 0 | Use the `run:<hash>` printed by `list`, or a `program:`/`tag:` reference. |
| `--version` does not set a workload version | `--version` is ryuk’s own version | Use `--program-version` on run-creating commands. |
| Store cannot open | A live observer holds the lock | Finalize with `detach`, or read the live session through its socket. |
| `check` exits 0 with `SKIP` rows | Missing metrics are not regressions | Use `--require-all` when CI must have every metric. |
| Provenance says “dirty” | Working tree is not exactly the recorded commit | Commit or note the tree state before comparing runs. |
| TUI shows no live row | Observer PID is gone or socket is not bound | `ryuk list`; wait for `● live`, then open `ryuk tui`. |

---

## References

- procfs(5): https://man7.org/linux/man-pages/man5/proc.5.html
- pidfd: https://man7.org/linux/man-pages/man2/pidfd_open.2.html
- eBPF and BTF: https://docs.kernel.org/bpf/
- Aya: https://aya-rs.dev/
- redb: https://docs.rs/redb/
- ratatui: https://ratatui.rs/
- usage-rs: https://docs.rs/usage-rs/

---

## Final Rule

When choosing between the implementation that is easiest now and the one
that preserves ryuk’s long-term observation model, choose the second.

ryuk is not trying to be clever. It is trying to remember accurately without
getting in the way.
