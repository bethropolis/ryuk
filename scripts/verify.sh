#!/usr/bin/env bash
# What this script verifies, and what it does not.
#
# The honest summary: this exercises three FEATURE COMBINATIONS of the
# workspace on ONE kernel. It is not a kernel matrix, and the previous name
# ("check-linux-matrix") implied a breadth of kernel coverage it never had —
# no other kernel was booted, no other distribution was tried, and no
# architecture other than the host was built. A name is a claim about what
# was checked, and this one was making a claim the script did not keep.
#
# What it does check:
#
#   1. the workspace with default features
#   2. the workspace with the eBPF scheduler feature on
#      (this compiles the BPF program with clang and runs the loader tests,
#       which skip themselves without privileges — see below)
#   3. the workspace with all features
#   4. clippy with warnings denied, both feature sets
#   5. rustfmt, and whitespace errors
#
# What it does NOT check, and cannot:
#
#   * eBPF attach or event flow on a real kernel. Loading BPF needs
#     CAP_BPF/root; the privileged tests skip themselves and say so. A green
#     run here means the program compiles and the unprivileged paths pass —
#     not that a tracepoint ever fired.
#   * The tracepoint ABI on a live kernel. The runtime cross-check needs
#     read access to tracefs and reports "not checked" without it.
#   * Behaviour on any other kernel, architecture, or distribution.
#
# For the benchmark, which is deliberately not in here because it takes
# minutes: scripts/bench-observer-effect.sh

set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$root"

step() { printf '\n=== %s ===\n' "$1"; }

step "workspace tests, default features"
cargo test --workspace

step "workspace tests, eBPF feature (compiles the BPF program)"
cargo test --workspace --features ryuk-cli/ebpf

step "workspace tests, all features"
cargo test --workspace --all-features

step "clippy, default features"
cargo clippy --workspace --all-targets -- -D warnings

step "clippy, all features"
cargo clippy --workspace --all-targets --all-features -- -D warnings

step "rustdoc"
cargo doc --workspace --no-deps

step "rustfmt"
cargo fmt --all -- --check

step "whitespace"
git diff --check

printf '\nAll checks passed on kernel %s, %s.\n' \
  "$(uname -r)" \
  "$([ "$(id -u)" -eq 0 ] && echo 'with root (privileged eBPF paths active)' || echo 'unprivileged (eBPF attach and tracefs ABI checks skipped)')"
