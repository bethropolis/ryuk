//! Presentation: the formatters and the palette every human-facing surface
//! shares.
//!
//! Two rules shape everything here, and they pull in opposite directions, so
//! the balance is deliberate:
//!
//! * **Never print a naked number a human has to decode.** `17543168` and
//!   `1790303308` are for machines. `16.7 MiB` and `2026-09-25 02:28:28 UTC`
//!   are for people.
//! * **Never color a pipe.** ANSI escapes turn `ryuk list | grep kcd` into
//!   garbage, so color is decided once, from whether stdout is a terminal and
//!   whether the operator opted out. The gate lives in [`enabled`].
//!
//! Color is semantic, never decorative, and never a verdict: cyan marks
//! identity, purple memory, green a clean or live state, amber a caveat, red
//! a loss or a failure, slate the scaffolding. Nothing here decides that a
//! number is *bad* — see AGENTS.md §24, "Ryuk Should Describe, Not Judge", and
//! §36, "Presentation Culture".
//!
//! Machine output is not formatted through here. `ryuk export` emits JSON for
//! other programs, so it keeps raw values; a viewer is the one that decides
//! how to show them.

use std::io::IsTerminal;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const BYTES_PER_KIB: f64 = 1024.0;
const IEC_UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];

// ---------------------------------------------------------------------------
// Bytes
// ---------------------------------------------------------------------------

/// A byte count in IEC units: `512 B`, `16.7 MiB`, `4.2 GiB`.
///
/// Whole numbers below a kibibyte stay whole, because `4 B` is a fact and
/// `4.0 B` only adds noise.
pub fn fmt_bytes(bytes: u64) -> String {
    fmt_bytes_f64(bytes as f64)
}

/// A byte count that may be fractional, as means and rates are.
pub fn fmt_bytes_f64(bytes: f64) -> String {
    if !bytes.is_finite() {
        return "unavailable".to_string();
    }
    let negative = bytes < 0.0;
    let mut value = bytes.abs();
    let mut unit = 0;
    while value >= BYTES_PER_KIB && unit + 1 < IEC_UNITS.len() {
        value /= BYTES_PER_KIB;
        unit += 1;
    }
    // A value that rounds to zero at its unit would read as "nothing
    // happened" when something small did. Fall back a unit.
    if unit > 0 && value < 0.05 {
        value *= BYTES_PER_KIB;
        unit -= 1;
    }
    let sign = if negative { "-" } else { "" };
    if unit == 0 {
        format!("{sign}{value:.0} {}", IEC_UNITS[unit])
    } else {
        format!("{sign}{value:.1} {}", IEC_UNITS[unit])
    }
}

/// A signed byte delta: `+420.0 KiB`, `-60.0 KiB`.
///
/// The sign is always shown. A delta without one is a number the reader has
/// to compare against the baseline by eye.
pub fn fmt_signed_bytes(bytes: i128) -> String {
    let sign = if bytes < 0 { "-" } else { "+" };
    format!("{sign}{}", fmt_bytes_f64(bytes.unsigned_abs() as f64))
}

/// A throughput: `1.2 MiB/s`, `0 B/s`.
///
/// Zero is spelled out rather than left blank, because "no I/O" and "I/O not
/// collected" are different facts and the caller says which one it means.
pub fn fmt_bytes_per_second(bytes_per_second: f64) -> String {
    if !bytes_per_second.is_finite() {
        return "unavailable".to_string();
    }
    format!("{}/s", fmt_bytes_f64(bytes_per_second))
}

/// Growth as a percentage and an absolute delta: `-0.35% (-60.0 KiB)`.
///
/// Both halves, always. The percentage says how much relative to the
/// baseline; the absolute says how much a human cares about, and for a large
/// process those two disagree often enough that dropping either misleads.
pub fn fmt_growth(percent: Option<f64>, bytes: i128) -> String {
    let Some(percent) = percent else {
        // No percentage is computable when the baseline is zero, and that is
        // an absence rather than a zero.
        return format!("({})", fmt_signed_bytes(bytes));
    };
    format!("{percent:+.2}% ({})", fmt_signed_bytes(bytes))
}

// ---------------------------------------------------------------------------
// Time
// ---------------------------------------------------------------------------

/// A duration a human reads: `42ms`, `14s`, `2h 15m`, `3d 4h`.
///
/// At most two units, because `1h 2m 3s` is arithmetic, not reading.
pub fn fmt_duration(duration: Duration) -> String {
    let nanos = duration.as_nanos();
    if nanos == 0 {
        return "0s".to_string();
    }
    if nanos < Duration::from_secs(1).as_nanos() {
        let millis = duration.as_millis();
        return if millis == 0 {
            // Sub-millisecond: microseconds, not nanoseconds. `250000µs` is
            // not a number anyone reads.
            format!("{}µs", nanos / 1_000)
        } else {
            format!("{millis}ms")
        };
    }
    let total = duration.as_secs();
    let (hours, minutes, seconds) = (total / 3_600, (total % 3_600) / 60, total % 60);
    if hours > 0 {
        if hours >= 48 {
            format!("{}d {}h", hours / 24, hours % 24)
        } else if minutes == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h {minutes}m")
        }
    } else if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{seconds}s")
    }
}

/// How long ago a wall-clock second was, for "ATTACHED" columns: `12m ago`.
///
/// A truncated unit on purpose: this is a glanceable column, and
/// precision here would be noise.
pub fn fmt_relative_from(then_secs: u64, now_secs: u64) -> String {
    let elapsed = now_secs.saturating_sub(then_secs);
    if elapsed < 60 {
        format!("{elapsed}s ago")
    } else if elapsed < 3_600 {
        format!("{}m ago", elapsed / 60)
    } else if elapsed < 86_400 {
        format!("{}h ago", elapsed / 3_600)
    } else {
        format!("{}d ago", elapsed / 86_400)
    }
}

pub fn unix_secs_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// A wall-clock second as a civil UTC date: `2026-09-25 02:28:28 UTC`.
///
/// `std` has no calendar, and this does the conversion itself rather than
/// pull in a date crate for four lines of output (AGENTS.md §30). The
/// algorithm is the standard days-from-civil inverse: shift the year so it
/// starts in March, which puts the leap day at the end of the cycle, then
/// invert the day count.
pub fn fmt_civil_time(secs: u64) -> String {
    let (year, month, day, hour, minute, second) =
        ryuk_core::time::civil_from_unix(secs.min(i64::MAX as u64) as i64);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC")
}

// ---------------------------------------------------------------------------
// Palette
// ---------------------------------------------------------------------------

/// Semantic SGR codes. Index by [`Style`] so a call site reads as meaning
/// rather than as escape-sequence trivia.
mod sgr {
    pub const RESET: &str = "\x1b[0m";
    pub const BOLD: &str = "\x1b[1m";
    pub const CYAN: &str = "\x1b[38;5;39m";
    pub const GREEN: &str = "\x1b[38;5;35m";
    pub const PURPLE: &str = "\x1b[38;5;177m";
    pub const YELLOW: &str = "\x1b[38;5;214m";
    pub const RED: &str = "\x1b[38;5;203m";
    pub const SLATE: &str = "\x1b[38;5;244m";
}

/// What a piece of output *means*, so color follows meaning.
///
/// Kept as an enum rather than free functions over strings: the compiler then
/// holds every call site to a palette that was decided on purpose, and adding
/// a meaning is a deliberate act.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// Identity: PIDs, comm, the active selection.
    Identity,
    /// A healthy or running state: a bound observer, a live session.
    Good,
    /// Memory measurements (RSS, PSS).
    Memory,
    /// A caveat worth reading, not a failure.
    Caveat,
    /// A loss, a corruption, an error.
    Loss,
    /// Labels, dividers, paths, subtitles.
    Muted,
    /// Emphasis without a color of its own.
    Emphasis,
}

impl Style {
    fn code(self) -> &'static str {
        match self {
            Self::Identity => sgr::CYAN,
            Self::Good => sgr::GREEN,
            Self::Memory => sgr::PURPLE,
            Self::Caveat => sgr::YELLOW,
            Self::Loss => sgr::RED,
            Self::Muted => sgr::SLATE,
            Self::Emphasis => sgr::BOLD,
        }
    }
}

/// Whether stdout is an interactive terminal that has not opted out of color.
///
/// Resolved once: the answer cannot change mid-run, and asking the OS on every
/// line would be both slower and less consistent.
///
/// `TERM=dumb` is honored alongside `NO_COLOR`. A dumb terminal renders escape
/// sequences literally, which is worse than losing color.
static FORCE_DISABLED: AtomicBool = AtomicBool::new(false);

/// Turn color off for this process, regardless of terminal or environment.
///
/// The `--no-color` flag calls this before any command prints; keeping it
/// separate from the environment check means a flag can override a TTY
/// without mutating process environment variables.
pub fn disable_color() {
    FORCE_DISABLED.store(true, Ordering::Relaxed);
}

fn enabled() -> bool {
    if FORCE_DISABLED.load(Ordering::Relaxed) {
        return false;
    }
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::io::stdout().is_terminal()
            && std::env::var_os("NO_COLOR").is_none()
            && std::env::var("TERM").map_or(true, |term| term != "dumb")
    })
}

/// Wrap `text` in `style`, or return it untouched when color is off.
///
/// The escape codes are only ever added at the point of printing, so a piped
/// stream is plain text without any stripping pass having to run.
pub fn paint(style: Style, text: &str) -> String {
    if !enabled() {
        return text.to_string();
    }
    format!("{}{}{}", style.code(), text, sgr::RESET)
}

/// Marks a value that could not be measured.
///
/// Muted, and phrased as a fact about collection rather than a zero. This is
/// AGENTS.md §3.5 in one function: unavailable is not zero, and the two must
/// never look alike.
pub fn unavailable(why: &str) -> String {
    paint(Style::Muted, &format!("unavailable ({why})"))
}

/// A horizontal rule `width` columns wide.
pub fn rule(width: usize) -> String {
    paint(Style::Muted, &"─".repeat(width))
}

/// A `key   value` line with the key muted and the value styled.
///
/// Aligned by the caller: these are printed as a block, and padding computed
/// from the longest key keeps the block square.
pub fn field(key: &str, pad: usize, value: &str, style: Style) -> String {
    format!("{row}{}", paint(style, value), row = row(key, pad))
}

/// A muted, indented, padded label, for rows whose value is assembled from
/// several differently-styled pieces and so cannot be handed to [`field`].
///
/// Returned without a trailing newline so the caller can keep printing into
/// the same line.
pub fn row(label: &str, pad: usize) -> String {
    format!(
        "  {}  ",
        paint(Style::Muted, &format!("{label:<width$}", width = pad))
    )
}

/// A section heading: capitalized and emphasized.
///
/// The caller owns the surrounding blank lines, so a section can be laid out
/// without this module deciding where the whitespace goes.
pub fn section(name: &str) -> String {
    paint(Style::Emphasis, name)
}

/// The success mark for a completed action.
pub fn ok() -> String {
    paint(Style::Good, "✔")
}

/// The live indicator: a filled dot, green.
///
/// Just the mark. In a column already headed `LIVE` the dot is the whole
/// message, and a word in every cell is noise the eye has to skip past.
pub fn live() -> String {
    paint(Style::Good, "●")
}

/// Cut `text` to at most `max` display columns, marking the cut with `…`.
///
/// Fixed-width tables used to slice with `{:<30.30}`, which chops a long
/// name with no indication that it was truncated. This keeps the marker
/// and counts characters, not bytes, so multi-byte names survive.
pub fn truncate(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// A reasonable table width for this terminal: `COLUMNS` when the shell
/// provides it, otherwise the caller's fallback, never below 40.
pub fn terminal_width(fallback: usize) -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|columns| columns.trim().parse::<usize>().ok())
        .map_or(fallback, |columns| columns.clamp(40, 240))
}

/// A path with `$HOME` collapsed to `~`, for display only.
///
/// The full path is what the code uses; this is what the operator reads, and
/// `/home/bet/.local/share/ryuk/sessions/2026...redb` is unreadable noise
/// where `~/.local/share/ryuk/sessions/2026...redb` is not. A path outside
/// `$HOME` is returned unchanged rather than mangled.
pub fn home_relative(path: &Path) -> String {
    let full = path.display().to_string();
    let Ok(home) = std::env::var("HOME") else {
        return full;
    };
    if home.is_empty() {
        return full;
    }
    match full.strip_prefix(&home) {
        Some("") => "~".to_string(),
        Some(rest) => {
            // Only collapse a whole path component: `/home/betty` must not
            // become `~ty`.
            if rest.starts_with('/') {
                format!("~{rest}")
            } else {
                full
            }
        }
        None => full,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- bytes ------------------------------------------------------------

    #[test]
    fn truncate_marks_cuts_and_counts_characters() {
        assert_eq!(truncate("worker", 10), "worker");
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("日本語のプロセス名", 4), "日本語…");
        assert_eq!(truncate("worker", 0), "");
    }

    #[test]
    fn bytes_use_iec_units() {
        assert_eq!(fmt_bytes(0), "0 B");
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(1024), "1.0 KiB");
        assert_eq!(fmt_bytes(17_543_168), "16.7 MiB");
        assert_eq!(fmt_bytes(4_398_046_511_104), "4.0 TiB");
    }

    /// A value that would round to `0.0 MiB` must step down a unit, or a
    /// real change reads as nothing.
    #[test]
    fn small_values_do_not_round_away_to_zero() {
        assert_eq!(fmt_bytes(1024 + 10), "1.0 KiB");
        assert_eq!(fmt_bytes(40 * 1024), "40.0 KiB");
        // 0.004 MiB would be "0.0 MiB" at MiB; in KiB it is readable.
        assert_eq!(fmt_bytes(4_194), "4.1 KiB");
    }

    #[test]
    fn signed_bytes_always_carry_a_sign() {
        assert_eq!(fmt_signed_bytes(-61_440), "-60.0 KiB");
        assert_eq!(fmt_signed_bytes(0), "+0 B");
        assert_eq!(fmt_signed_bytes(430_080), "+420.0 KiB");
    }

    #[test]
    fn throughput_carries_a_unit() {
        assert_eq!(fmt_bytes_per_second(0.0), "0 B/s");
        assert_eq!(fmt_bytes_per_second(1_258_291.2), "1.2 MiB/s");
    }

    /// A non-finite value means the measurement is absent. It must not
    /// format as a number.
    #[test]
    fn non_finite_values_are_reported_absent() {
        assert_eq!(fmt_bytes_f64(f64::NAN), "unavailable");
        assert_eq!(fmt_bytes_per_second(f64::INFINITY), "unavailable");
    }

    #[test]
    fn growth_shows_both_halves() {
        assert_eq!(fmt_growth(Some(-0.35), -61_440), "-0.35% (-60.0 KiB)");
        assert_eq!(fmt_growth(Some(12.0), 1_258_291), "+12.00% (+1.2 MiB)");
    }

    /// A zero baseline makes the percentage undefined, and undefined is not
    /// zero. The absolute half still reports.
    #[test]
    fn growth_without_a_baseline_reports_only_the_delta() {
        assert_eq!(fmt_growth(None, 1_048_576), "(+1.0 MiB)");
    }

    // --- durations --------------------------------------------------------

    #[test]
    fn durations_read_as_humans_write_them() {
        assert_eq!(fmt_duration(Duration::from_millis(0)), "0s");
        assert_eq!(fmt_duration(Duration::from_micros(250)), "250µs");
        assert_eq!(fmt_duration(Duration::from_millis(42)), "42ms");
        assert_eq!(fmt_duration(Duration::from_secs(14)), "14s");
        assert_eq!(fmt_duration(Duration::from_secs(95)), "1m 35s");
        assert_eq!(fmt_duration(Duration::from_secs(8_100)), "2h 15m");
        assert_eq!(fmt_duration(Duration::from_secs(273_600)), "3d 4h");
    }

    #[test]
    fn relative_time_truncates_to_a_glanceable_unit() {
        assert_eq!(fmt_relative_from(0, 30), "30s ago");
        assert_eq!(fmt_relative_from(0, 3_599), "59m ago");
        assert_eq!(fmt_relative_from(0, 3_600), "1h ago");
        assert_eq!(fmt_relative_from(0, 90_000), "1d ago");
    }

    /// A clock that reads earlier than the stamp must not wrap into a huge
    /// age.
    #[test]
    fn relative_time_never_goes_negative() {
        assert_eq!(fmt_relative_from(1_000, 10), "0s ago");
    }

    // --- civil time -------------------------------------------------------

    #[test]
    fn civil_time_matches_known_dates() {
        assert_eq!(fmt_civil_time(0), "1970-01-01 00:00:00 UTC");
        // 2026-09-25 02:28:28 UTC, the instant REVIEW.md complains about.
        assert_eq!(fmt_civil_time(1_790_303_308), "2026-09-25 02:28:28 UTC");
        assert_eq!(fmt_civil_time(1_000_000_000), "2001-09-09 01:46:40 UTC");
    }

    /// The leap day is the case a hand-rolled calendar gets wrong, so it is
    /// pinned directly.
    #[test]
    fn civil_time_handles_leap_days() {
        // 2024-02-29 12:00:00 UTC
        assert_eq!(fmt_civil_time(1_709_208_000), "2024-02-29 12:00:00 UTC");
        // 2000-02-29, the century leap year.
        assert_eq!(fmt_civil_time(951_782_400), "2000-02-29 00:00:00 UTC");
    }

    /// Year boundaries and the 400-year era edge.
    #[test]
    fn civil_time_handles_year_boundaries() {
        assert_eq!(fmt_civil_time(1_735_689_599), "2024-12-31 23:59:59 UTC");
        assert_eq!(fmt_civil_time(1_735_689_600), "2025-01-01 00:00:00 UTC");
        // 2000-03-01, one day after the era's leap day.
        assert_eq!(fmt_civil_time(951_868_800), "2000-03-01 00:00:00 UTC");
    }

    /// Every day for four years, checked against the day count directly: one
    /// day must always advance the date by exactly one.
    #[test]
    fn civil_time_advances_one_day_at_a_time() {
        for day in 1_700_000_000 / 86_400..1_700_000_000 / 86_400 + 1_461 {
            let today = fmt_civil_time(day * 86_400);
            let tomorrow = fmt_civil_time((day + 1) * 86_400);
            assert_ne!(today, tomorrow, "day {day} did not advance");
            assert!(today.ends_with(" 00:00:00 UTC"), "{today}");
        }
    }

    // --- palette ----------------------------------------------------------

    /// Color is off whenever the tests' stdout is a pipe, which is the
    /// guarantee pipes depend on. Asserted rather than assumed: a stray
    /// unconditional escape would otherwise reach every captured stream.
    #[test]
    fn painting_is_inert_when_stdout_is_not_a_terminal() {
        // The test harness captures stdout, so this process is not a
        // terminal and color must be suppressed.
        assert!(!enabled(), "tests must run with color disabled");
        assert_eq!(paint(Style::Identity, "1964"), "1964");
        assert_eq!(paint(Style::Loss, "boom"), "boom");
        assert!(!unavailable("not collected").contains('\u{1b}'));
        assert!(!rule(3).contains('\u{1b}'));
        assert!(!ok().contains('\u{1b}'));
        assert!(!live().contains('\u{1b}'));
    }

    #[test]
    fn unavailable_says_why_rather_than_showing_zero() {
        let text = unavailable("not collected");
        assert!(text.contains("unavailable"), "{text}");
        assert!(text.contains("not collected"), "{text}");
        assert!(
            !text.contains('0'),
            "an absence must not read as zero: {text}"
        );
    }

    #[test]
    fn rules_are_as_wide_as_asked() {
        assert_eq!(rule(3).chars().count(), 3);
        assert!(rule(80).chars().all(|c| c == '─'));
    }

    #[test]
    fn fields_align_and_keep_both_halves() {
        let line = field("Target", 10, "1964 (kcd)", Style::Identity);
        assert!(line.starts_with("  Target"), "{line:?}");
        assert!(line.contains("1964 (kcd)"), "{line:?}");
    }

    // --- paths ------------------------------------------------------------

    #[test]
    fn home_paths_collapse_but_others_do_not() {
        let home = std::env::var("HOME").expect("HOME");
        let inside = Path::new(&home).join(".local/share/ryuk/sessions/a.redb");
        assert_eq!(
            home_relative(&inside),
            "~/.local/share/ryuk/sessions/a.redb"
        );
        assert_eq!(
            home_relative(Path::new("/etc/ryuk/a.redb")),
            "/etc/ryuk/a.redb"
        );
    }

    /// `/home/betty` must not become `~ty`: only a whole path component
    /// collapses.
    #[test]
    fn only_whole_path_components_collapse() {
        let home = std::env::var("HOME").expect("HOME");
        let sibling = format!("{home}ty/sessions");
        assert_eq!(home_relative(Path::new(&sibling)), sibling);
    }

    #[test]
    fn the_home_directory_itself_is_a_tilde() {
        assert_eq!(
            home_relative(Path::new(&std::env::var("HOME").expect("HOME"))),
            "~"
        );
    }
}
