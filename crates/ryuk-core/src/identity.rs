//! Run identity: four layers, kept apart on purpose.
//!
//! A process instance, a logical workload, a version label, and one session
//! are four different things, and a profiler that collapses them cannot say
//! "the same program, a new version" or "that was a regression" months later.
//! So this module keeps them apart:
//!
//! ```text
//! process identity   pid, start_time, comm, cmdline   (ryuk-storage)
//! workload identity  program                           (here)
//! program version    opaque user label                 (here)
//! session identity   id, start time, display label     (here + storage)
//! ```
//!
//! Everything is an opaque string. A version is *not* a semantic version and
//! a program name is *not* a `comm`; parsing either would invent ordering
//! the user never stated.
//!
//! Pure data plus pure normalization. No I/O, and no filesystem — where a
//! value came from is carried as data ([`Source`]), never looked up.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

/// Where a metadata value came from.
///
/// Carried rather than assumed: a version the user typed and a version a
/// heuristic guessed both *look* like a version, and a comparison that
/// cannot tell them apart would trust the weaker one. `Unknown` exists
/// because records written before provenance was recorded legitimately have
/// none — and absent means unknown, never "user supplied".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The user said so, explicitly.
    User,
    /// A discovery hook found it (git state, package metadata, …).
    Discovered,
    /// Read from the observed process (`comm`, `cmdline`).
    Process,
    /// Derived by ryuk from other fields.
    Generated,
    /// The record predates provenance tracking. Not the same as any of the
    /// above, and never a claim that the user supplied it.
    #[default]
    Unknown,
}

impl Source {
    /// One word for display. "unknown" is a real answer here, not a gap to
    /// paper over with the most flattering option.
    pub fn label(self) -> &'static str {
        match self {
            Source::User => "user",
            Source::Discovered => "discovered",
            Source::Process => "process",
            Source::Generated => "generated",
            Source::Unknown => "unknown",
        }
    }
}

/// A value together with where it came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attributed<T> {
    pub value: T,
    #[serde(default)]
    pub source: Source,
}

/// An absent attributed value. `String`'s default is empty, and an empty
/// program name is exactly the "not known" state this type must default to —
/// distinct from a program the user named as empty, which is rejected on the
/// way in rather than stored.
impl<T: Default> Default for Attributed<T> {
    fn default() -> Self {
        Self {
            value: T::default(),
            source: Source::Unknown,
        }
    }
}

impl<T> Attributed<T> {
    pub fn new(value: T, source: Source) -> Self {
        Self { value, source }
    }

    pub fn user(value: impl Into<T>) -> Self {
        Self::new(value.into(), Source::User)
    }

    pub fn process(value: impl Into<T>) -> Self {
        Self::new(value.into(), Source::Process)
    }
}

/// A normalized set of tags: trimmed, lowercased, deduplicated, and kept in
/// a deterministic order.
///
/// Lowercasing is normalization, not interpretation: it makes `tag:Release`
/// and `tag:release` the same tag rather than two tags that happen to look
/// alike. Sorting is what makes a run's tag list render identically every
/// time, which is what makes a diff of two runs meaningful.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Tags(BTreeSet<String>);

impl Tags {
    pub fn new() -> Self {
        Self::default()
    }

    /// Normalize one tag. Empty and whitespace-only input is dropped: an
    /// empty tag is not a tag, and storing one would make a run's tag list
    /// disagree with itself across a round trip.
    fn normalize(tag: &str) -> Option<String> {
        let trimmed = tag.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(trimmed.to_lowercase())
    }

    /// Add a tag, ignoring empty input and duplicates.
    pub fn insert(&mut self, tag: &str) -> bool {
        let Some(normalized) = Self::normalize(tag) else {
            return false;
        };
        self.0.insert(normalized)
    }

    pub fn remove(&mut self, tag: &str) -> bool {
        match Self::normalize(tag) {
            Some(normalized) => self.0.remove(&normalized),
            None => false,
        }
    }

    /// Membership test, normalizing the query the same way insertion does.
    pub fn contains(&self, tag: &str) -> bool {
        Self::normalize(tag).is_some_and(|normalized| self.0.contains(&normalized))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Deterministic order: sorted.
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }

    /// `a, b, c` for display, or an empty string when there are none — so a
    /// caller can print the field unconditionally and let absence show as
    /// absence.
    pub fn display(&self) -> String {
        self.iter().collect::<Vec<_>>().join(", ")
    }
}

impl FromIterator<String> for Tags {
    fn from_iter<I: IntoIterator<Item = String>>(iter: I) -> Self {
        let mut tags = Self::new();
        for tag in iter {
            tags.insert(&tag);
        }
        tags
    }
}

impl<'a> FromIterator<&'a str> for Tags {
    fn from_iter<I: IntoIterator<Item = &'a str>>(iter: I) -> Self {
        let mut tags = Self::new();
        for tag in iter {
            tags.insert(tag);
        }
        tags
    }
}

impl fmt::Display for Tags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display())
    }
}

/// The four layers of run identity, minus the process layer.
///
/// `program` is what is being measured as a logical workload and is not
/// required to equal `comm`. `program_version` is an opaque label. A user who
/// wants a stable name across refactors sets `display_name`; nothing else
/// overwrites it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunIdentity {
    /// Logical workload name. Generated from `comm` when not supplied, and
    /// then attributed to [`Source::Generated`] rather than claimed as user
    /// input.
    #[serde(default)]
    pub program: Attributed<String>,
    /// The user's version label, opaque and unparsed.
    #[serde(default)]
    pub program_version: Option<Attributed<String>>,
    /// User-chosen name. Never overwritten by metadata changes.
    #[serde(default)]
    pub display_name: Option<Attributed<String>>,
    /// Free-form labels; see [`Tags`].
    #[serde(default)]
    pub tags: Tags,
    /// Optional experiment/group membership, by name. A reference, not a
    /// copy: run data is never duplicated into a group.
    #[serde(default)]
    pub experiment: Option<Attributed<String>>,
}

impl RunIdentity {
    /// Identity for a run with no user-supplied metadata: the program name
    /// is read from the process name and attributed to [`Source::Process`],
    /// not claimed as user input.
    pub fn from_comm(comm: &str) -> Self {
        Self {
            program: Attributed::process(normalize_program(comm)),
            ..Self::default()
        }
    }

    pub fn with_program(mut self, program: impl Into<String>) -> Self {
        self.program = Attributed::user(program.into());
        self
    }

    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.program_version = Some(Attributed::user(version.into()));
        self
    }

    pub fn with_tag(mut self, tag: &str) -> Self {
        self.tags.insert(tag);
        self
    }

    pub fn with_experiment(mut self, experiment: impl Into<String>) -> Self {
        self.experiment = Some(Attributed::user(experiment.into()));
        self
    }

    /// Fill `program` from a fallback only if nothing set it. Never
    /// overwrites: the precedence is explicit CLI > discovery > process >
    /// generated (RYUK_FEATURE_GUIDE §5.2), and this is the last step of it.
    pub fn ensure_program(&mut self, comm: &str) {
        if self.program.value.trim().is_empty() {
            self.program = Attributed::new(normalize_program(comm), Source::Generated);
        }
    }

    /// What a human sees for this run.
    ///
    /// A user-chosen `display_name` wins outright — it was chosen *because*
    /// the generated form was wrong. Otherwise the generated label is
    /// `program version`, or just `program` when there is no version, or the
    /// process name when there is no program either. Deterministic: the same
    /// identity always renders the same label.
    pub fn label(&self) -> String {
        if let Some(name) = self
            .display_name
            .as_ref()
            .filter(|n| !n.value.trim().is_empty())
        {
            return name.value.clone();
        }
        let program = self.program.value.trim();
        if program.is_empty() {
            return "(unidentified)".to_string();
        }
        match self
            .program_version
            .as_ref()
            .map(|version| version.value.trim())
            .filter(|version| !version.is_empty())
        {
            Some(version) => format!("{program} {version}"),
            None => program.to_string(),
        }
    }

    /// `program@version`, the canonical way to name a workload build in a
    /// reference. Falls back to the bare program with no version to claim.
    pub fn qualified(&self) -> String {
        match self
            .program_version
            .as_ref()
            .map(|version| version.value.trim())
            .filter(|version| !version.is_empty())
        {
            Some(version) => format!("{}@{version}", self.program.value.trim()),
            None => self.program.value.trim().to_string(),
        }
    }

    /// Whether this identity carries nothing a user would recognize.
    pub fn is_anonymous(&self) -> bool {
        self.program.value.trim().is_empty() && self.display_name.is_none()
    }

    /// Fill gaps from discovery. The precedence is explicit CLI first, then
    /// discovery, then the process name, then the generated fallback — and
    /// this is the discovery step: anything the user said (`Source::User`)
    /// is left alone, while the process-name fallback and empty fields
    /// yield to what discovery found.
    ///
    /// Discovery never invents a display name: a generated name would
    /// masquerade as a choice, and the label already falls back without one.
    pub fn apply_discovery(&mut self, discovery: &Discovery) {
        if let Some(program) = discovery.program.as_deref()
            && self.program.source != Source::User
        {
            self.program = Attributed::new(program.to_string(), Source::Discovered);
        }
        if self.program_version.is_none()
            && let Some(version) = discovery.version.as_deref()
        {
            self.program_version = Some(Attributed::new(version.to_string(), Source::Discovered));
        }
        if self.experiment.is_none()
            && let Some(experiment) = discovery.experiment.as_deref()
        {
            self.experiment = Some(Attributed::new(experiment.to_string(), Source::Discovered));
        }
        for tag in &discovery.tags {
            self.tags.insert(tag);
        }
    }
}

/// What the discovery hooks found: environment variables, launch context,
/// repository state — everything below explicit CLI flags in precedence
/// (RYUK_FEATURE_GUIDE §5.2).
///
/// Pure data: how it is *found* (subprocesses, `std::env`) lives in
/// `ryuk-collect`, but what it *means* and how it merges is decided here,
/// where it can be unit-tested without touching a process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Discovery {
    /// Program guess: `RYUK_PROGRAM`, else the launched command's basename.
    pub program: Option<String>,
    /// Version label from `RYUK_VERSION`. Never a git hash smuggled in as
    /// a version: repository state has its own home ([`RunEnvironment`]).
    pub version: Option<String>,
    /// Group membership from `RYUK_EXPERIMENT`.
    pub experiment: Option<String>,
    /// Extra tags from `RYUK_TAGS` (comma- or whitespace-separated).
    pub tags: Vec<String>,
}

/// Build a [`Discovery`] from an environment lookup and an optional
/// launched-command path.
///
/// The lookup is a parameter rather than `std::env` directly so tests can
/// supply a fake environment: discovery rules must be testable without
/// mutating the test process's own variables. Empty and whitespace-only
/// values are dropped — an exported-but-empty `RYUK_VERSION` is not a
/// version, and storing one would make the run claim a label it has not.
pub fn discover_identity(
    get_env: impl Fn(&str) -> Option<String>,
    argv0: Option<&str>,
) -> Discovery {
    fn present(value: Option<String>) -> Option<String> {
        value
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    }
    let program = present(get_env("RYUK_PROGRAM")).or_else(|| {
        argv0
            .and_then(|argv0| argv0.rsplit('/').next())
            .map(str::trim)
            .filter(|base| !base.is_empty())
            .map(str::to_string)
    });
    let tags = get_env("RYUK_TAGS")
        .map(|raw| {
            raw.split([',', ' ', '\t', '\n'])
                .filter(|tag| !tag.trim().is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Discovery {
        program,
        version: present(get_env("RYUK_VERSION")),
        experiment: present(get_env("RYUK_EXPERIMENT")),
        tags,
    }
}

/// The context a run was measured under: enough to judge whether two runs
/// are comparable, never secrets (RYUK_FEATURE_GUIDE §12).
///
/// Every field is optional because every source can fail: no kernel string
/// on an exotic platform, no git state outside a repository, no launcher
/// on a pre-environment record. Absent stays absent — a comparison that
/// cannot see the kernel must say so, not assume it matched.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunEnvironment {
    /// `uname -r` at capture time, e.g. `6.8.0-52-generic`.
    #[serde(default)]
    pub kernel_release: Option<String>,
    /// Full commit hash of the working directory's repository, if any.
    #[serde(default)]
    pub git_commit: Option<String>,
    /// Current branch, if any. Absent on a detached HEAD — which is itself
    /// information, distinct from "not a repository" (both absent).
    #[serde(default)]
    pub git_branch: Option<String>,
    /// Whether `git status --porcelain` came back empty. `None` means the
    /// question could not be asked, not "dirty".
    #[serde(default)]
    pub git_clean: Option<bool>,
    /// Which command created the run: `run`, `watch`, `attach`, `daemon`.
    #[serde(default)]
    pub launcher: Option<String>,
    /// The ryuk version that captured the run.
    #[serde(default)]
    pub ryuk_version: Option<String>,
    /// Milliseconds between samples, as resolved for the run (flag
    /// overriding setting). Two runs on different cadences sampled
    /// different realities; a comparison must say so.
    #[serde(default)]
    pub interval_ms: Option<u64>,
    /// Watchers collected, sorted. `None` means unrecorded, not "none".
    #[serde(default)]
    pub watchers: Option<Vec<String>>,
}

impl RunEnvironment {
    /// Short commit hash for display. The stored value stays full —
    /// evidence keeps its precision, only the rendering truncates.
    pub fn short_commit(&self) -> Option<&str> {
        self.git_commit.as_deref().map(|commit| {
            let end = commit
                .char_indices()
                .nth(12)
                .map_or(commit.len(), |(index, _)| index);
            &commit[..end]
        })
    }

    /// Whether anything at all was discovered. A record with nothing known
    /// renders as unavailable, not as an empty section.
    pub fn is_empty(&self) -> bool {
        self.kernel_release.is_none()
            && self.git_commit.is_none()
            && self.git_branch.is_none()
            && self.git_clean.is_none()
            && self.launcher.is_none()
            && self.ryuk_version.is_none()
            && self.interval_ms.is_none()
            && self.watchers.is_none()
    }
}

/// Turn a process name into a usable program name.
///
/// Linux `comm` is capped at 15 bytes and may contain spaces and separators,
/// which would make a program name ambiguous to type on a command line.
/// Spaces and `/` become `-`; nothing else about the name is interpreted.
pub fn normalize_program(comm: &str) -> String {
    let cleaned: String = comm
        .trim()
        .chars()
        .map(|c| {
            if c.is_whitespace() || c == '/' {
                '-'
            } else {
                c
            }
        })
        .collect();
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_normalize_case_trim_and_duplicates() {
        let mut tags = Tags::new();
        assert!(tags.insert("Release"), "first insert is new");
        // Same tag, different spelling: normalization collapses it, and a
        // duplicate reports false rather than growing the set.
        assert!(!tags.insert(" release "));
        assert!(!tags.insert("   "), "whitespace is not a tag");
        assert_eq!(tags.len(), 1);
        assert!(tags.contains("RELEASE"));
        assert_eq!(tags.display(), "release");
    }

    #[test]
    fn tag_order_is_deterministic() {
        let tags: Tags = ["release", "cache-on", "baseline"].into_iter().collect();
        assert_eq!(tags.display(), "baseline, cache-on, release");
        // Order comes from the set, not from insertion order, so two runs
        // tagged the same way render the same string.
        let other: Tags = ["baseline", "release", "cache-on"].into_iter().collect();
        assert_eq!(tags, other);
    }

    #[test]
    fn label_prefers_display_name_then_program_and_version() {
        let mut identity = RunIdentity::from_comm("my-server");
        assert_eq!(identity.label(), "my-server");
        identity.program_version = Some(Attributed::user("v2.3.0"));
        assert_eq!(identity.label(), "my-server v2.3.0");
        assert_eq!(identity.qualified(), "my-server@v2.3.0");
        identity.display_name = Some(Attributed::user("parser refactor / cache-on"));
        assert_eq!(identity.label(), "parser refactor / cache-on");
    }

    #[test]
    fn generated_program_is_not_claimed_as_user_input() {
        // `ensure_program` fills from the name it is given and attributes
        // the fill as generated: a fallback, not user input and not a
        // claim about the process either.
        let mut identity = RunIdentity::default();
        assert!(identity.is_anonymous());
        identity.ensure_program("worker");
        assert_eq!(identity.program.value, "worker");
        assert_eq!(
            identity.program.source,
            Source::Generated,
            "a program ryuk invented must not read as user-supplied"
        );
        assert!(!identity.is_anonymous());
    }

    #[test]
    fn ensure_program_never_overwrites_a_supplied_one() {
        let mut identity = RunIdentity::default().with_program("my-server");
        identity.ensure_program("worker");
        assert_eq!(identity.program.value, "my-server");
        assert_eq!(identity.program.source, Source::User);
    }

    #[test]
    fn discovery_yields_to_explicit_flags_but_beats_the_process_name() {
        // Explicit program stays user-supplied; discovered version and
        // experiment fill the gaps they are allowed to fill.
        let mut identity = RunIdentity::from_comm("worker").with_program("my-server");
        let discovery = Discovery {
            program: Some("env-server".to_string()),
            version: Some("v9.9.9".to_string()),
            experiment: Some("parser-refactor".to_string()),
            tags: vec!["nightly".to_string()],
        };
        identity.apply_discovery(&discovery);
        assert_eq!(identity.program.value, "my-server");
        assert_eq!(identity.program.source, Source::User);
        assert_eq!(
            identity
                .program_version
                .as_ref()
                .map(|version| (version.value.as_str(), version.source)),
            Some(("v9.9.9", Source::Discovered))
        );
        assert!(identity.tags.contains("nightly"));

        // No explicit program: the process-name fallback yields, and the
        // winner is attributed as discovered — not claimed as user input.
        let mut identity = RunIdentity::from_comm("worker");
        identity.apply_discovery(&discovery);
        assert_eq!(identity.program.value, "env-server");
        assert_eq!(identity.program.source, Source::Discovered);
    }

    #[test]
    fn discovery_never_invents_a_display_name() {
        let mut identity = RunIdentity::from_comm("worker");
        let discovery = Discovery {
            program: Some("env-server".to_string()),
            version: None,
            experiment: None,
            tags: Vec::new(),
        };
        identity.apply_discovery(&discovery);
        assert_eq!(identity.display_name, None);
        assert_eq!(identity.label(), "env-server");
    }

    #[test]
    fn discover_identity_reads_env_and_argv0_with_empty_refused() {
        use std::collections::HashMap;
        let env: HashMap<&str, &str> = [
            ("RYUK_VERSION", "  v1.2.3  "),
            ("RYUK_EXPERIMENT", ""),
            ("RYUK_TAGS", "release,  cache-on\nci"),
        ]
        .into_iter()
        .collect();
        let discovery = discover_identity(
            |name| env.get(name).map(|value| (*value).to_string()),
            Some("/usr/bin/my-server"),
        );
        // No RYUK_PROGRAM: the launched command's basename fills in.
        assert_eq!(discovery.program.as_deref(), Some("my-server"));
        assert_eq!(discovery.version.as_deref(), Some("v1.2.3"));
        // Exported-but-empty is not a value.
        assert_eq!(discovery.experiment, None);
        assert_eq!(discovery.tags, vec!["release", "cache-on", "ci"]);

        // An explicit RYUK_PROGRAM beats argv0; no argv0 at all is fine.
        let discovery =
            discover_identity(|name| env.get(name).map(|value| (*value).to_string()), None);
        assert_eq!(discovery.program, None);
    }

    #[test]
    fn short_commit_truncates_display_only() {
        let environment = RunEnvironment {
            git_commit: Some("8c1f2a9b4d3e5f60718293a4b5c6d7e8f90a1b2c".to_string()),
            ..RunEnvironment::default()
        };
        assert_eq!(environment.short_commit(), Some("8c1f2a9b4d3e"));
        assert_eq!(environment.git_commit.as_deref().unwrap().len(), 40);
        assert!(RunEnvironment::default().is_empty());
        assert!(!environment.is_empty());
    }

    #[test]
    fn a_display_name_survives_metadata_changes() {
        // The rule from the guide: renaming is a statement by the user, and
        // a later metadata edit must not quietly revert it.
        let mut identity = RunIdentity::from_comm("worker").with_version("v1");
        identity.display_name = Some(Attributed::user("the good one"));
        identity.ensure_program("renamed-binary");
        identity.program_version = Some(Attributed::user("v2"));
        assert_eq!(identity.label(), "the good one");
    }

    #[test]
    fn unknown_provenance_is_distinct_from_user() {
        let identity: RunIdentity = serde_json::from_str("{}").expect("default decodes");
        assert_eq!(identity.program.source, Source::Unknown);
        assert_ne!(Source::Unknown, Source::User);
        // An anonymous record labels itself as unidentified rather than
        // inventing a program name.
        assert_eq!(identity.label(), "(unidentified)");
    }

    #[test]
    fn program_names_are_typed_cleanly() {
        assert_eq!(normalize_program("my server"), "my-server");
        assert_eq!(normalize_program("a/b"), "a-b");
        assert_eq!(normalize_program("  worker  "), "worker");
    }

    #[test]
    fn identity_round_trips_through_json() {
        let identity = RunIdentity::from_comm("worker")
            .with_program("my-server")
            .with_version("nightly-2026-10-05")
            .with_tag("Known-Good")
            .with_experiment("parser-refactor");
        let json = serde_json::to_string(&identity).expect("serialize");
        let back: RunIdentity = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(identity, back);
        assert_eq!(back.label(), "my-server nightly-2026-10-05");
        assert!(back.tags.contains("known-good"));
        assert_eq!(
            back.experiment.map(|experiment| experiment.value),
            Some("parser-refactor".to_string())
        );
    }
}
