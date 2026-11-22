//! Shared CLI argument types: target, identity, and duration parsing.

use std::time::Duration;

/// A process to watch, given on the command line as a numeric PID.
///
/// Later phases accept other target forms (spawning a command); Phase 1
/// watches a process that already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetSpec {
    /// The numeric process id.
    pub pid: i32,
}

/// Why a command-line word could not be read as a target process.
#[derive(Debug)]
pub struct TargetSpecError(String);

impl std::fmt::Display for TargetSpecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TargetSpecError {}

impl std::str::FromStr for TargetSpec {
    type Err = TargetSpecError;

    fn from_str(word: &str) -> Result<Self, Self::Err> {
        match word.parse::<i32>() {
            Ok(pid) if pid > 0 => Ok(TargetSpec { pid }),
            _ => Err(TargetSpecError(format!(
                "'{word}' is not a process id (a numeric PID is required)"
            ))),
        }
    }
}

/// Identity flags shared by every command that creates a run.
///
/// One struct, one application rule: explicit flags fill the identity first,
/// discovery fills what is left, and whatever remains falls back to the
/// process name. Discovery hooks slot between the two without touching the
/// call sites — which is why the launch context they need travels here too.
#[derive(Debug, Clone, Default)]
pub(crate) struct IdentityArgs {
    pub program: Option<String>,
    pub version: Option<String>,
    pub tag: Vec<String>,
    pub name: Option<String>,
    pub experiment: Option<String>,
    /// Which command created the run: `run`, `watch`, `attach`, `daemon`.
    /// Record provenance for the environment section, not a metric.
    pub launcher: &'static str,
    /// `argv[0]` of a launched child (`run` only): the program-name
    /// discovery source when no explicit `--program` was given.
    pub argv0: Option<String>,
}

impl IdentityArgs {
    /// Apply explicit values onto a provisional identity. Empty strings are
    /// refused rather than stored: an empty program name is not a name, and
    /// storing one would make the run anonymous-by-accident.
    pub fn apply(&self, identity: &mut ryuk_core::identity::RunIdentity) {
        use ryuk_core::identity::Attributed;

        if let Some(program) = self
            .program
            .as_ref()
            .map(|name| name.trim())
            .filter(|name| !name.is_empty())
        {
            identity.program = Attributed::user(program.to_string());
        }
        if let Some(version) = self
            .version
            .as_ref()
            .map(|version| version.trim())
            .filter(|version| !version.is_empty())
        {
            identity.program_version = Some(Attributed::user(version.to_string()));
        }
        if let Some(name) = self
            .name
            .as_ref()
            .map(|name| name.trim())
            .filter(|name| !name.is_empty())
        {
            identity.display_name = Some(Attributed::user(name.to_string()));
        }
        if let Some(experiment) = self
            .experiment
            .as_ref()
            .map(|experiment| experiment.trim())
            .filter(|experiment| !experiment.is_empty())
        {
            identity.experiment = Some(Attributed::user(experiment.to_string()));
        }
        for tag in &self.tag {
            identity.tags.insert(tag);
        }
    }
}

pub(crate) fn parse_duration(text: &str) -> Result<Duration, String> {
    let mut rest = text.trim();
    if rest.is_empty() {
        return Err("empty duration (try \"10s\")".to_string());
    }

    let mut total_ms: u64 = 0;
    while !rest.is_empty() {
        let digits_end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if digits_end == 0 {
            return Err(format!(
                "'{text}' is not a duration (expected a number, e.g. \"10s\")"
            ));
        }
        let value: u64 = rest[..digits_end]
            .parse()
            .map_err(|_| format!("'{text}' is not a duration (number too large)"))?;
        rest = &rest[digits_end..];

        let unit_ms: u64 = if let Some(tail) = rest.strip_prefix("ms") {
            rest = tail;
            1
        } else if let Some(tail) = rest.strip_prefix('s') {
            rest = tail;
            1_000
        } else if let Some(tail) = rest.strip_prefix('m') {
            rest = tail;
            60_000
        } else if let Some(tail) = rest.strip_prefix('h') {
            rest = tail;
            3_600_000
        } else if rest.is_empty() {
            // A bare number counts as seconds: `--duration 30`.
            1_000
        } else {
            return Err(format!(
                "'{text}' has an unknown unit in {rest:?} (use ms, s, m, or h)"
            ));
        };
        total_ms = total_ms.saturating_add(value.saturating_mul(unit_ms));
    }

    if total_ms == 0 {
        return Err(format!("duration '{text}' must be greater than zero"));
    }
    Ok(Duration::from_millis(total_ms))
}
