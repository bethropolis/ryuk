# Ryuk Roadmap

Status as of the last completed stage: **Phases 0–I implemented and verified; Stages A–I shipped except the explicitly deferred items below.**
All shipped work passes `./scripts/verify.sh` (fmt + clippy + test matrix).
Work proceeded Phase 0 → G → H → I → E, one verified commit per increment; see "Implementation plan" for the rationale and settled decisions.

## Legend

- `[x]` shipped and verified
- `[~]` partially shipped (core present, follow-ups remain)
- `[ ]` not yet started (explicitly deferred or genuinely pending)

## Stage A — identity foundation

- [x] Program/workload identity (`program`, `workload_id`)
- [x] Program version (opaque string, no semantic parsing)
- [x] Custom display name (never overwritten)
- [x] User-defined tags (normalized, deterministic order)
- [x] Run metadata model (`RunIdentity`, `Attributed`, `Source`)
- [x] `RunRef` resolver (one grammar, deterministic recency, explicit ambiguity)
- [x] Metadata persistence + migration (`SessionMeta.identity` with serde defaults)
- [x] Catalog display + `Candidate` impls
- [x] `report`/`timeline`/`export`/`diff` consume `RunRef`

## Stage B — run management and metadata

- [x] `ryuk run` (launches workload, reaper thread, same machinery)
- [x] `ryuk attach` / `daemon` (background observer)
- [x] `ryuk detach`
- [x] Metadata discovery hooks (`RYUK_PROGRAM/VERSION/EXPERIMENT/TAGS`, argv0, git, kernel)
- [x] Precedence: explicit CLI > discovery > process > generated
- [x] Run groups / experiments (by name, reference not copy)
- [x] Known-good/known-bad conventions (as tags)
- [x] `ryuk annotate` (metadata-only edits, never sample chunks)
- [x] `ryuk list` unified ledger (stored + live, filters, pasteable refs)
- [x] Better `report` (outcome, bounded span, events, environment)
- [x] Better `diff` (provenance + comparability + confidence)

## Stage C — comparison intelligence

- [x] Comparability (structured checks + qualitative stance)
- [x] Confidence (per-metric, not one opaque score)
- [x] Provenance diff (identity + measurement context)
- [x] Divergence regions (run-relative bucketing, ranked, per-metric deltas)
- [x] Episodes (via divergence + anomaly feed)
- [x] Better `diff` output

## Stage D — investigation TUI

- [x] Shared timeline coordinate (cursor index over points)
- [x] Crosshair (line on both charts + readout)
- [x] Range selection (`v`, shift-click, per-chart means)
- [x] Minimap (whole-run shape + viewport brackets)
- [x] Zoom (`[`/`]`, fractional viewport)
- [x] Bookmarks/notes (storage + CLI + TUI markers/jump/pin)
- [x] Episode/divergence navigation (`b` baseline, `g` cycle)
- [x] Notes overlay draft

## Stage E — scheduler investigation

- [x] Thread table (per-thread paired delays + max)
- [x] Coverage explanation (coverage/loss/unpaired in report + evidence ledger)
- [x] Event loss explanation (lost events stated where totals are)
- [x] Scheduler-focused comparison (wakeups/p99/p50 in `diff`)
- [ ] Scheduler waterfall (§18.2) — **deferred**: requires persisted per-event offsets not currently stored; fabricating timeline glyphs is rejected. Would need a new storage shape (retention cost). Revisit with explicit review.
- [x] Thread filtering in TUI — click a thread row to highlight it; other rows recede; click again to clear.
- [x] Scheduler view as dedicated panel — per-thread P50/P99 and share of paired delays from persisted `delays_nanos`; per-thread detail is stated unavailable while streaming, never zero-filled.

## Stage F — live investigation

- [x] Live `RunRef` (`report live` renders observer; metrics deferred until finalize)
- [x] `diff` involving `live` refuses early with guidance
- [x] Live-vs-baseline TUI — `5` opens a Compare view; live runs compare over the elapsed stretch both sides observed, with coverage stated
- [x] `export live` — streams the socket window, records its coverage explicitly
- [x] Live session as non-baseline until finalized — enforced by absence of monotonic anchors

## Stage G — adaptive evidence

- [x] Capture profiles (`light`/`balanced`/`scheduler`/`evidence`/`forensic`)
- [x] Overhead-aware capture (profiles resolve to real `ObservationPlan` work)
- [ ] Anomaly-triggered evidence preservation (preserve surrounding window) — pending
- [ ] Adaptive sampling driver — pending (needs anomaly thresholds from H)

## Stage H — history intelligence

- [x] `ryuk trend` (per-program metric trend + change points)
- [x] `ryuk similar` (cosine similarity over coarse fingerprint)
- [ ] TUI trend view (version/program history, trend bands, change points)
- [ ] Fingerprints (normalized lossy shape vector, stable hash)
- [ ] Run groups/experiments UX (TUI)
- [ ] Lineage (explicit parent/child, never inferred)

## Stage I — automation

- [x] `ryuk check` (threshold-gated, exit 3 on violation)
- [x] Regression policies (CPU/RSS/wakeup/latency thresholds, configurable)
- [x] JSON output (`check --json`)
- [x] `--json` on `diff` (shipped)
- [x] `--json` on `report` (shipped)
- [ ] CI-friendly summary with provenance/quality section
- [ ] Full exit-code contract tests (0/1/2/3)

## Explicitly deferred (by decision, not oversight)

- Death Note theming, extra themes, pixel mode (rabbit holes, §48)
- Fuzzy matching (simple substring is enough first)
- Full dependency list, legacy migration (deferred)
- Cloud-first architecture (anti-goal)
- Configuration explosion (anti-goal)

## Known non-blocking caveats

- Two parallel-load test flakes: `scheduler_event_storm_keeps_summary_bounded` and `attach_list_and_detach_manage_a_background_observer` finalize timeout. Both pass alone and on retry.
- Workspace version still `0.1.0` (release decision).
- `SessionMeta.is_live()` hardcoded `false`; liveness owned by trackers.
- `render_charts` takes full `UiState` (cosmetic refactor pending).

## Planning findings: three "shipped" items have real gaps

A code survey during planning found that three items marked `[x]` are not
actually complete. These are Phase 0 work — repair before building on them,
because each one is a dependency of a remaining stage.

- **Capture profiles** (`cli/watch.rs:1700`, `apply_profile`) write watcher
  names `rss` and `pss`. Those are not `ObservationPlan` names — the valid
  names are `cpu`, `memory`, `context-switches`, `io`, `scheduler`
  (`core/plan.rs:34-47`). Consequences: `memory` is never enabled by any
  profile; `pss` enables nothing; and `watch` re-validates watchers
  *after* applying the profile, so every `--profile` on `watch` exits 1.
  There are no tests for profiles. Stage G1 is therefore not done.
- **`trend` / `similar`** (`cli/trend.rs`, `cli/similar.rs`) have no tests.
  `similar.rs:86` prints a literal `0%? placeholder irrelevant`; comments
  describe 8-bucket fingerprints while the code computes three scalars;
  without an explicit `--store` every reading is absent. H1 must start by
  extracting a real fingerprint, not by adding a TUI on top.
- **`check`** (`cli/check.rs`): `latency_threshold_ms` is declared and
  never read; the "Wakeups" row is the procfs context-switch proxy
  (AGENTS.md §8 forbids calling it a wakeup count); exit 3 is a magic
  literal and exit 4 is documented but unused; `--json` has no version,
  identity, or provenance. No test asserts exit 2, 3, or 4 anywhere.

## Implementation plan

One commit per bullet group, in the order below. Every increment ends with
a full `./scripts/verify.sh` (fmt + clippy + full test matrix). No
`--no-verify`, no force push. Do not start a later phase while an earlier
one has an open correctness gap.

### Phase 0 — repair the foundation (start here)

1. Fix `apply_profile`: emit only valid watcher names, derive PSS/I/O
   cadence from the profile explicitly (not from flag defaults), and
   honour "explicit flags override the profile". Add tests asserting
   `interval_ms` **and every `ObservationPlan` field** for all five
   profiles across `watch`, `run`, `attach`, `daemon`.
2. [x] Clean `trend`/`similar`: remove the placeholder, correct stale
   comments, state clearly when `--store` is missing, add CLI tests.
   Also fixed catalog discovery: `--store` names the redb file, but both
   commands passed that file to `SessionCatalog::discover` (a directory),
   so every `--store <file>` invocation exited 2.
3. [x] Name exit codes and drop exit 4 from the documentation (decision
   below): `EXIT_THRESHOLD = 3`; `check` uses the constant instead of a
   magic literal. Contract tests follow in I2.

### Phase G — adaptive evidence (roadmap priority 1)

Dependency order is deliberate: policy → recording → storage → cadence.

1. [x] **G1 — anomaly policy** (`ryuk-analysis`): `AnomalyPolicy` with
   named fields and `StreamingDetector` over `RawSample` using
   `RollingStats`. Absent metrics stay absent; a step from a constant
   baseline reports a relative jump with no fabricated z-score. Pure
   and unit-tested. Resolves the "needs thresholds from H" note.
2. [x] **G2 — runtime recording**: opt-in detector seam on `Session`;
   each fresh sample is evaluated and excursions become named
   `SessionEvent::AnomalyDetected` events, reaching both the report and
   live viewers through the existing event paths. An emission cooldown
   bounds the event count, and markers name samples lost to backpressure
   so a surrounding window is never implied complete. Enabled by the
   `evidence`/`forensic` profiles or `RYUK_ANOMALY_DETECTION`. No
   collection change yet.
3. [x] **G3 — evidence preservation** (decision below):
   `SessionMeta.evidence_ranges` (serde default) with monotonic bounds,
   name, and reason; the detection policy names seconds before/after an
   excursion; retention keeps whole chunks overlapping a range even when
   old or over budget; ranges visible in `report`, `timeline`, and the
   TUI evidence ledger. No extra samples are collected.
4. [x] **G4 — adaptive driver**: `AdaptivePolicy` with explicit dense
   cadence, hold, and a run-wide dense-tick cap; `EventEngine::set_interval`
   keeps the timer periodic when cadence changes; gap detection and
   end-arming use the interval actually in force; each switch is recorded
   as a profiler-side `CaptureModeChanged` event. Enabled by the
   `evidence`/`forensic` profiles or `RYUK_ADAPTIVE`. Observer effect
   remains measured, never threshold-invented; the existing
   `scripts/bench-observer-effect.sh` reports it separately.

Acceptance (guide §19/§20): normal workloads stay cheap; suspicious
regions get richer evidence without forcing maximum cost for a whole
run. Never turn this into a hidden always-on expensive profiler.

### Phase H — history intelligence (priority 2)

1. [x] **H1 — fingerprints**: `ryuk_analysis::Fingerprint` — eight
   elapsed-time buckets of CPU/RSS with absent metrics preserved and a
   stable FNV-1a digest; `ryuk similar` uses it and gains `--json` v1.
   Fixed a lock bug where the selected store handle was held open so
   every fingerprint failed. Tests for determinism, differing shape,
   and absence.
2. [x] **H2 — TUI trend view** (`6`): `TrendData` built from the catalog
   on view switch with bounded per-run reads, chronological order, and
   the CLI's >20% change-point rule. Renders `—` for absent sample
   columns and says why. Snapshot added.
3. [x] **H3 — experiment UX**: the navigator shows `exp:<name>` in the
   identity line and `e` cycles a name filter. A view over catalog
   references only — no session data is copied into groups (guide §14).
4. [x] **H4 — lineage**: deferred by decision (AGENTS.md §28 lists family
   trees as explicitly later); rationale recorded below.

Acceptance (guide §18): a long history becomes searchable and
explainable, not a pile of sessions.

### Phase I — automation (priority 3)

1. [x] **I1 — `check` correctness**: P99 latency row from recorded
   `SchedulerSummary.p99_nanos`; context-switch row named honestly, not
   "Wakeups"; evaluated (previously no-op) latency threshold; `--json`
   v2 with `format_version`, run labels, and a quality section.
2. [x] **I2 — exit-code contract tests**: assert 0/1/2/3 across
   representative commands; exit 4 is absent from the contract.
3. [x] **I3 — CI-friendly summary**: text and JSON both state the
   comparability stance and checks beside the threshold rows. Local
   gate only; no hosted service and no CI YAML.
4. [x] **I4 — JSON consistency**: `format_version` on `report`/`diff`;
   `report live --json` fails explicitly instead of silently printing
   the human dossier.

Acceptance (Stage I in the guide): a local regression gate without a
hosted service.

### Phase E — scheduler leftovers (lower priority)

1. **E-a — dedicated scheduler view**: use the already-persisted
   `SchedulerThreadSummary.delays_nanos` for per-thread P50/P99 and
   share of total. `SchedulerSnapshot` has no per-thread data, so say
   "unavailable while streaming" — do not zero-fill. Add a `View::Scheduler`
   snapshot (none exists today).
2. **E-b — thread selection**: hit regions + keyboard, highlight
   evidence, clamp selection on reload. Colour by identity, never by
   good/bad verdict (AGENTS.md §36.3).
3. **E5 — scheduler waterfall**: stays deferred. It needs persisted
   per-wakeup offsets — a new storage shape with real retention cost.
   Revisit only with an explicit decision.

## Review-derived fixes (2026-11-22)

The historical static review in `REVIEW.md` was re-validated against the
current tree. Each fix below landed as its own verified commit; the full
finding-to-commit table is at the top of `REVIEW.md`.

- `429708c` — duration forwarding, `check` catalog paths, single error prefix
- `94945ca` — cumulative live drop accounting and EINTR handling
- `612be28` — prune commit/counters and per-boot payload budgets
- `9f234ad` — cross-boot diff scope, multi-file catalog reads, trend formatting
- `f97020a` — absent metrics stay absent in divergence, window, and procfs
- `1ed7992` — `check` latency threshold in absolute milliseconds (JSON v3)
- `3e1b956` — CLI/TUI interaction, live identity, chart rendering, shared formatting
- `a1a3c3f` — build-time constant check, tracepoint ABI check, tick reconciliation, fingerprint scaling
- `ad871a8` — explicit `ryuk store prune` with protected live files
- `230dc9b` — producer `CLK_TCK` recorded in `SessionMeta`

Deferred items from the review were not silently absorbed: scheduler
waterfall still needs a new persisted event shape, and lineage/family trees
remain explicitly later (AGENTS.md §28).

## Modularization pass (2026-11-22)

Executed `REVIEW.md` from start to finish as verified, commit-sized steps.
The public `lib.rs` re-exports stayed stable; every step passed
`./scripts/verify.sh`.

- `6b86a52` — one nearest-rank percentile and one delay-bucket classifier
- `b400f31` — shared civil-date and note-offset formatting
- `6bd4533` — capture profiles resolved from `ryuk-core::plan`
- `f57506e` — one boot-scoped session range reader
- `20fb1f9` — one authority for whether an observer is alive
- `4c5b609` — CLI integration tests in one binary with modules
- `9f2a1b1` — CLI target/identity/profile split out of `watch`
- `a12c116` — `cli/observe/{live,scheduler,records,report}` split
- `267ef78` — `cli/control/{attach,daemon,detach,list,process}` split
- `0f4686f` — runtime `cancel`, `pipeline`, `delays`, `events`
- `b7427fe` — storage `error`, `session`, `scheduler_summary`
- `0946799` — redb `mod`, `chunks`, `prune`, `records`
- `b02e445` — collector `clock` and `inspect`
- `5ea86ad` — redb integration tests in one binary with modules
- `140ecd1` — TUI `actions`, `input`, `terminal`, `app_tests`
- `9a32a48` — TUI `ui_state/{hitmap,overlay}`
- `62a9ea7` — TUI `ui/charts/{minimap,series}` with shared overlays
- `75b8a6b` — watch report figures come from `ryuk_analysis::summarize`
- `8f17dff` — TUI tests split by concern
- `ccada58` — TUI `app/{live,overlays,baseline}` split (loop stays in `mod.rs`)

Deliberately kept whole (cohesive production code, test-heavy): `sink.rs`,
`broadcaster.rs`, `comparability.rs`, `identity.rs`, `runref.rs`,
`live.rs`, `tidfilter.rs`, `ebpf.rs`, `engine.rs`, and `tracefs.rs`.
`report.rs`/`diff.rs` were left as single modules; the review marked their
human/JSON split as conditional on further growth.

## Decisions settled during planning

- **Exit 4**: drop it from the documented contract. Only 0/1/2/3 are
  real; name exit 3 `EXIT_THRESHOLD`. (No code uses 4 today.)
- **Evidence ranges**: store them in `SessionMeta`; retention consults
  metadata and keeps whole chunks that overlap a range. No second chunk
  table.
- **Lineage**: defer. AGENTS.md §28 lists family trees as explicitly
  later; do not add explicit parent/child yet, and never infer it from
  version numbers (guide §34).
- **Workspace version**: still open — decide at a release boundary, not
  mid-phase.

## Commit discipline

One commit per bullet-group, in stage order, each ending with full
`./scripts/verify.sh` (fmt + clippy + full test matrix). No `--no-verify`,
no force push. If a feature requires breaking the Evidence/Raw/Human-interpretation
separation (§35), stop rather than silently violate it.