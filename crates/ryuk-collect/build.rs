//! Compile the scheduler eBPF program when the `ebpf` feature is on.
//!
//! Without the feature this script is a no-op: unprivileged builds
//! need neither aya nor a C toolchain. With it, `clang -target bpf`
//! compiles `ebpf/sched.bpf.c` into `$OUT_DIR/sched.bpf.o`, which the
//! loader embeds via `include_bytes_aligned!`. A missing or failing
//! clang fails the build loudly — a silently absent object file would
//! fake the feature.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=ebpf/sched.bpf.c");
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
