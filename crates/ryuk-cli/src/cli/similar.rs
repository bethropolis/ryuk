use std::process::ExitCode;

use ryuk_analysis::{Fingerprint, fingerprint_cosine};
use ryuk_storage::{ChunkStore, RedbStore, SessionCatalog, SessionMeta, StoragePaths};
use serde::Serialize;
use usage::{Args, RunWith};

use super::store::select_single_ref;
use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_USAGE};
use crate::settings::Settings;
use crate::ui;

const JSON_FORMAT_VERSION: u32 = 1;

#[derive(Args, Debug)]
/// Find runs whose behavior resembles a reference.
pub struct Similar {
    #[usage(long, setting = "store")]
    pub store: Option<String>,

    /// Run reference to find neighbors for; defaults to `latest`.
    #[usage(value_name = "RUN")]
    pub run: Option<String>,

    /// How many neighbors (0 = all). Defaults to 5.
    #[usage(long)]
    pub limit: Option<u64>,

    /// Machine-readable output with a format version and no escapes.
    #[usage(long)]
    pub json: bool,
}

impl<'a> RunWith<&'a Settings> for Similar {
    type Output = ExitCode;

    fn run_with(self, settings: &'a Settings) -> Self::Output {
        run(self, settings)
    }
}

#[derive(Serialize)]
struct JsonNeighbor {
    run: String,
    version: Option<String>,
    started: u64,
    score: f64,
    hash: u64,
}

#[derive(Serialize)]
struct JsonOutput {
    format_version: u32,
    reference: String,
    reference_hash: Option<u64>,
    neighbors: Vec<JsonNeighbor>,
}

fn run(args: Similar, settings: &Settings) -> ExitCode {
    let store = args.store.as_deref().or(settings.store.as_deref());
    // The selection handle owns an open store and holds redb's file
    // lock. Drop it before fingerprinting, which must open the file
    // again; keeping it would fail every fingerprint with a lock error.
    let selected = match select_single_ref(store, args.run.as_deref()) {
        Ok(selected) => selected,
        Err(error) => {
            eprintln!("ryuk: {error}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let base_path = std::path::PathBuf::from(&selected.path);
    let base_meta = selected.session.clone();
    drop(selected);

    let paths = StoragePaths::from_environment();
    // `--store` names the redb file; the catalog scans its parent.
    let catalog_dir = store
        .and_then(|path| std::path::Path::new(path).parent())
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(paths.sessions_dir());
    let catalog = match SessionCatalog::discover(catalog_dir) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ryuk: {e}");
            return ExitCode::from(EXIT_RUN_FAILED);
        }
    };

    let base_fp = fingerprint(&base_path, &base_meta);
    let limit = args.limit.unwrap_or(5) as usize;

    let mut ranked: Vec<(f64, u64, &SessionMeta)> = catalog
        .sessions()
        .iter()
        // Session ids restart in every file. Identity is `(path, id)`, not
        // `id` alone — in a one-file-per-run catalog every id is 0, and
        // filtering on it discarded every candidate (REVIEW §2.6).
        .filter(|session| session.path != base_path || session.meta.id != base_meta.id)
        .filter_map(|session| {
            let fp = fingerprint(&session.path, &session.meta)?;
            let score = base_fp
                .as_ref()
                .map(|base| fingerprint_cosine(base, &fp))
                .unwrap_or(0.0);
            Some((score, fp.hash, &session.meta))
        })
        .collect();
    ranked.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let take = if limit == 0 || limit > ranked.len() {
        ranked.len()
    } else {
        limit
    };

    if args.json {
        let output = JsonOutput {
            format_version: JSON_FORMAT_VERSION,
            reference: base_meta.label(),
            reference_hash: base_fp.as_ref().map(|fp| fp.hash),
            neighbors: ranked
                .iter()
                .take(take)
                .map(|(score, hash, meta)| JsonNeighbor {
                    run: meta.label(),
                    version: meta
                        .identity
                        .program_version
                        .as_ref()
                        .map(|version| version.value.clone()),
                    started: meta.wall_start_secs,
                    score: *score,
                    hash: *hash,
                })
                .collect(),
        };
        match serde_json::to_string(&output) {
            Ok(json) => println!("{json}"),
            Err(error) => {
                eprintln!("ryuk: cannot serialize similarity: {error}");
                return ExitCode::from(EXIT_RUN_FAILED);
            }
        }
        return ExitCode::from(EXIT_OK);
    }

    println!(
        "{}",
        ui::paint(ui::Style::Emphasis, "RYUK SIMILAR — Nearest behavior")
    );
    println!("{}", ui::rule(78));
    println!("  Reference  {}", base_meta.label());
    println!("  Program   {}", base_meta.identity.program.value);
    if base_fp.is_none() {
        // Absence must read as absence: a zero score would look like a
        // measurement of complete difference (AGENTS.md §3.5).
        println!();
        println!(
            "  {}",
            ui::paint(
                ui::Style::Caveat,
                "fingerprints need recorded samples; neighbors cannot be ranked"
            )
        );
        println!("{}", ui::rule(78));
        return ExitCode::from(EXIT_OK);
    }
    println!();

    println!(
        "  {:<6} {:<24} {:<12} {:>8}",
        "score", "Run", "version", "started"
    );
    println!("  {}", ui::rule(78));
    for (score, _, meta) in ranked.iter().take(take) {
        println!(
            "  {:>5.1}% {:<24} {:<12} {}",
            score * 100.0,
            meta.label(),
            meta.identity
                .program_version
                .as_ref()
                .map(|v| v.value.as_str())
                .unwrap_or("—"),
            ui::fmt_civil_time(meta.wall_start_secs),
        );
    }
    if take == 0 {
        println!("  (no other runs in history)");
    }
    println!("{}", ui::rule(78));
    println!("  scores are cosine similarity over bucketed CPU/RSS shape, not equivalence claims");
    ExitCode::from(EXIT_OK)
}

/// Build a bounded fingerprint from the stored samples of one session.
///
/// The producer's `CLK_TCK` is not persisted in `SessionMeta` yet, so a
/// run recorded on another machine with a different tick rate would
/// fingerprint differently on CPU. That limitation is real and should
/// be recorded when cross-machine similarity matters; locally the
/// current tick rate is correct.
fn fingerprint(path: &std::path::Path, session: &SessionMeta) -> Option<Fingerprint> {
    let (Some(start), Some(end)) = (session.monotonic_start_nanos, session.monotonic_end_nanos)
    else {
        return None;
    };
    let backend = RedbStore::open_read_only(path).ok()?;
    backend.scope_to_boot(session.boot_id.as_ref());
    let read = backend
        .read_range(
            ryuk_core::time::MonotonicTimestamp::from_nanos(start),
            ryuk_core::time::MonotonicTimestamp::from_nanos(end),
        )
        .ok()?;
    let _ = read.corrupt_chunks_skipped;
    Fingerprint::from_samples(&read.samples, ryuk_collect::clock_ticks_per_second())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryuk_analysis::FingerprintBucket;

    #[test]
    fn json_reports_a_format_version() {
        let output = JsonOutput {
            format_version: JSON_FORMAT_VERSION,
            reference: "worker".to_string(),
            reference_hash: Some(42),
            neighbors: vec![JsonNeighbor {
                run: "worker-2".to_string(),
                version: None,
                started: 1_700_000_000,
                score: 0.75,
                hash: 7,
            }],
        };
        let json = serde_json::to_string(&output).expect("serialize");
        assert!(json.contains("\"format_version\":1"));
        assert!(json.contains("\"score\":0.75"));
    }

    #[test]
    fn fingerprint_buckets_serialize_with_absence() {
        let bucket = FingerprintBucket {
            cpu_mean_percent: Some(12.5),
            rss_mean_bytes: None,
        };
        let json = serde_json::to_string(&bucket).expect("serialize");
        assert!(json.contains("\"rss_mean_bytes\":null"));
    }
}
