#!/usr/bin/env bash
# Measure what ryuk costs its target, and print the raw runs.
#
# A thin wrapper around the `observer_effect` benchmark test. The test is
# `#[ignore]`d in the default suite so `cargo test` stays fast — but a
# measurement nobody runs is a comment, so this exists to make running it a
# single command, and to name the environment the numbers came from.
#
#   scripts/bench-observer-effect.sh                 # 5 reps, 1.5s windows
#   RYUK_BENCH_REPS=15 scripts/bench-observer-effect.sh
#   RYUK_BENCH_FIXTURES=cpu,threads scripts/bench-observer-effect.sh
#
# Deliberately unprivileged: nothing here needs root, and a measurement that
# required privilege would not describe the common case. The eBPF scheduler
# source is therefore absent from these numbers — they cover procfs
# collection only, which is stated in the output.

set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$root"

echo "environment"
echo "  kernel:     $(uname -r)"
echo "  machine:    $(uname -m)"
echo "  cpus:       $(nproc 2>/dev/null || echo '?')"
echo "  clk_tck:    $(getconf CLK_TCK 2>/dev/null || echo '?')"
if [ "$(id -u)" -eq 0 ]; then
  echo "  privileges: root (the eBPF scheduler source may load)"
else
  echo "  privileges: unprivileged (no eBPF scheduler source)"
fi
echo

# `--test-threads=1` because the fixtures compete for CPU with each other;
# running them concurrently would measure scheduler contention instead of
# the profiler.
exec cargo test \
  -p ryuk-cli \
  --features tui \
  --test observer_effect \
  -- --ignored --nocapture --test-threads=1 "$@"
