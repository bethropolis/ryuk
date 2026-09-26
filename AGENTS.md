# Ryuk — Agent Development Guidance

> **Observe. Preserve. Explain the evidence. Do not interfere.**

This document defines the engineering model for Ryuk.

It exists because Ryuk is easy to misunderstand as "another process monitoring CLI." It is not.

Ryuk is a **long-horizon, single-target Linux profiler** whose primary job is to observe one process with extremely low disturbance and preserve enough evidence to understand how that process behaves over hours, days, or weeks.

---

# 1. What Ryuk Is

Ryuk attaches to a **single target process** and watches it for long periods.

The important question is not:

> "What is this process doing right now?"

The important question is:

> "What has this process been doing over the last hour, day, or week?"

Ryuk is therefore fundamentally concerned with:

* process lifecycle
* CPU consumption
* memory behavior
* scheduling behavior
* wakeups
* wakeup delay
* I/O
* long-term trends
* anomalies
* historical changes

Ryuk should remain useful even when the target appears completely healthy most of the time.

The interesting information is often what happens once every few hours.

---

# 2. What Ryuk Is Not

Do not turn Ryuk into:

* `htop`
* a generic system monitor
* a process manager
* a daemon supervisor
* an automatic optimizer
* a remediation tool
* a distributed monitoring system
* a GUI
* a "smart" system that decides what the user should think

Ryuk does not kill, restart, throttle, signal, reprioritize, or otherwise control the target process.

Ryuk observes.

---

# 3. Core Philosophy

These principles override convenience.

## 3.1 Observe, don't interfere

The target process must never pay an unacceptable cost because Ryuk exists.

If Ryuk has to choose between:

```text
better telemetry
```

and

```text
lower disturbance
```

the default choice is lower disturbance.

Ryuk may lose telemetry before it harms the target.

---

## 3.2 Ryuk must be boring

Ryuk should be almost invisible when it is not actively presenting information.

The profiler itself should not become an interesting process in `top`.

Minimize:

* CPU usage
* wakeups
* syscalls
* allocations
* filesystem writes
* lock contention
* unnecessary kernel instrumentation

---

## 3.3 Pay for information only when it is valuable

Different measurements have different costs.

Do not collect every metric at every sample interval merely because it is convenient.

For example:

```text
CPU counters       cheap / frequent
RSS                cheap / frequent
PSS                more expensive / less frequent
scheduler events   event-driven
high-detail thread data
                   on demand / anomaly-triggered
```

A configuration option must affect actual collection work, not merely hide a line in the final report.

---

## 3.4 Raw facts over derived opinions

Prefer preserving raw observations and deriving statistics later.

Store things such as:

```text
timestamp
CPU counters
RSS
PSS
I/O counters
context-switch counters
scheduler events
```

Then derive:

```text
CPU %
rate
mean
P95
P99
growth
change
anomaly
```

Do not permanently throw away the underlying evidence merely because a derived metric is convenient today.

---

## 3.5 Ryuk must know when it doesn't know

Unavailable information is not automatically zero.

Distinguish:

```text
available
unavailable
permission denied
unsupported
dropped
not collected
```

Never silently invent measurements.

Avoid pretending that arbitrary fallback constants are real observations.

---

# 4. The Current Codebase: How to Treat It

The current `ryuk-cli` / `ryuk-collect` implementation is a **Phase 1 experimental sampler**.

It demonstrates:

* procfs attachment
* PID identity checking
* basic sampling
* timing
* tests
* plain reporting

It is useful groundwork.

However:

> **Do not treat the current `watch` command or `RawSample` representation as the final Ryuk architecture.**

In particular, do not preserve an architectural mistake simply because Phase 1 currently works.

A short-lived:

```text
watch PID --duration 10s
```

test harness is acceptable.

The profiler itself must eventually support a long-lived observation model.

---

# 5. Observation Model

The current design uses a sample counter:

```text
tick = 0, 1, 2, 3...
```

That is not enough for Ryuk.

Every persisted observation must carry a real monotonic timestamp.

Conceptually:

```rust
pub struct Observation {
    pub timestamp: MonotonicTimestamp,
    pub process: ProcessIdentity,
    pub cpu: CpuObservation,
    pub memory: MemoryObservation,
    pub scheduler: SchedulerObservation,
    pub io: IoObservation,
}
```

Do not use the sample number as a substitute for time.

Why?

Because:

```text
sample 10
sample 11
```

does not imply that exactly one sampling interval elapsed between them.

The profiler may have been delayed.

The system may have suspended.

The process may have disappeared.

A procfs read may have taken longer than expected.

Long-term analysis must be based on actual time.

---

# 6. Preserve Cumulative Counters Where Possible

Do not make the raw data model consist only of per-tick deltas.

Prefer:

```text
Observation A:
    cpu_user = 1000
    cpu_system = 400

Observation B:
    cpu_user = 1020
    cpu_system = 405
```

and derive:

```text
delta = B - A
```

later.

This lets Ryuk answer questions such as:

```text
How much CPU time was consumed between
Tuesday 03:00 and Tuesday 11:00?
```

even when the original sampling interval changes.

It also makes downsampling and historical queries safer.

---

# 7. Observation vs Event

These are different concepts and must remain different.

## Observation

A periodic state:

```text
RSS = 120 MiB
CPU counter = ...
IO bytes = ...
thread count = ...
```

## Event

Something happened:

```text
process started
process exec'd
process exited
thread created
thread exited
wakeup occurred
scheduler switch occurred
signal observed
```

Do not represent everything as periodic samples.

High-frequency scheduler activity may need event-driven collection.

---

# 8. Wakeups Are Not Context Switches

This distinction is mandatory.

The following are not equivalent:

```text
context switch
wakeup
scheduler switch
runnable transition
wakeup delay
```

A procfs context-switch count can be useful contextual information.

It must not be represented as if it were an exact wakeup count.

Prefer semantics such as:

```text
ContextSwitches
```

for the procfs counters.

Later, a scheduler/eBPF source can provide:

```text
WakeupEvent
SchedulerSwitchEvent
WakeupDelay
```

The source implementation may change.

The Ryuk domain meaning must remain correct.

---

# 9. Collection Must Be Cost-Aware

A collector should not blindly read every expensive procfs file on every tick.

Instead, the runtime should have an observation plan.

Conceptually:

```text
ObservationPlan

CPU
    cadence: frequent

RSS
    cadence: frequent

PSS
    cadence: slower

IO
    cadence: moderate

scheduler
    event-driven
```

The important property is:

> disabling or changing a metric must change the work Ryuk performs.

A configuration that only suppresses a line from the final report is not a real collector configuration.

---

# 10. Sampling Loop

The existing absolute-deadline idea is good and should be preserved.

Avoid:

```rust
loop {
    sample();
    sleep(interval);
}
```

because it accumulates work and scheduling drift.

However, also avoid blindly executing a burst of samples when the process falls behind schedule.

The runtime must explicitly decide what happens when:

```text
expected sample time:
12:00:01
actual sample:
12:00:04
```

Do not pretend the missing observations existed.

Record the timing gap.

The profiler should know:

```text
sample delayed
sampling gap
suspend/resume gap
```

when appropriate.

---

# 11. Long-Running Runtime

Do not make the CLI command own the entire profiling architecture.

Eventually the structure should resemble:

```text
ryuk CLI
   │
   ▼
runtime / session
   │
   ├── collectors
   ├── event sources
   ├── storage
   └── analysis
```

The runtime should be able to keep a target attached for:

```text
seconds
minutes
hours
days
weeks
```

without changing its fundamental architecture.

A finite duration is a CLI convenience, not a core architectural assumption.

---

# 12. Memory Must Be Bounded

Never allow:

```rust
Vec<Observation>
```

to grow indefinitely for the normal profiler path.

Ryuk must use bounded hot memory.

Conceptually:

```text
collector
    ↓
bounded in-memory buffer
    ↓
flush/chunk
    ↓
storage
```

If storage cannot keep up:

```text
drop or aggregate low-value telemetry
```

before allowing memory to grow without bound.

Rare events should be protected more strongly than repetitive samples.

---

# 13. Storage Is Part of the Profiler

Storage is not merely a Phase 2 add-on.

A profiler that cannot preserve long-term history is only a sampler.

Ryuk storage must eventually support:

* bounded disk usage
* bounded hot memory
* batched writes
* compression
* chunked records
* retention policies
* downsampling
* pruning
* crash recovery
* versioned on-disk formats
* graceful disk-full behavior

Think in tiers:

```text
HOT
recent high-resolution observations

      ↓

WARM
recent persisted history

      ↓

COLD
older downsampled summaries
```

The exact retention periods are configuration decisions.

The architectural principle is not optional.

---

# 14. Chunk Storage

Do not assume one database row per observation forever.

Prefer chunk-oriented storage when practical:

```text
Chunk
├── format version
├── start timestamp
├── end timestamp
├── observations
├── encoding
└── integrity information
```

Chunking provides:

* fewer database transactions
* better compression
* sequential reads
* easier pruning
* better storage locality

The storage implementation may use `redb`, but Ryuk must never become a "redb application."

The profiler's model comes first.

---

# 15. Process Identity

A PID alone is never a sufficient process identity.

At minimum:

```text
(pid, start_time)
```

must remain attached to the observation session.

The current start-time verification is good groundwork.

Longer term, use appropriate Linux process handles such as pidfds where useful.

Never attach telemetry from a recycled PID to the previous process's history.

---

# 16. Process Lifecycle

The runtime must explicitly understand:

```text
attach
exec
exit
PID reuse
```

Threads should be treated separately from child processes.

Default semantics should remain:

> one target process/thread group

Do not silently become a recursive process-tree profiler.

Descendant tracking can be an explicit future feature.

---

# 17. Thread Data

Do not collect detailed per-thread metrics by default.

A process with hundreds of threads can explode the data volume.

Prefer:

```text
default:
    process-level observation
```

and later:

```text
on demand:
    thread-level observation
```

or:

```text
anomaly-triggered:
    temporary detailed thread observation
```

---

# 18. Kernel / Linux Capability Degradation

Ryuk is Linux-first.

Features should degrade gracefully.

For example:

```text
procfs available
eBPF unavailable
PSS unavailable
permission denied
```

should be represented explicitly.

Do not make an optional advanced source a requirement for basic profiling.

Conversely, do not fabricate eBPF-quality information from a weaker source.

The report should make the data source visible.

---

# 19. eBPF Boundary

All eBPF-specific implementation details must remain behind a collection boundary.

The rest of Ryuk should not need to know whether scheduler data came from:

```text
procfs
eBPF
perf
```

The domain should describe what was observed.

For example:

```text
WakeupEvent
```

rather than:

```text
AyaWakeupEvent
```

Aya belongs in the collector layer.

---

# 20. eBPF Event Loss

eBPF is not automatically zero-overhead or lossless.

Every event source must account for:

```text
event volume
buffer capacity
backpressure
dropped events
userspace lag
```

If events are lost, Ryuk must say so.

Never silently turn:

```text
unknown
```

into:

```text zero
```

A lost telemetry period is evidence about the profiler, not evidence about the target.

---

# 21. Observer Effect Budget

Treat Ryuk's own disturbance as measurable engineering data.

Eventually Ryuk should be able to benchmark:

```text
target baseline
vs
target while Ryuk observes
```

Measure things such as:

```text
target CPU
target wakeups
target scheduling behavior
Ryuk CPU
Ryuk memory
Ryuk wakeups
Ryuk disk I/O
```

Do not promise literal zero overhead.

The engineering goal is:

> **negligible disturbance for the workload being observed.**

---

# 22. Scheduler and Wakeup Profiling

This is one of Ryuk's important differentiators.

The eventual model should support questions such as:

```text
How often does this process wake?

How long after becoming runnable does it actually run?

How much CPU time does it consume?

How much scheduling delay accumulates?

Does this behavior change overnight?

Does wakeup frequency slowly increase?

Does the process remain "idle" but wake hundreds of times per second?
```

These require event-oriented scheduler data.

Do not reduce the scheduler story to:

```text
voluntary_ctxsw + nonvoluntary_ctxsw
```

That is a different measurement.

---

# 23. Analysis Comes After Evidence

Statistics, anomaly detection, baselines, comparisons, and thresholds are useful.

They should consume stored observations.

They should not define what the profiler records.

Prefer:

```text
raw observations
      ↓
derived metrics
      ↓
analysis
```

not:

```text
sample
      ↓
immediately discard evidence
      ↓
store only "peak CPU"
```

---

# 24. Ryuk Should Describe, Not Judge

Avoid language such as:

```text
bad
worse
problematic
unhealthy
bad process
```

unless the user explicitly asks for a rule-based threshold and the system is simply reporting whether that rule was crossed.

Prefer:

```text
CPU increased 17%
wakeups increased 42%
RSS grew by 85 MiB
P99 wakeup delay increased from X to Y
```

Ryuk provides evidence.

The user decides what that evidence means.

---

# 25. Storage Retention Philosophy

Not every byte deserves equal retention.

A useful future strategy:

```text
recent:
    highest resolution

older:
    progressively downsample

rare events:
    retain longer

anomalies:
    retain longer

session metadata:
    retain longest
```

A normal repetitive sample can be discarded or aggregated.

A rare scheduler event may be much more valuable.

---

# 26. Failure Policy

Ryuk's failure hierarchy should be:

```text
target health > telemetry completeness
```

Examples:

### Collector falls behind

Lose low-value telemetry.

### Disk is full

Stop writing, keep bounded in-memory data if possible, continue observing.

### eBPF buffer overflows

Record telemetry loss and continue.

### Target exits

Finalize the session cleanly.

### PID is reused

Stop the old session immediately.

### Ryuk crashes

Target continues normally.

The profiler must never become a dependency of the target.

---

# 27. Current PLAN.md Needs Reinterpretation

The existing plan contains useful work, but it currently puts too much emphasis on:

* alerts
* threshold exit codes
* log correlation
* baselines
* lineage trees
* themed reports

before the core observation/storage model is finished.

Do not implement these simply because they appear in the plan.

The order should be driven by the fundamental profiling architecture.

The agent must not treat `PLAN.md` as permission to build every planned feature.

---

# 28. Features That Are Explicitly Later

Do not implement these merely because they were discussed:

```text
comparison
baselines
log correlation
SIGUSR1 hooks
family trees
child-process tracking
OOM classification
TUI
Death Note theming
shell completion polish
```

First make the observation engine correct.

---

# 29. Suggested Architectural Direction

The exact crate structure can evolve.

A reasonable direction is:

```text
ryuk/
├── crates/
│   ├── ryuk-core
│   ├── ryuk-collect
│   ├── ryuk-runtime
│   ├── ryuk-storage
│   └── ryuk-cli
```

Later:

```text
ryuk-ebpf
ryuk-report
ryuk-tui
```

can appear when justified.

Do not create crates merely to satisfy a diagram.

Split by responsibility.

---

# 30. Dependency Philosophy

Dependencies must serve the architecture.

Do not add:

```text
redb
aya
ratatui
```

to production code merely because they are planned.

Likewise, do not keep a dependency boundary solely because an earlier plan mentioned it.

Every dependency should have a clear reason.

Prefer modern Linux-native interfaces and keep direct unsafe/syscall code isolated.

---

# 31. Testing Philosophy

Ryuk requires more than unit tests.

Tests should cover:

```text
short-lived process
long-running process
process exit
PID reuse
exec
CPU burner
memory growth
many threads
I/O activity
wakeup-heavy workload
sleepy workload
event storms
storage pressure
disk full
telemetry loss
suspend/resume
```

Most importantly:

> Test the profiler's own overhead.

A profiler that is "correct" but materially changes the thing being measured is not correct enough.

---

# 32. Definition of Done

A feature is not done merely because:

```text
cargo test
cargo clippy
cargo fmt
```

are green.

Those are baseline requirements.

A profiler feature is done when:

1. The observation semantics are correct.
2. The implementation has bounded cost.
3. Failure behavior is explicit.
4. The measurement source is documented.
5. Missing information is distinguishable from zero.
6. Long-running behavior has been considered.
7. The target process cannot be harmed by telemetry failure.
8. Tests cover the relevant lifecycle and failure cases.
9. Human-facing output goes through `ui`, and piped output carries no
   escape sequences.

---

# 33. Red Flags for Agents

Stop and reconsider when you see yourself writing:

```rust
Vec<Observation>
```

that grows forever.

Or:

```rust
sleep(interval)
```

as the main long-running scheduler.

Or:

```rust
wakeups = voluntary_ctxsw + nonvoluntary_ctxsw
```

and calling it an exact wakeup metric.

Or:

```rust
if watcher_disabled {
    don't print it
}
```

while the collector still reads it.

Or:

```rust
fallback_value = 4096
```

when the real value is unknown.

Or:

```text
sample → calculate metric → discard evidence
```

Or:

```text
CLI command
    └── owns entire profiler runtime
```

Or:

```text
more features = better Ryuk
```

Ryuk's quality comes from **measurement correctness and restraint**, not feature count.

---

# 34. The One-Sentence Mental Model

When making an architectural decision, remember:

> **Ryuk is a very quiet witness that stays beside one Linux process for a long time and remembers what happened.**

Everything else follows from that.

---

# 35. Immediate Guidance for Work on the Current Code

The current Phase 1 code does not need to be discarded.

Treat it as experimental groundwork.

Before expanding the feature set, revisit these foundations:

```text
1. Replace tick-only time with real monotonic timestamps.

2. Rework RawSample/Observation around raw evidence rather than
   only per-tick deltas.

3. Rename the procfs context-switch metric so it is not
   represented as an exact wakeup count.

4. Make collection cost follow the requested metrics.

5. Move the sampling/runtime responsibility out of the CLI layer
   when the runtime becomes long-lived.

6. Replace unbounded Vec history with a bounded ingestion pipeline.

7. Design storage around chunking, retention, compression,
   pruning, and bounded resource usage.

8. Make metric availability explicit.

9. Preserve PID identity and lifecycle correctness.

10. Only after these foundations are correct should advanced
    analysis and presentation features expand.
```

Do not optimize the existing architecture merely to avoid changing it.

The goal is to make the architecture match Ryuk.

---

# 36. Presentation Culture

Ryuk is a precision instrument. Its output should read like one.

This section governs everything a human reads: `watch`, `report`, `list`,
`attach`, `detach`, `diff`, `timeline`, and the TUI.

The shared implementation lives in `crates/ryuk-cli/src/ui.rs`. Use it. A
second byte formatter or a second hand-rolled escape sequence is a bug, not a
style choice.

## 36.1 Zero Naked Bytes

Never print a raw integer byte count.

```text
wrong:  memory rss  first 17543168   peak 17805312
right:  RSS   16.7 MiB   peak 17.0 MiB   growth -0.35% (-60.0 KiB)
```

Use `fmt_bytes`, `fmt_bytes_f64`, and `fmt_signed_bytes`. Format growth as
both a percentage and an absolute delta: the percentage says how much
relative to the baseline, the absolute says how much anyone cares about, and
for a large process those two disagree often enough that dropping either
misleads.

## 36.2 Zero Naked Epoch Seconds

Never print a raw Unix timestamp or a raw float of seconds.

```text
wrong:  interval    wall 1790303308..1790303359 UTC
right:  Span      51s (51 samples)  •  2026-09-25 02:28:28 UTC
```

Use `fmt_civil_time` for an instant and `fmt_duration` for a span.

## 36.3 Semantic Color

Color is meaning, never decoration, and never a verdict.

| Meaning | Style |
|---|---|
| identity: PIDs, comm, selection | `Style::Identity` (cyan) |
| healthy or running: bound, live, clean | `Style::Good` (green) |
| memory: RSS, PSS | `Style::Memory` (purple) |
| a caveat worth reading | `Style::Caveat` (amber) |
| loss, corruption, an error | `Style::Loss` (red) |
| labels, rules, paths, subtitles | `Style::Muted` (slate) |

**Color must never declare a number good or bad.** This is §24 in a
palette. A memory increase is not a fault and a memory decrease is not an
achievement; painting growth red tells the reader what to think, which is the
profiler's job declined. Color a delta by *direction* — increase reads as
attention (identity), decrease recedes (muted) — and reserve red for loss.
`ryuk diff` is where this rule is easiest to get wrong.

Never invent a color outside the palette. Adding a meaning to `Style` is a
deliberate act; scattering escape codes through a printer is how output stops
being consistent.

## 36.4 TTY and `NO_COLOR` Discipline

A pipe must receive plain text.

```text
ryuk list | grep kcd
ryuk report | jq
```

Color is decided once, in `ui::enabled`: stdout is a terminal, `NO_COLOR` is
unset, and `TERM` is not `dumb`. Escape codes are added only at the point of
printing, so a redirected stream is plain text with no stripping pass.

`NO_COLOR` disables **color only**. Symbols — `✔`, `●`, `─`, `≈`, `μ` — stay,
because they carry meaning that survives a pipe and `grep` handles them fine.
Overriding a color convention to also suppress glyphs would be surprising.

Two audiences, two contracts:

```text
human:  ryuk report    formatted, colored, sectioned
machine: ryuk export   raw JSON, integers, no units, no escapes
```

Never run machine output through `ui`. A JSON consumer must not have to strip
`MiB` out of a byte count. This boundary is enforced by a test.

## 36.5 Absence Is Still Absence

Formatting must not invent certainty. `ui::unavailable(why)` states what was
not collected and why.

```text
wrong:  ctxsw       0.0/s
right:  Ctx switch  unavailable (not collected, or no usable interval)
```

This is §3.5 again. A formatted zero and a formatted absence must never look
alike, and neither may read as the other.

# Final Rule

When choosing between:

```text
the implementation that is easiest to code now
```

and:

```text
the implementation that preserves Ryuk's long-term observation model
```

choose the second.

Ryuk is not trying to be clever.

It is trying to **remember accurately without getting in the way**.

