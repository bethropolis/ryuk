use std::process::ExitCode;

use ryuk_storage::{RedbStore, SessionCatalog, SessionMeta, StoragePaths};
use usage::{Args, RunWith};

use super::store::select_single_ref;
use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_USAGE};
use crate::settings::Settings;
use crate::ui;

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
}

impl<'a> RunWith<&'a Settings> for Similar {
    type Output = ExitCode;

    fn run_with(self, settings: &'a Settings) -> Self::Output {
        run(self, settings)
    }
}

fn run(args: Similar, settings: &Settings) -> ExitCode {
    let store = args.store.as_deref().or(settings.store.as_deref());
    let selected = match select_single_ref(store, args.run.as_deref()) {
        Ok(selected) => selected,
        Err(error) => {
            eprintln!("ryuk: {error}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let base_meta = selected.session;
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

    println!(
        "{}",
        ui::paint(ui::Style::Emphasis, "RYUK SIMILAR — Nearest behavior")
    );
    println!("{}", ui::rule(78));
    println!("  Reference  {}", base_meta.label());
    println!("  Program   {}", base_meta.identity.program.value);
    if store.is_none() {
        // A fingerprint needs samples. Without a store every score would
        // be 0.0, which reads as "measured, and completely different" —
        // absence must say so instead (AGENTS.md §3.5).
        println!();
        println!(
            "  {}",
            ui::paint(
                ui::Style::Caveat,
                "no --store: fingerprints need samples, so neighbors cannot be ranked"
            )
        );
        println!("{}", ui::rule(78));
        return ExitCode::from(EXIT_OK);
    }
    println!();

    // A bounded behavior vector: whole-run CPU mean, last RSS, and
    // wakeups, each scaled by a fixed divisor so the dot product is
    // comparable across runs. It is a coarse shape, not a claim of
    // equivalence; a proper bucketed fingerprint arrives with Stage H.
    let base_fp = fingerprint(store, &base_meta);
    let limit = args.limit.unwrap_or(5) as usize;

    let mut ranked: Vec<(f64, &SessionMeta)> = catalog
        .sessions()
        .iter()
        .map(|s| &s.meta)
        .filter(|meta| meta.id != base_meta.id)
        .map(|meta| {
            let fp = fingerprint(store, meta);
            (cosine(&base_fp, &fp), meta)
        })
        .collect();
    ranked.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

    println!(
        "  {:<6} {:<24} {:<12} {:>8}",
        "score", "Run", "version", "started"
    );
    println!("  {}", ui::rule(78));
    let take = if limit == 0 || limit > ranked.len() {
        ranked.len()
    } else {
        limit
    };
    for (score, meta) in ranked.iter().take(take) {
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
    println!(
        "  scores are cosine similarity over normalized CPU/RSS/wakeup totals, not equivalence claims"
    );
    ExitCode::from(EXIT_OK)
}

fn fingerprint(store: Option<&str>, session: &SessionMeta) -> Vec<f64> {
    let (Some(start), Some(end)) = (session.monotonic_start_nanos, session.monotonic_end_nanos)
    else {
        return Vec::new();
    };
    let path = match store {
        Some(p) => p.to_string(),
        None => return Vec::new(),
    };
    let backend = match RedbStore::open_read_only(std::path::Path::new(&path)) {
        Ok(b) => b,
        Err(_) => return Vec::new(),
    };
    backend.scope_to_boot(session.boot_id.as_ref());
    let analysis = match ryuk_analysis::summarize_range(
        &backend,
        ryuk_core::time::MonotonicTimestamp::from_nanos(start),
        ryuk_core::time::MonotonicTimestamp::from_nanos(end),
        ryuk_collect::clock_ticks_per_second(),
    ) {
        Ok(a) => a,
        Err(_) => return Vec::new(),
    };
    // One component per available metric. A component is simply absent
    // when that side did not collect the metric — cosine then compares
    // only shared dimensions rather than inventing a zero for absence.
    let mut fp = Vec::new();
    if let Some(cpu) = analysis.summary.cpu.and_then(|c| c.mean_percent) {
        fp.push(cpu / 100.0);
    }
    if let Some(rss) = analysis.summary.memory.rss.map(|m| m.last_bytes as f64) {
        fp.push(rss / (1024.0 * 1024.0 * 1024.0));
    }
    if let Some(wakeups) = session.scheduler.as_ref().map(|s| s.wakeups as f64) {
        fp.push(wakeups.min(10000.0) / 10000.0);
    }
    fp
}

fn cosine(a: &[f64], b: &[f64]) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let len = a.len().min(b.len());
    let mut dot = 0.0;
    let mut na = 0.0;
    let mut nb = 0.0;
    for i in 0..len {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    let denom = (na.sqrt() * nb.sqrt()).max(1e-12);
    (dot / denom).clamp(-1.0, 1.0)
}
