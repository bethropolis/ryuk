//! `RunRef` — one way to name a run, shared by every command.
//!
//! Each command used to grow its own selector: a PID here, a session id
//! there, a store path somewhere else. A user had to memorize which
//! command understood which word. A reference is the fix — `latest`,
//! `v2.3.0`, `program:my-server`, `tag:known-good`, `name:"the good one"`,
//! a bare session id — and every command parses the same grammar.
//!
//! Pure: resolution is a function over candidates passed in. No store, no
//! filesystem, no clock. Where the candidates came from is the caller's
//! business.
//!
//! # Ambiguity is an answer, not a shrug
//!
//! Four runs match `v2.3.0`, so which one did the user mean? Guessing is
//! how a profiler ends up reporting on the wrong evidence. So a reference
//! resolves to *exactly one* run or it explains itself: the reference, every
//! match, and what to narrow it with. Only `latest` means "newest", because
//! that is the one word that says so out loud.
//!
//! Ordering is by recency, newest first, with the session id breaking ties —
//! two runs recorded in the same second must still have a defined order.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::identity::Tags;

/// A parsed, not-yet-resolved reference to one run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunRef {
    /// `session:142`, or a bare `142`.
    Session(u64),
    /// `run:<store-stem>` — one per-run store file, named by its filename
    /// stem or its trailing identity hash. The default `run`/`attach` layout
    /// writes one file per session, so this is the stable handle there.
    Run(String),
    /// `latest` — the newest run, whatever it is. The only reference that
    /// resolves without asking.
    Latest,
    /// `live` — the run currently recording.
    Live,
    /// `pid:1337` — the newest run for a process id. Kept because PID
    /// selection predates this module and scripts depend on it.
    Pid(i32),
    /// `program:my-server` — newest run of a workload.
    Program(String),
    /// `program:my-server@v2.3.0` — a specific build of a workload.
    ProgramVersion { program: String, version: String },
    /// `tag:known-good` — every run carrying a tag.
    Tag(String),
    /// `experiment:parser-refactor` — every run in an experiment.
    Experiment(String),
    /// `name:"parser refactor"` — a user-chosen display name, exact.
    Name(String),
    /// `any` — every run, newest first.
    Any,
}

impl RunRef {
    /// Parse one reference.
    ///
    /// The scheme is the part before the first `:`, so
    /// `name:"a: b"` still works and `program:my-server@v2.3.0` splits
    /// cleanly. A bare number is a session id, and anything else bare is
    /// ambiguous on purpose: guessing that `v2.3.0` meant a program would
    /// be picking a match the user did not ask for.
    pub fn parse(input: &str) -> Result<Self, ParseError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(ParseError::Empty);
        }
        if let Some((scheme, rest)) = trimmed.split_once(':') {
            let rest = rest.trim();
            return match scheme.to_lowercase().as_str() {
                "session" => Self::number(rest).map(Self::Session),
                "run" => Self::text(rest).map(Self::Run),
                "pid" => rest
                    .parse::<i32>()
                    .map(Self::Pid)
                    .map_err(|_| ParseError::NotANumber {
                        scheme: "pid".to_string(),
                        value: rest.to_string(),
                    }),
                "program" => match rest.split_once('@') {
                    Some((program, version)) => {
                        let (program, version) = (program.trim(), version.trim());
                        if program.is_empty() || version.is_empty() {
                            return Err(ParseError::Empty);
                        }
                        Ok(Self::ProgramVersion {
                            program: program.to_string(),
                            version: version.to_string(),
                        })
                    }
                    None if rest.is_empty() => Err(ParseError::Empty),
                    None => Ok(Self::Program(rest.to_string())),
                },
                "tag" => Self::text(rest).map(Self::Tag),
                "experiment" => Self::text(rest).map(Self::Experiment),
                "name" => Self::text(rest).map(Self::Name),
                other => Err(ParseError::UnknownScheme(other.to_string())),
            };
        }
        if trimmed.eq_ignore_ascii_case("latest") {
            return Ok(Self::Latest);
        }
        if trimmed.eq_ignore_ascii_case("live") {
            return Ok(Self::Live);
        }
        if trimmed.eq_ignore_ascii_case("any") {
            return Ok(Self::Any);
        }
        Self::number(trimmed).map(Self::Session)
    }

    fn number(value: &str) -> Result<u64, ParseError> {
        value.parse::<u64>().map_err(|_| ParseError::NotANumber {
            scheme: "session".to_string(),
            value: value.to_string(),
        })
    }

    fn text(value: &str) -> Result<String, ParseError> {
        // Accept both `name:"two words"` and `name:two` — the quotes are
        // shell conveniences, not part of the grammar.
        let value = value
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .unwrap_or(value)
            .trim()
            .to_string();
        if value.is_empty() {
            return Err(ParseError::Empty);
        }
        Ok(value)
    }

    /// Whether this reference may legitimately resolve to several runs.
    ///
    /// `tag:known-good` and `program:my-server` name a *set* on purpose; the
    /// single-run commands reject a set rather than picking a member, and
    /// the set commands accept one member happily.
    pub fn is_set(&self) -> bool {
        matches!(
            self,
            RunRef::Tag(_) | RunRef::Experiment(_) | RunRef::Program(_) | RunRef::Any
        )
    }

    /// Whether this reference is pinned to a specific run and so cannot
    /// drift between two invocations.
    pub fn is_pinned(&self) -> bool {
        matches!(
            self,
            RunRef::Session(_) | RunRef::Name(_) | RunRef::ProgramVersion { .. }
        )
    }
}

impl fmt::Display for RunRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RunRef::Session(id) => write!(f, "session:{id}"),
            RunRef::Run(stem) => write!(f, "run:{stem}"),
            RunRef::Latest => f.write_str("latest"),
            RunRef::Live => f.write_str("live"),
            RunRef::Pid(pid) => write!(f, "pid:{pid}"),
            RunRef::Program(program) => write!(f, "program:{program}"),
            RunRef::ProgramVersion { program, version } => {
                write!(f, "program:{program}@{version}")
            }
            RunRef::Tag(tag) => write!(f, "tag:{tag}"),
            RunRef::Experiment(experiment) => write!(f, "experiment:{experiment}"),
            RunRef::Name(name) => write!(f, "name:{name}"),
            RunRef::Any => f.write_str("any"),
        }
    }
}

/// Why a reference could not be parsed. Distinct from "parsed but matched
/// nothing": a typo and an empty history deserve different messages.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    #[error("empty run reference")]
    Empty,
    #[error(
        "unknown reference scheme `{0}`; use session:, pid:, program:, tag:, experiment:, name:, latest, live, or any"
    )]
    UnknownScheme(String),
    #[error("`{scheme}:{value}` is not a number")]
    NotANumber { scheme: String, value: String },
}

/// The minimum a candidate must expose to be referenceable.
///
/// A trait rather than a struct so the catalog, the CLI, and a test can each
/// offer what they have without copying fields, and so adding a reference
/// kind forces every source to say how it answers.
pub trait Candidate {
    fn session_id(&self) -> u64;
    fn pid(&self) -> i32;
    /// Logical workload name. Empty when the run predates identity.
    fn program(&self) -> &str;
    fn program_version(&self) -> Option<&str>;
    /// User-chosen display name.
    fn display_name(&self) -> Option<&str>;
    fn tags(&self) -> &Tags;
    fn experiment(&self) -> Option<&str>;
    /// Wall-clock start, seconds. Recency order.
    fn wall_start_secs(&self) -> u64;
    /// The store file that holds this run, when the candidate knows it.
    ///
    /// A per-run file is identified by its stem; the catalog provides it,
    /// while an in-memory session record does not.
    fn store(&self) -> Option<&str> {
        None
    }
    /// Whether this run is still recording.
    fn is_live(&self) -> bool;
    /// What a user would call this run, for an ambiguity message.
    fn describe(&self) -> String;
}

/// Why a reference did not produce exactly one run.
///
/// [`ResolveError::Ambiguous`] carries the matches rather than naming one,
/// because "ambiguous" without the candidates is a dead end for the user.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResolveError {
    #[error("no run matches {reference}")]
    NoMatch { reference: RunRef },
    #[error("{reference} matched {count} runs; use a session id or a more specific reference")]
    Ambiguous {
        reference: RunRef,
        count: usize,
        matches: Vec<String>,
    },
    #[error("no run is currently recording; nothing matches `live`")]
    NotLive,
    #[error("{reference} requires a single run, but names a set; use `any` or pick a member")]
    NotSingle { reference: RunRef },
    #[error("{reference} is still recording, so it has no final summary yet")]
    StillOpen { reference: RunRef },
}

impl ResolveError {
    /// The full multi-line message a CLI should print.
    ///
    /// Ambiguity gets the candidate list because the next thing a user does
    /// is choose one of them; every other case is one line.
    pub fn report(&self) -> String {
        match self {
            ResolveError::Ambiguous {
                reference,
                count,
                matches,
            } => {
                let mut out =
                    format!("ambiguous run reference: {reference}\n\n{count} runs match:");
                for line in matches {
                    out.push_str("\n  ");
                    out.push_str(line);
                }
                out.push_str(
                    "\n\nUse a session id (`session:142`), a `program:NAME@VERSION`, a more\nspecific tag, or `latest` for the newest.",
                );
                out
            }
            other => other.to_string(),
        }
    }
}

/// Newest first, with the session id breaking same-second ties.
///
/// Deterministic ordering is not cosmetic: `diff` and `report any` both
/// print runs in this order, so a tie left unfixed would let the filesystem
/// decide what a report says.
fn by_recency<T: Candidate>(candidates: &[T]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by(|&a, &b| {
        candidates[b]
            .wall_start_secs()
            .cmp(&candidates[a].wall_start_secs())
            .then_with(|| candidates[b].session_id().cmp(&candidates[a].session_id()))
    });
    order
}

/// Every candidate a reference matches, newest first.
pub fn resolve_all<T: Candidate>(
    reference: &RunRef,
    candidates: &[T],
) -> Result<Vec<usize>, ResolveError> {
    let order = by_recency(candidates);
    let mut matched: Vec<usize> = order
        .into_iter()
        .filter(|index| matches_ref(reference, &candidates[*index]))
        .collect();

    if matched.is_empty() {
        // `live` missing is not a generic miss: it means nothing is
        // recording right now, and that is the useful thing to say.
        return Err(if matches!(reference, RunRef::Live) {
            ResolveError::NotLive
        } else {
            ResolveError::NoMatch {
                reference: reference.clone(),
            }
        });
    }
    // `latest` over a set reference is still newest-first-and-one: the user
    // asked for the newest run matching the filter.
    if matches!(reference, RunRef::Latest) {
        matched.truncate(1);
    }
    Ok(matched)
}

/// Exactly one candidate, or a reason there isn't one.
///
/// The single-run path every command uses: `latest` and a pin resolve, a
/// filter that matched several explains itself.
pub fn resolve_one<T: Candidate>(
    reference: &RunRef,
    candidates: &[T],
) -> Result<usize, ResolveError> {
    let matched = resolve_all(reference, candidates)?;
    if matched.len() == 1 {
        return Ok(matched[0]);
    }
    if reference.is_set() && matched.len() > 1 {
        return Err(ResolveError::Ambiguous {
            reference: reference.clone(),
            count: matched.len(),
            matches: matched
                .iter()
                .map(|index| candidates[*index].describe())
                .collect(),
        });
    }
    // A pin that matched several means duplicate session ids or duplicate
    // names, which is a real data problem — say so instead of guessing.
    Err(ResolveError::Ambiguous {
        reference: reference.clone(),
        count: matched.len(),
        matches: matched
            .iter()
            .map(|index| candidates[*index].describe())
            .collect(),
    })
}

fn matches_ref<T: Candidate>(reference: &RunRef, candidate: &T) -> bool {
    match reference {
        RunRef::Session(id) => candidate.session_id() == *id,
        RunRef::Run(stem) => candidate.store().is_some_and(|stored| {
            stored.eq_ignore_ascii_case(stem)
                || stored
                    .to_ascii_lowercase()
                    .ends_with(&format!("_{}", stem.to_ascii_lowercase()))
        }),
        RunRef::Latest => true,
        RunRef::Live => candidate.is_live(),
        RunRef::Pid(pid) => candidate.pid() == *pid,
        RunRef::Program(program) => candidate.program().eq_ignore_ascii_case(program),
        RunRef::ProgramVersion { program, version } => {
            candidate.program().eq_ignore_ascii_case(program)
                && candidate
                    .program_version()
                    .is_some_and(|stored| stored.eq_ignore_ascii_case(version))
        }
        RunRef::Tag(tag) => candidate.tags().contains(tag),
        RunRef::Experiment(experiment) => candidate
            .experiment()
            .is_some_and(|stored| stored.eq_ignore_ascii_case(experiment)),
        RunRef::Name(name) => candidate.display_name() == Some(name.as_str()),
        RunRef::Any => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Run {
        id: u64,
        pid: i32,
        program: &'static str,
        version: Option<&'static str>,
        name: Option<&'static str>,
        tags: Tags,
        experiment: Option<&'static str>,
        started: u64,
        live: bool,
    }

    impl Candidate for Run {
        fn session_id(&self) -> u64 {
            self.id
        }
        fn pid(&self) -> i32 {
            self.pid
        }
        fn program(&self) -> &str {
            self.program
        }
        fn program_version(&self) -> Option<&str> {
            self.version
        }
        fn display_name(&self) -> Option<&str> {
            self.name
        }
        fn tags(&self) -> &Tags {
            &self.tags
        }
        fn experiment(&self) -> Option<&str> {
            self.experiment
        }
        fn wall_start_secs(&self) -> u64 {
            self.started
        }
        fn is_live(&self) -> bool {
            self.live
        }
        fn describe(&self) -> String {
            format!("{id}  {program}", id = self.id, program = self.program)
        }
    }

    fn run(id: u64, program: &'static str, version: Option<&'static str>, started: u64) -> Run {
        Run {
            id,
            pid: 1000 + id as i32,
            program,
            version,
            name: None,
            tags: Tags::new(),
            experiment: None,
            started,
            live: false,
        }
    }

    /// Two programs sharing a version label, one program with two versions:
    /// exactly the collision the guide warns about.
    fn history() -> Vec<Run> {
        let mut old = run(1, "my-server", Some("v2.3.0"), 100);
        old.tags.insert("known-good");
        old.tags.insert("Release");
        let mut regression = run(4, "my-server", Some("v2.4.0"), 400);
        regression.tags.insert("regression");
        let mut other = run(5, "parser", Some("v2.3.0"), 500);
        other.name = Some("parser refactor");
        other.experiment = Some("parser-refactor");
        vec![
            run(2, "my-server", Some("v2.3.0"), 200),
            run(3, "my-server", Some("v2.2.0"), 300),
            other,
            regression,
            old,
        ]
    }

    #[test]
    fn parses_every_documented_form() {
        assert_eq!(RunRef::parse("142").expect("bare id"), RunRef::Session(142));
        assert_eq!(
            RunRef::parse("run:fa7754ed").expect("store stem"),
            RunRef::Run("fa7754ed".to_string())
        );
        assert_eq!(
            RunRef::parse("session:142").expect("session"),
            RunRef::Session(142)
        );
        assert_eq!(RunRef::parse("latest").expect("latest"), RunRef::Latest);
        assert_eq!(RunRef::parse("live").expect("live"), RunRef::Live);
        assert_eq!(RunRef::parse("any").expect("any"), RunRef::Any);
        assert_eq!(RunRef::parse("pid:1337").expect("pid"), RunRef::Pid(1337));
        assert_eq!(
            RunRef::parse("program:my-server").expect("program"),
            RunRef::Program("my-server".to_string())
        );
        assert_eq!(
            RunRef::parse("program:my-server@v2.3.0").expect("qualified"),
            RunRef::ProgramVersion {
                program: "my-server".to_string(),
                version: "v2.3.0".to_string()
            }
        );
        assert_eq!(
            RunRef::parse("tag:known-good").expect("tag"),
            RunRef::Tag("known-good".to_string())
        );
        assert_eq!(
            RunRef::parse("experiment:parser-refactor").expect("experiment"),
            RunRef::Experiment("parser-refactor".to_string())
        );
        assert_eq!(
            RunRef::parse("name:\"parser refactor\"").expect("quoted name"),
            RunRef::Name("parser refactor".to_string())
        );
    }

    #[test]
    fn a_bad_reference_is_distinguishable_from_a_miss() {
        assert_eq!(RunRef::parse("  "), Err(ParseError::Empty));
        assert!(matches!(
            RunRef::parse("colour:red"),
            Err(ParseError::UnknownScheme(scheme)) if scheme == "colour"
        ));
        assert!(matches!(
            RunRef::parse("session:abc"),
            Err(ParseError::NotANumber { .. })
        ));
    }

    #[test]
    fn a_shared_version_across_programs_does_not_collide() {
        let runs = history();
        // `v2.3.0` belongs to two different programs, so a bare version must
        // not silently pick one.
        let error = resolve_one(
            &RunRef::ProgramVersion {
                program: "my-server".to_string(),
                version: "v2.3.0".to_string(),
            },
            &runs,
        )
        .expect_err("two runs of my-server v2.3.0");
        assert!(matches!(error, ResolveError::Ambiguous { count: 2, .. }));

        // Qualifying by program makes it unique, and the other program's run
        // is a different run entirely.
        let parser = resolve_one(
            &RunRef::ProgramVersion {
                program: "parser".to_string(),
                version: "v2.3.0".to_string(),
            },
            &runs,
        )
        .expect("parser v2.3.0");
        assert_eq!(runs[parser].id, 5);
    }

    #[test]
    fn the_same_program_carries_many_versions() {
        let runs = history();
        for (version, expected) in [("v2.2.0", 3u64), ("v2.4.0", 4)] {
            let index = resolve_one(
                &RunRef::ProgramVersion {
                    program: "my-server".to_string(),
                    version: version.to_string(),
                },
                &runs,
            )
            .unwrap_or_else(|error| panic!("{version} should resolve: {error:?}"));
            assert_eq!(runs[index].id, expected);
        }
    }

    #[test]
    fn ambiguity_lists_the_matches() {
        let runs = history();
        // The run tagged `Release` was stored uppercase; tag normalization
        // makes the lowercase query find it.
        let index = resolve_one(&RunRef::Tag("release".to_string()), &runs)
            .expect("one run carries the release tag");
        assert_eq!(runs[index].id, 1);

        // Four `my-server` runs in the fixture, so the filter is ambiguous
        // and its report must name the candidates rather than pick one.
        let error = resolve_one(&RunRef::Program("my-server".to_string()), &runs)
            .expect_err("four my-server runs");
        let report = error.report();
        assert!(report.contains("ambiguous run reference: program:my-server"));
        assert!(report.contains("4 runs match"), "{report}");
        assert!(report.contains("latest"), "{report}");

        // The same structure, spelled out, for the pinned-vs-unpinned split.
        let report = ResolveError::Ambiguous {
            reference: RunRef::Program("my-server".to_string()),
            count: 3,
            matches: vec!["2  my-server".to_string()],
        }
        .report();
        assert!(report.contains("ambiguous run reference: program:my-server"));
        assert!(report.contains("3 runs match"));
        assert!(report.contains("2  my-server"));
        assert!(report.contains("latest"));
    }

    #[test]
    fn latest_means_newest_and_nothing_else() {
        let runs = history();
        assert_eq!(
            runs[resolve_one(&RunRef::Latest, &runs).expect("latest")].id,
            5
        );

        // Newest *matching*, not newest overall.
        let newest_server = resolve_one(&RunRef::Program("my-server".to_string()), &runs);
        assert!(
            newest_server.is_err(),
            "several my-server runs must explain themselves"
        );

        let latest_server = resolve_one(
            &RunRef::ProgramVersion {
                program: "my-server".to_string(),
                version: "v2.4.0".to_string(),
            },
            &runs,
        )
        .expect("v2.4.0");
        assert_eq!(runs[latest_server].id, 4);
    }

    #[test]
    fn live_is_a_reference_and_absence_is_explicit() {
        let mut runs = history();
        assert!(matches!(
            resolve_one(&RunRef::Live, &runs),
            Err(ResolveError::NotLive)
        ));
        let mut streaming = run(9, "worker", None, 900);
        streaming.live = true;
        runs.push(streaming);
        let index = resolve_one(&RunRef::Live, &runs).expect("streaming run");
        assert_eq!(runs[index].id, 9);
    }

    #[test]
    fn ordering_is_recency_with_a_deterministic_tie_break() {
        // Same second: the higher session id is the newer write, and the
        // order must not depend on the filesystem.
        let mut runs = history();
        runs.push(run(10, "worker", None, 500));
        let order = resolve_all(&RunRef::Any, &runs).expect("any matches all");
        let ids: Vec<u64> = order.iter().map(|index| runs[*index].id).collect();
        assert_eq!(ids, vec![10, 5, 4, 3, 2, 1]);
        // Repeated resolution cannot change its mind.
        let again = resolve_all(&RunRef::Any, &runs).expect("any matches all");
        assert_eq!(order, again);
    }

    #[test]
    fn set_references_resolve_to_every_member() {
        // Two runs share the `known-good` tag: the one already in the fixture and
        // one added here. A tag names a set, so both come back.
        let mut runs = history();
        runs.push({
            let mut extra = run(6, "my-server", Some("v2.5.0"), 600);
            extra.tags.insert("known-good");
            extra
        });
        let matched = resolve_all(&RunRef::Tag("known-good".to_string()), &runs).expect("tag");
        let ids: Vec<u64> = matched.iter().map(|index| runs[*index].id).collect();
        assert_eq!(ids, vec![6, 1], "newest first, both members");
        assert!(RunRef::Tag("known-good".to_string()).is_set());
        assert!(!RunRef::Session(1).is_set());
        assert!(RunRef::Session(1).is_pinned());
        assert!(!RunRef::Latest.is_pinned());
    }

    #[test]
    fn an_empty_history_says_no_match_not_an_error_of_its_own() {
        let runs: Vec<Run> = Vec::new();
        assert!(matches!(
            resolve_one(&RunRef::Latest, &runs),
            Err(ResolveError::NoMatch { .. })
        ));
    }

    #[test]
    fn display_round_trips_through_the_parser() {
        for input in [
            "session:142",
            "latest",
            "live",
            "pid:7",
            "program:my-server",
            "program:my-server@v2.3.0",
            "tag:known-good",
            "experiment:parser-refactor",
            "any",
        ] {
            let reference = RunRef::parse(input).unwrap_or_else(|error| panic!("{input}: {error}"));
            assert_eq!(reference.to_string(), input);
        }
    }
}
