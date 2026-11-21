//! Compile the scheduler eBPF program when the `ebpf` feature is on.
//!
//! Without the feature this script is a no-op: unprivileged builds
//! need neither aya nor a C toolchain. With it, `clang -target bpf`
//! compiles `ebpf/sched.bpf.c` into `$OUT_DIR/sched.bpf.o`, which the
//! loader embeds via `include_bytes_aligned!`. A missing or failing
//! clang fails the build loudly — a silently absent object file would
//! fake the feature.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Read the tid-filter capacity out of the C source so the C file stays the
/// single source of truth.
///
/// The C program reports coverage against this number, and the Rust side
/// reports the same one. Hand-maintaining two copies is exactly the drift
/// this project keeps getting bitten by, so the C file wins and the value is
/// handed to clang as a define that its `_Static_assert` checks against.
fn tid_map_capacity(source: &str) -> u32 {
    source
        .lines()
        .find_map(|line| line.trim().strip_prefix("#define RYUK_TID_MAP_CAPACITY "))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse::<u32>().ok().filter(|capacity| *capacity > 0))
        .unwrap_or_else(|| {
            panic!(
                "ebpf/sched.bpf.c must define RYUK_TID_MAP_CAPACITY as a positive \
                 integer; the Rust coverage report and the kernel map must agree on it"
            )
        })
}

/// Read the capacity the Rust side reports in coverage. This is the value
/// that can drift from the C `#define`: the `_Static_assert` below only
/// proves clang was told the C value, not that Rust and C agree.
fn rust_tid_map_capacity() -> u32 {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/tidfilter.rs");
    let source = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    source
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("pub const TID_MAP_CAPACITY: usize = ")
        })
        .and_then(|rest| rest.trim_end_matches(';').trim().parse::<u32>().ok())
        .unwrap_or_else(|| {
            panic!("src/tidfilter.rs must define TID_MAP_CAPACITY as a positive integer")
        })
}

fn main() {
    println!("cargo:rerun-if-changed=ebpf/sched.bpf.c");
    println!("cargo:rerun-if-changed=src/tidfilter.rs");

    let source_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("ebpf/sched.bpf.c");
    let source = std::fs::read_to_string(&source_path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", source_path.display()));
    let capacity = tid_map_capacity(&source);
    assert_eq!(
        capacity,
        rust_tid_map_capacity(),
        "the C map size and the Rust coverage capacity must agree"
    );

    if std::env::var_os("CARGO_FEATURE_EBPF").is_none() {
        return;
    }

    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR is always set"));
    let obj = out.join("sched.bpf.o");
    let status = Command::new("clang")
        .args([
            "-target",
            "bpf",
            "-O2",
            "-g",
            "-Wall",
            "-Werror",
            // Checked against the C's own #define by a _Static_assert.
            &format!("-DRYUK_TID_MAP_CAPACITY_RUST={capacity}"),
            "-c",
            "ebpf/sched.bpf.c",
            "-o",
        ])
        .arg(&obj)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .status();
    match status {
        Ok(status) if status.success() => {}
        Ok(status) => {
            panic!(
                "the `ebpf` feature needs `clang -target bpf`: compilation of \
                 ebpf/sched.bpf.c failed with {status}"
            );
        }
        Err(error) => {
            panic!(
                "the `ebpf` feature needs `clang` on PATH to compile \
                 ebpf/sched.bpf.c: {error}"
            );
        }
    }
}
