# Ryuk

> *"I'm not on your side, and I'm not on their side. I'm just here to watch."*

**Ryuk** is a background profiler that attaches to a single process and stays with it for the long haul.

Like a Shinigami bound to one host, it hovers over your process and writes everything down: every CPU tick, every wakeup delay, every shift in memory, into a ledger that keeps growing for hours, days, or weeks. `top` and `btop` show you the whole machine right now and forget it a second later. Ryuk shows you one process and remembers all of it.

Linux only. Data comes from procfs plus a scheduler event source.

---

**A local-first performance history and investigation tool for Linux workloads.**

Ryuk observes one process at a time with very low disturbance, persists
everything it measured, and keeps that history durable enough to answer
questions months later:

> What changed? Was this run comparable to the old one? When did the
> behavior diverge? Which thread became responsible?

Ryuk is not a general system monitor. It is a **performance evidence
ledger** for one workload, one run at a time, that makes changes
discoverable instead of just displaying numbers.

## Quick start

```bash
# Build
cargo build --release -p ryuk-cli

# Profile a workload you launch yourself
ryuk run --program my-server --program-version v2.3.0 --tag release -- ./server --config prod.toml

# Or attach to an already-running process
ryuk attach <PID> --program my-server --program-version v2.3.0 --duration 5m

# Compare against a named reference
ryuk diff tag:known-good latest

# Open the interactive ledger
ryuk tui
```

## What Ryuk records

Every session persists:

- **Process identity** — PID, start time, comm, cmdline, boot id.
- **Run identity** — program (logical workload), opaque version label,
  user-chosen display name, normalized tags, experiment/group membership.
- **Environment** — kernel release, git commit/branch/cleanliness, launcher,
  Ryuk version, collection profile (interval + watcher set).
- **Observations** — cumulative CPU counters, RSS/PSS, I/O, context
  switches, sample gaps, event loss, scheduler wakeups and delays.
- **Evidence** — lifecycle events (exec detection), preserved ranges,
  human notes pinned to points or intervals.

Raw evidence and human interpretation are stored separately: editing a
name or tag rewrites only the session record, never a sample chunk.

## Core commands

| Command | Purpose |
|---|---|
| `run --program X --program-version V -- ./cmd` | Launch and observe a workload |
| `watch <PID> --duration 5m` | Observe an existing process |
| `attach <PID>` | Background observer (daemonizes) |
| `detach <PID>` | Stop an observer |
| `list` | Unified ledger: stored runs + live observers |
| `config` | Resolved settings and where each value came from |
| `doctor` | Read-only procfs/PSS/scheduler/storage capability probe |
| `report <ref>` | Summarize one run |
| `diff <ref> <ref>` | Compare two runs |
| `timeline <ref>` | Bounded historical timeline |
| `annotate <ref> --tag known-good` | Edit metadata (program/version/name/tags/experiment) |
| `note <ref> 01:42 "..."` | Pin a note to a point or interval |
| `check <run> --against <ref>` | Regression gate (exit 3 on violation) |
| `trend --program X` | Workload trend over time |
| `similar <ref>` | Nearest runs by behavior |
| `export <ref>` | Raw JSON evidence |
| `tui` | Interactive investigation surface |

Every command that consumes a session accepts the same `RunRef` grammar:

```
latest                  newest run, any workload
run:fa7754ed            one per-run store file (its identity hash)
session:142             by id within a chosen store file
142                     bare id (or newest run for that PID)
program:my-server       newest run of a workload
program:my-server@v2.3.0  a specific build
tag:known-good          runs carrying a tag
experiment:parser-refactor
name:"the good one"
live                    the session recording right now
pid:1337                newest run for a process
```

`run` and `attach` write one store file per session, and session ids
restart at 0 in every file. `run:<hash>` (the short hash in the filename)
is the stable handle there; `session:<id>` is for a shared `--store` file
that holds several sessions.

A reference that matches more than one run refuses to guess and lists
the candidates. Only `latest` resolves without asking.

## Capture profiles

```bash
ryuk run --profile light -- ./server       # CPU + RSS, 1s cadence
ryuk run --profile balanced -- ./server     # + I/O, 250ms
ryuk run --profile scheduler -- ./server    # balanced + scheduler events
ryuk run --profile evidence -- ./server     # 100ms + scheduler
ryuk run --profile forensic -- ./server     # 50ms, everything
```

Profiles resolve to the same `ObservationPlan` and cadence controls that
explicit flags override. A profile is a real collection decision, not a
display filter — disabling a watcher stops reading it.

## Comparison and trust

`ryuk diff` reports three layers before measurements:

1. **Provenance** — program, version, tags, experiment, kernel, source tree,
   collection profile, observer version (`=` agrees, `→` differs, `?` unknown).
2. **Comparability** — structured checks (Same / ExpectedDifference / Caution /
   Mismatch) and a qualitative stance (HIGH / MEDIUM / LOW). A version
   difference is `ExpectedDifference` (it scopes the deltas, not undermines
   them); a kernel difference is a caution.
3. **Confidence** — per metric (CPU, memory, wakeups). A comparable pair can
   still have weak wakeup evidence; a single green score would hide that.

Then measurements, scheduler evidence, and **divergence regions** — where the
runs materially part ways, expressed as fractions of each run's own span
(never pretending runs share a duration) with per-metric deltas and both
wall-clock endpoints.

## Investigation TUI

`ryuk tui` is a custom terminal application, not a dashboard:

- **Cursor** (`h`/`l`, arrows, Home/End, click) — a single vertical line
  on both charts at one observed index; the title shows offset and the
  observed value (`—` for absence, never zero).
- **Range** (`v`, shift-click) — pin an evidence range; the charts show
  its bounds and per-metric means.
- **Viewport zoom** (`[`/`]`) — zoom around the cursor/viewport/run middle;
  a one-line minimap always shows the whole run with brackets and dimmed
  outside; click the minimap to jump.
- **Notes** (`a` draft, `n`/`N` jump with wrap) — pin meaning to an offset
  or interval; dots on both charts at the exact observed point.
- **Baseline + divergence** (`b` pin baseline, `g` cycle regions) — frames
  the viewport on each ranked region and shows a digest toast.
- **Scheduler** view — per-thread evidence, coverage, and loss, stated
  beside the numbers.

The TUI respects `NO_MOTION`, renders deterministically for snapshot
testing, and never animates values toward numbers that were never measured.

## Data model and storage

Three classes of data, kept apart (§35 of the feature guide):

- **Raw evidence** — samples and scheduler observations; immutable once
  finalized.
- **Analysis** — summaries, comparisons, anomalies, divergence, fingerprints;
  recomputable without mutating evidence.
- **Human interpretation** — names, tags, notes, bookmarks, experiment
  membership; mutable metadata layered over evidence.

Storage is chunked, versioned, checksummed, and retention-pruned:

- Bounded hot memory → sealed chunks → redb store.
- Crash recovery, boot-scoped monotonic reads (a range never crosses a reboot).
- Metadata-only writes (`annotate`, `note`) touch only the session record.

## Honesty rules (non-negotiable)

- Missing is not zero. Unavailable data stays `unavailable`; a formatted
  zero and a formatted absence never look alike.
- No fabricated measurements. Fallback constants are never stored as
  observations; empty provenance reads as `unknown`, not "user supplied".
- Color never judges. A memory increase is not a fault; red is reserved for
  loss and corruption.
- Machine output (`export`, `report --json`, `list --json`, `check --json`)
  carries integers and no escapes;
  human output (`report`, `diff`) carries units and color only on a TTY.
- Observer effect is bounded: Ryuk's own overhead is measured, not promised
  to be zero.

## Configuration

`ryuk config` prints the effective settings and names the winning source for
each one (`ryuk config interval_ms` explains a single key). `ryuk doctor`
reports what this machine can actually observe: procfs, PSS, I/O, tracefs,
the scheduler build and privileges, and the session directory.

`ryuk.toml` (nearest file wins; env overrides; flags override both):

```toml
interval_ms = 1000
# duration = "5m"
# watchers = ["cpu", "memory", "context-switches", "io"]
# pss_every_n_ticks = 10
# io_every_n_ticks = 5
# live = true
```

See `ryuk.toml.example` for the full set.

## Building

```bash
cargo build --release -p ryuk-cli
# Optional eBPF scheduler source:
cargo build --release -p ryuk-cli --features ebpf
```

Rust 1.98+, Linux. Privileged scheduler tests and eBPF attach are skipped
loudly without privileges; the tool degrades honestly.

## Verification

```bash
./scripts/verify.sh   # fmt + clippy + full test matrix
```

## License

MIT OR Apache-2.0. See workspace `Cargo.toml`.