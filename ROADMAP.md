# Ryuk Roadmap

Status as of the last completed stage: **Stage D fully shipped; E/F/G/H/I partially shipped.**
All shipped work passes `./scripts/verify.sh` (fmt + clippy + test matrix).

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
- [ ] Thread filtering in TUI (select thread → highlight evidence) — pending
- [ ] Scheduler view as dedicated panel (currently folded into evidence ledger) — pending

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
- [ ] Full exit-code contract tests (0/1/2/3/4)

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

## Priority order for remaining work

1. **G2/G3** anomaly-triggered evidence preservation + adaptive sampling
2. **H2–H4** TUI trend/experiment views
3. **I** extended JSON + CI summary + exit-code tests
4. **E5** scheduler waterfall (only if storage shape decision lands)

## Commit discipline

One commit per bullet-group, in stage order, each ending with full
`./scripts/verify.sh` (fmt + clippy + full test matrix). No `--no-verify`,
no force push. If a feature requires breaking the Evidence/Raw/Human-interpretation
separation (§35), stop rather than silently violate it.