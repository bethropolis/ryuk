use std::process::ExitCode;

use ryuk_storage::{ChunkStore, RedbStore, SessionNote};
use usage::{Args, RunWith};

use super::store::select_single_ref;
use super::{EXIT_OK, EXIT_USAGE};
use crate::settings::Settings;
use crate::ui;

/// Attach human meaning to a point or interval of a run.
///
/// ```bash
/// ryuk note latest 42.3 "cache disabled here"
/// ryuk note v2.3.0 01:42 --end 01:49 --label "fallback" "parser took the slow path"
/// ryuk note latest --list
/// ```
///
/// Offsets are seconds from the run's start (`42.3`) or `mm:ss`
/// (`01:42`). Notes live in the session record beside identity — the same
/// metadata-only write as `annotate` — so the sample chunks are never
/// touched, and an offset past the run's end is refused rather than stored
/// against history that does not exist.
#[derive(Args, Debug)]
pub struct Note {
    #[usage(long, setting = "store")]
    pub store: Option<String>,

    /// Run reference; see `report --help`. Defaults to `latest`.
    #[usage(value_name = "RUN")]
    pub run: Option<String>,

    /// Seconds from the run's start, or `mm:ss`. Required unless `--list`.
    #[usage(value_name = "OFFSET")]
    pub offset: Option<String>,

    /// Note text. Required unless `--list`.
    #[usage(value_name = "TEXT")]
    pub text: Option<String>,

    /// End of an interval note, same format as the offset. Without it the
    /// note marks one instant.
    #[usage(long, value_name = "OFFSET")]
    pub end: Option<String>,

    /// Short marker, e.g. `startup`, `scheduler stall`, `regression`.
    #[usage(long)]
    pub label: Option<String>,

    /// List the run's notes instead of adding one.
    #[usage(long)]
    pub list: bool,
}

impl<'a> RunWith<&'a Settings> for Note {
    type Output = ExitCode;

    fn run_with(self, settings: &'a Settings) -> Self::Output {
        run(self, settings)
    }
}

fn run(args: Note, settings: &Settings) -> ExitCode {
    let selected = match select_single_ref(
        args.store.as_deref().or(settings.store.as_deref()),
        args.run.as_deref(),
    ) {
        Ok(selected) => selected,
        Err(error) => {
            eprintln!("ryuk: {error}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let path = selected.path;
    let mut session = selected.session;
    drop(selected.store);

    if args.list {
        if session.notes.is_empty() {
            println!(
                "{}",
                ui::paint(ui::Style::Muted, "no notes on this run yet")
            );
        }
        for note in &session.notes {
            println!("{}", format_note(note));
        }
        return ExitCode::from(EXIT_OK);
    }

    let (Some(offset), Some(text)) = (args.offset.as_deref(), args.text.as_deref()) else {
        eprintln!("ryuk: `note` needs an offset and text, or --list");
        return ExitCode::from(EXIT_USAGE);
    };
    let start = match parse_offset(offset) {
        Ok(start) => start,
        Err(error) => {
            eprintln!("ryuk: bad offset `{offset}`: {error}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let end = match args.end.as_deref().map(parse_offset).transpose() {
        Ok(end) => end,
        Err(error) => {
            eprintln!(
                "ryuk: bad --end `{}`: {error}",
                args.end.as_deref().unwrap_or_default()
            );
            return ExitCode::from(EXIT_USAGE);
        }
    };
    // An offset past the run's end addresses history that does not exist.
    // The span comes from the wall anchors, not the sample count, for the
    // same reason the report's span does.
    let span = session
        .wall_end_secs
        .saturating_sub(session.wall_start_secs) as f64;
    let furthest = end.unwrap_or(start);
    if furthest > span {
        eprintln!(
            "ryuk: offset {} is past this run's {} span",
            format_offset(furthest),
            format_offset(span)
        );
        return ExitCode::from(EXIT_USAGE);
    }
    let note = match SessionNote::try_new(start, end, args.label.clone(), text.to_string()) {
        Ok(note) => note,
        Err(error) => {
            eprintln!("ryuk: {error}");
            return ExitCode::from(EXIT_USAGE);
        }
    };

    let backend = match RedbStore::open(&path) {
        Ok(backend) => backend,
        Err(ryuk_storage::StorageError::Locked { .. }) => {
            eprintln!("ryuk: session is still being recorded; annotate it after it finalizes");
            return ExitCode::from(EXIT_USAGE);
        }
        Err(error) => {
            eprintln!("ryuk: cannot open store: {error}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    // Sorted by start on write: the record reads chronologically no matter
    // what order notes arrived in.
    session.notes.push(note);
    session.notes.sort_by(|a, b| {
        a.start_offset_secs
            .partial_cmp(&b.start_offset_secs)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    if let Err(error) = backend.update_session(session.id, &session) {
        eprintln!("ryuk: cannot write note: {error}");
        return ExitCode::from(EXIT_USAGE);
    }
    println!(
        "{}",
        ui::field(
            "Note",
            8,
            &format!(
                "session #{} now carries {} note(s)",
                session.id,
                session.notes.len()
            ),
            ui::Style::Good,
        )
    );
    ExitCode::from(EXIT_OK)
}

/// Seconds (`42.3`) or `mm:ss` (`01:42`, `1:02.5`). Anything else is a
/// usage error naming the refusal.
fn parse_offset(word: &str) -> Result<f64, String> {
    let word = word.trim();
    if word.is_empty() {
        return Err("empty offset".to_string());
    }
    if let Some((minutes, seconds)) = word.split_once(':') {
        let minutes: f64 = minutes
            .trim()
            .parse()
            .map_err(|_| format!("`{word}` is not minutes:seconds"))?;
        let seconds: f64 = seconds
            .trim()
            .parse()
            .map_err(|_| format!("`{word}` is not minutes:seconds"))?;
        if !minutes.is_finite() || !seconds.is_finite() || minutes < 0.0 || seconds < 0.0 {
            return Err("offset must be non-negative".to_string());
        }
        return Ok(minutes * 60.0 + seconds);
    }
    word.parse::<f64>()
        .map_err(|_| format!("`{word}` is neither seconds nor mm:ss"))
}

/// `42.3` renders as `00:42.3`: offsets are investigation coordinates,
/// and coordinates share one shape.
pub fn format_offset(total_secs: f64) -> String {
    let total_secs = total_secs.max(0.0);
    let minutes = (total_secs / 60.0).floor() as u64;
    let seconds = total_secs - minutes as f64 * 60.0;
    format!("{minutes:02}:{seconds:04.1}")
}

fn format_note(note: &SessionNote) -> String {
    let when = match note.end_offset_secs {
        Some(end) if end > note.start_offset_secs => {
            format!(
                "{}→{}",
                format_offset(note.start_offset_secs),
                format_offset(end)
            )
        }
        _ => format_offset(note.start_offset_secs),
    };
    match note.label.as_deref() {
        Some(label) => format!("{when}  {label} — {}", note.text),
        None => format!("{when}  {}", note.text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_parse_as_seconds_or_clock() {
        assert_eq!(parse_offset("42.3").expect("seconds"), 42.3);
        assert_eq!(parse_offset(" 7 ").expect("padded"), 7.0);
        assert_eq!(parse_offset("01:42").expect("clock"), 102.0);
        assert_eq!(parse_offset("1:02.5").expect("fractional"), 62.5);
        assert!(parse_offset("banana").is_err());
        assert!(parse_offset("").is_err());
        assert!(parse_offset("1:2:3").is_err(), "no hours form");
    }

    #[test]
    fn offsets_format_as_clock_with_tenths() {
        assert_eq!(format_offset(42.3), "00:42.3");
        assert_eq!(format_offset(102.0), "01:42.0");
        assert_eq!(format_offset(0.0), "00:00.0");
    }
}
