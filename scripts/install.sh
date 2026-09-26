#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$root"

if ! command -v cargo >/dev/null 2>&1; then
    printf '%s\n' 'install.sh: cargo is required' >&2
    exit 1
fi

home=${HOME:-}
if [[ -z "$home" && -z ${RYUK_INSTALL_DIR:-} ]]; then
    printf '%s\n' 'install.sh: HOME or RYUK_INSTALL_DIR is required' >&2
    exit 1
fi

install_dir=${RYUK_INSTALL_DIR:-"$home/.local/bin"}
target_dir=${CARGO_TARGET_DIR:-"$root/target"}
binary="$target_dir/release/ryuk"

cargo build --release --all-features --bin ryuk

mkdir -p "$install_dir"
temporary=$(mktemp "$install_dir/.ryuk.XXXXXX")
cleanup() {
    rm -f "$temporary"
}
trap cleanup EXIT

install -m 0755 "$binary" "$temporary"
mv -f "$temporary" "$install_dir/ryuk"

printf 'Installed ryuk to %s\n' "$install_dir/ryuk"
