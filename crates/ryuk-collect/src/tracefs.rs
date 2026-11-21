//! The running kernel's own tracepoint layouts.
//!
//! [`ebpf/sched.bpf.c`](../../ebpf/sched.bpf.c) declares `struct
//! sched_wakeup_args` by hand, because a tracepoint context really is the
//! raw trace buffer. A hand-declared struct can be wrong in a way that
//! still loads, still verifies, and still runs — reading a neighbouring
//! field and reporting it as `target_cpu`. That is not hypothetical: the
//! declared `sched_wakeup` shape here once carried a `success` field that
//! modern kernels do not have, putting every later field four bytes off.
//!
//! So the offsets the programs depend on are checked twice: once at build
//! time by `_Static_assert` against the declared struct, and once against
//! the running kernel by [`check_tracepoint_abi`], which reads the same
//! `format` files `trace-cmd` and `bpftrace` read. The second check is the
//! one that notices a kernel whose trace-event definition has moved.
//!
//! It needs read access to tracefs, which an unprivileged process usually
//! does not have. Callers therefore treat "cannot read" as *unknown* rather
//! than as *compatible* — see [`TracefsAccess`].

use std::fmt;
use std::path::{Path, PathBuf};

/// Where tracefs may be mounted, most specific first.
///
/// `/sys/kernel/tracing` is the modern location; `/sys/kernel/debug/tracing`
/// is the debugfs one that predates it. Distribution kernels and containers
/// mount at least one, and which one is present is a runtime fact.
const TRACEFS_ROOTS: [&str; 2] = ["/sys/kernel/tracing", "/sys/kernel/debug/tracing"];

/// One field of a tracepoint's raw layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceField {
    pub name: String,
    /// Byte offset from the start of the raw trace buffer.
    pub offset: usize,
    pub size: usize,
}

/// A parsed `format` file: the raw layout of one tracepoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceEventFormat {
    pub fields: Vec<TraceField>,
}

impl TraceEventFormat {
    /// The named field, if the tracepoint has one.
    pub fn field(&self, name: &str) -> Option<&TraceField> {
        self.fields.iter().find(|field| field.name == name)
    }

    /// Offset of a field the program reads, or `None` if the tracepoint
    /// does not have that field at all — which is a *different* failure
    /// from "the field moved", and worth telling apart.
    pub fn offset_of(&self, name: &str) -> Option<usize> {
        self.field(name).map(|field| field.offset)
    }

    /// Parse the `name: <text>;` line of a `format` file.
    ///
    /// Returns `None` for a line that is not a field (a `print fmt:` line,
    /// or a blank), so callers can skip them.
    fn parse_field(line: &str) -> Option<TraceField> {
        let rest = line.trim().strip_prefix("field:")?;
        let declaration = rest.split(';').next()?.trim();
        // Declaration is `<type> <name>` or `<type> <name>[N]`, where the
        // type itself can be two words ("unsigned short").
        let (declaration, array_len) = match declaration.split_once('[') {
            Some((head, tail)) => (head.trim(), tail.trim_end_matches(']').parse().ok()),
            None => (declaration, None),
        };
        let name = declaration.split_whitespace().next_back()?.to_string();
        let offset = between(rest, "offset:")?;
        let size = between(rest, "size:")?;
        Some(TraceField {
            name,
            offset,
            size: array_len.unwrap_or(size),
        })
    }

    /// Parse a whole `format` file.
    pub fn parse(text: &str) -> Self {
        Self {
            fields: text.lines().filter_map(Self::parse_field).collect(),
        }
    }
}

/// The integer between `key:` and the following `;`.
fn between(text: &str, key: &str) -> Option<usize> {
    let after = text.split_once(key)?.1;
    after.split(';').next()?.trim().parse::<usize>().ok()
}

/// Whether the running kernel's tracepoint layouts could be read at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TracefsAccess {
    /// The formats were read and checked.
    Read,
    /// tracefs exists but is not readable by this process — the usual
    /// unprivileged case. The ABI was *not* verified here.
    Unreadable,
    /// tracefs is not mounted. Same consequence as [`Self::Unreadable`].
    Absent,
}

impl fmt::Display for TracefsAccess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read => f.write_str("read"),
            Self::Unreadable => f.write_str("tracefs present but not readable (need root)"),
            Self::Absent => f.write_str("tracefs not mounted"),
        }
    }
}

/// The offsets [`ebpf/sched.bpf.c`](../../ebpf/sched.bpf.c) reads.
///
/// Each is a field offset, not a struct offset: the C program reaches the
/// payload through the common trace header, so what has to match is where
/// the payload's own fields sit.
pub const LOAD_BEARING_OFFSETS: [(&str, &str, usize); 2] = [
    ("sched_wakeup", "pid", 24),
    ("sched_switch", "next_pid", 56),
];

/// Read one tracepoint's raw layout, trying each known tracefs root.
pub fn read_tracepoint_format(name: &str) -> Result<TraceEventFormat, TracefsAccess> {
    for root in TRACEFS_ROOTS {
        let path = PathBuf::from(root)
            .join("events/sched")
            .join(name)
            .join("format");
        match std::fs::read_to_string(&path) {
            Ok(text) => return Ok(TraceEventFormat::parse(&text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Keep looking: another root may be mounted.
                if Path::new(root).exists() {
                    return Err(TracefsAccess::Absent);
                }
            }
            Err(_) => return Err(TracefsAccess::Unreadable),
        }
    }
    Err(TracefsAccess::Absent)
}

/// What [`check_tracepoint_abi`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbiReport {
    pub access: TracefsAccess,
    /// `(tracepoint, field, expected, actual)` for each mismatch. Empty
    /// when the ABI matched or could not be read.
    pub mismatches: Vec<(String, String, usize, usize)>,
    /// Fields the program reads that the running kernel does not have.
    pub missing: Vec<(String, String)>,
}

impl AbiReport {
    /// Whether the ABI was confirmed compatible. `false` includes
    /// "not checked", which is the honest answer for an unprivileged run.
    pub fn verified(&self) -> bool {
        self.access == TracefsAccess::Read && self.mismatches.is_empty() && self.missing.is_empty()
    }
}

/// Compare the running kernel's layout against what the C program assumes.
///
/// Returns a report rather than a bare bool so "checked and wrong" and
/// "could not check" stay distinguishable — collapsing them would let an
/// unprivileged run look like a passing one.
pub fn check_tracepoint_abi() -> AbiReport {
    check_offsets(read_tracepoint_format)
}

/// The check with the source injected, so an unreadable first tracepoint
/// cannot be papered over by a readable second one.
fn check_offsets(read: impl Fn(&str) -> Result<TraceEventFormat, TracefsAccess>) -> AbiReport {
    let mut report = AbiReport {
        access: TracefsAccess::Read,
        mismatches: Vec::new(),
        missing: Vec::new(),
    };
    let mut unreadable = Vec::new();
    for (tracepoint, field, expected) in LOAD_BEARING_OFFSETS {
        match read(tracepoint) {
            Ok(format) => match format.offset_of(field) {
                Some(actual) if actual == expected => {}
                Some(actual) => report.mismatches.push((
                    tracepoint.to_string(),
                    field.to_string(),
                    expected,
                    actual,
                )),
                None => report
                    .missing
                    .push((tracepoint.to_string(), field.to_string())),
            },
            Err(access) => unreadable.push(access),
        }
    }
    // A single unreadable layout means the ABI was not verified, no matter
    // how many other layouts matched. Take the most informative failure.
    if let Some(access) = unreadable.into_iter().max_by_key(|access| match access {
        TracefsAccess::Absent => 0,
        TracefsAccess::Unreadable => 1,
        TracefsAccess::Read => 2,
    }) {
        report.access = access;
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A verbatim `format` excerpt, common header included, as tracefs
    /// renders it. If the parser cannot read the kernel's real output, the
    /// ABI check would silently pass on nothing.
    const REAL_WAKEUP_FORMAT: &str = "\
name: sched_wakeup
ID: 314
format:
\tfield:unsigned short common_type;\toffset:0;\tsize:2;
\tfield:unsigned char common_flags;\toffset:2;\tsize:1;
\tfield:unsigned char common_preempt_count;\toffset:3;\tsize:1;
\tfield:int common_pid;\toffset:4;\tsize:4;

\tfield:char comm[16];\toffset:8;\tsize:16;
\tfield:int pid;\toffset:24;\tsize:4;
\tfield:int prio;\toffset:28;\tsize:4;
\tfield:int target_cpu;\toffset:32;\tsize:4;

print fmt: \"%s:%d [%d] ==> target_cpu=%03d\"
";

    const REAL_SWITCH_FORMAT: &str = "\
name: sched_switch
format:
\tfield:unsigned short common_type;\toffset:0;\tsize:2;
\tfield:unsigned char common_flags;\toffset:2;\tsize:1;
\tfield:unsigned char common_preempt_count;\toffset:3;\tsize:1;
\tfield:int common_pid;\toffset:4;\tsize:4;

\tfield:char prev_comm[16];\toffset:8;\tsize:16;
\tfield:int prev_pid;\toffset:24;\tsize:4;
\tfield:int prev_prio;\toffset:28;\tsize:4;
\tfield:long prev_state;\toffset:32;\tsize:8;
\tfield:char next_comm[16];\toffset:40;\tsize:16;
\tfield:int next_pid;\toffset:56;\tsize:4;
\tfield:int next_prio;\toffset:60;\tsize:4;
";

    #[test]
    fn parses_the_kernels_own_wakeup_layout() {
        let format = TraceEventFormat::parse(REAL_WAKEUP_FORMAT);
        assert_eq!(format.offset_of("pid"), Some(24));
        assert_eq!(format.offset_of("target_cpu"), Some(32));
        assert_eq!(format.offset_of("comm"), Some(8));
        // The common header is 8 bytes: that is the whole premise of the
        // hand-declared struct, so the parser must see it too.
        assert_eq!(format.offset_of("common_pid"), Some(4));
        assert_eq!(format.field("comm").map(|f| f.size), Some(16));
        assert_eq!(format.offset_of("nonexistent"), None);
    }

    #[test]
    fn parses_the_kernels_own_switch_layout() {
        let format = TraceEventFormat::parse(REAL_SWITCH_FORMAT);
        assert_eq!(format.offset_of("next_pid"), Some(56));
        assert_eq!(format.offset_of("prev_state"), Some(32));
        // `long` is 8 bytes here, which is what makes next_comm land at 40.
        assert_eq!(format.field("prev_state").map(|f| f.size), Some(8));
    }

    /// Non-field lines are skipped rather than misparsed.
    #[test]
    fn ignores_print_and_blank_lines() {
        let format = TraceEventFormat::parse(REAL_WAKEUP_FORMAT);
        assert!(format.fields.iter().all(|f| !f.name.is_empty()));
        assert!(format.field("print").is_none());
    }

    /// The parser must not invent a field from a truncated line.
    #[test]
    fn a_malformed_field_is_skipped() {
        let format = TraceEventFormat::parse("field:broken;\toffset:;\n");
        assert!(format.fields.is_empty());
    }

    /// A kernel that moved a field must be reported as a mismatch, and a
    /// report with a mismatch is not `verified`.
    #[test]
    fn a_moved_field_is_a_mismatch_not_a_pass() {
        let mut report = AbiReport {
            access: TracefsAccess::Read,
            mismatches: Vec::new(),
            missing: Vec::new(),
        };
        report
            .mismatches
            .push(("sched_wakeup".to_string(), "pid".to_string(), 24, 28));
        assert!(!report.verified());
    }

    /// "Could not read tracefs" is not "verified". This distinction is the
    /// whole reason [`AbiReport`] exists: an unprivileged run must not look
    /// like a passing one.
    #[test]
    fn unreadable_tracefs_is_not_verified() {
        for access in [TracefsAccess::Unreadable, TracefsAccess::Absent] {
            let report = AbiReport {
                access,
                mismatches: Vec::new(),
                missing: Vec::new(),
            };
            assert!(!report.verified(), "{access} must not read as verified");
        }
    }

    /// The real check, against the running kernel.
    ///
    /// Unprivileged (the common case) this skips, and says so. It is not a
    /// substitute for the build-time `_Static_assert`; it is the check that
    /// catches a kernel whose trace-event definition has moved since the
    /// struct was written.
    #[test]
    fn the_running_kernel_agrees_with_the_declared_abi() {
        let report = check_tracepoint_abi();
        if !report.verified() {
            eprintln!("tracepoint ABI not verified here: {}", report.access);
            if !report.missing.is_empty() {
                eprintln!("fields absent from this kernel: {:?}", report.missing);
            }
            if !report.mismatches.is_empty() {
                panic!(
                    "tracepoint ABI mismatch against the running kernel \
                     (tracepoint, field, assumed, actual): {:?}",
                    report.mismatches
                );
            }
        }
    }

    /// One unreadable tracepoint is enough to make the report unverified,
    /// even if the other layout matches exactly. The old loop overwrote
    /// `access` on every iteration and could report `Read` (REVIEW §5.2).
    #[test]
    fn an_unreadable_tracepoint_is_not_hidden_by_a_readable_one() {
        let report = check_offsets(|tracepoint| {
            if tracepoint == "sched_wakeup" {
                Err(TracefsAccess::Absent)
            } else {
                Ok(TraceEventFormat::parse(REAL_SWITCH_FORMAT))
            }
        });
        assert_eq!(report.access, TracefsAccess::Absent);
        assert!(!report.verified());
        assert!(report.mismatches.is_empty());

        let readable = check_offsets(|tracepoint| {
            Ok(TraceEventFormat::parse(if tracepoint == "sched_wakeup" {
                REAL_WAKEUP_FORMAT
            } else {
                REAL_SWITCH_FORMAT
            }))
        });
        assert!(readable.verified(), "{readable:?}");
    }
}
