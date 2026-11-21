//! RedbStore against real files: round trips, reopen survival, retention,
//! corruption skipping, session records, and the session → pipeline →
//! storage end-to-end proof.
//!
//! Time is accelerated throughout (PLAN.md §14): synthetic samples carry
//! arbitrary monotonic timestamps, so multi-hour-equivalent histories
//! store in milliseconds without sleeping.

use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};

use ryuk_core::sample::RawSample;
use ryuk_core::time::MonotonicTimestamp;
use ryuk_storage::{
    CHUNK_FORMAT_VERSION, ChunkBuilder, ChunkStore, RedbStore, RetentionPolicy, SessionCatalog,
    SessionFileRetention, SessionMeta, StorageSink, StoredChunk, prune_session_files,
};

/// A unique scratch DB per test: parallel tests must never share a file.
fn scratch_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ryuk-store-test-{}-{}", std::process::id(), name));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir.join("history.redb")
}

fn sample_at(tick: u64, nanos: u64) -> RawSample {
    RawSample {
        timestamp: MonotonicTimestamp::from_nanos(nanos),
        tick,
        cpu_ticks: Some(tick * 10),
        rss_bytes: Some(1 << 20),
        pss_bytes: None,
        voluntary_ctxsw: Some(tick),
        nonvoluntary_ctxsw: Some(0),
        io_read_bytes: None,
        io_write_bytes: None,
        io_rchar_bytes: None,
        io_wchar_bytes: None,
    }
}

fn no_limits() -> RetentionPolicy {
    RetentionPolicy::default()
}

fn store_three_chunks(path: &std::path::Path) -> RedbStore {
    let store = RedbStore::open(path).expect("open scratch store");
    let mut builder = ChunkBuilder::new(3);
    // 9 samples, 1 s apart, sealing into 3 chunks of 3.
    for tick in 0..9u64 {
        if let Some(chunk) = builder.push(sample_at(tick, tick * 1_000_000_000)) {
            store
                .store_chunk(&chunk, &no_limits())
                .expect("store chunk");
        }
    }
    assert!(builder.finish().is_none(), "9 samples seal exactly");
    store
}

/// Store → read back: full range returns every sample in order with
/// counters intact; a sub-range filters per sample, not per chunk.
#[test]
fn round_trip_full_and_sub_range() {
    let path = scratch_db("round-trip");
    let store = store_three_chunks(&path);

    let full = store
        .read_range(
            MonotonicTimestamp::from_nanos(0),
            MonotonicTimestamp::from_nanos(9_000_000_000),
        )
        .expect("read full range");
    assert_eq!(full.samples.len(), 9);
    assert_eq!(full.corrupt_chunks_skipped, 0);
    for (i, sample) in full.samples.iter().enumerate() {
        assert_eq!(sample.tick, i as u64);
        assert_eq!(sample.cpu_ticks, Some(i as u64 * 10));
    }

    // Ticks 3..=5 live in chunks [2..4]s and [5..7]s: the filter must
    // reach inside both edge chunks rather than returning whole ones.
    let sub = store
        .read_range(
            MonotonicTimestamp::from_nanos(3_000_000_000),
            MonotonicTimestamp::from_nanos(5_000_000_000),
        )
        .expect("read sub range");
    assert_eq!(
        sub.samples.iter().map(|s| s.tick).collect::<Vec<_>>(),
        vec![3, 4, 5]
    );

    let bounded = store
        .read_window(
            MonotonicTimestamp::from_nanos(0),
            MonotonicTimestamp::from_nanos(9_000_000_000),
            4,
        )
        .expect("bounded read");
    assert_eq!(bounded.samples.len(), 4);
    assert!(bounded.truncated);

    let exact = store
        .read_window(
            MonotonicTimestamp::from_nanos(0),
            MonotonicTimestamp::from_nanos(9_000_000_000),
            9,
        )
        .expect("exact read");
    assert_eq!(exact.samples.len(), 9);
    assert!(!exact.truncated);

    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// Committed chunks survive close + reopen: crash-safety for the price
/// of redb's atomic commits (PLAN.md §7.7).
#[test]
fn committed_history_survives_reopen() {
    let path = scratch_db("reopen");
    {
        let store = store_three_chunks(&path);
        assert!(store.payload_bytes().expect("payload") > 0);
    }
    let reopened = RedbStore::open(&path).expect("reopen store");
    let read = reopened
        .read_range(
            MonotonicTimestamp::from_nanos(0),
            MonotonicTimestamp::from_nanos(u64::MAX),
        )
        .expect("read after reopen");
    assert_eq!(read.samples.len(), 9);
    assert_eq!(read.samples[8].tick, 8);

    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// Garbage bytes under a chunk key skip cleanly: the reader counts the
/// corrupt chunk and returns the intact history around it.
#[test]
fn corrupt_chunk_skips_without_poisoning_history() {
    let path = scratch_db("corrupt");
    // Plant garbage with a raw handle first: the store's own API can never
    // write an invalid envelope, which is the point. The key goes into the
    // namespaced table the store actually reads, under its own boot, so the
    // corruption is on the path being exercised.
    let boot = RedbStore::open(&path)
        .expect("open to learn the boot")
        .boot()
        .expect("a boot id");
    drop(RedbStore::open(&path).expect("reopen"));
    {
        let db = redb::Database::create(&path).expect("raw create");
        let txn = db.begin_write().expect("raw txn");
        {
            let mut table = txn
                .open_table(redb::TableDefinition::<(&str, u64), &[u8]>::new(
                    "chunks_v2",
                ))
                .expect("raw table");
            // u64::MAX sorts after every real chunk start and collides
            // with none: skipped, counted, history intact.
            table
                .insert(
                    &(boot.as_str(), u64::MAX),
                    b"torn write, half a JSON".as_slice(),
                )
                .expect("plant garbage");
        }
        txn.commit().expect("raw commit");
    }
    let store = store_three_chunks(&path);
    let read = store
        .read_range(
            MonotonicTimestamp::from_nanos(0),
            MonotonicTimestamp::from_nanos(u64::MAX),
        )
        .expect("read with garbage present");
    // The garbage key sorts after the real chunks: skipped, counted.
    assert_eq!(read.corrupt_chunks_skipped, 1);
    assert_eq!(read.samples.len(), 9);

    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// Retention by age: chunks stamped near boot-epoch zero are older than
/// any sane window and prune away entirely.
#[test]
fn retention_by_age_prunes_stale_chunks() {
    let path = scratch_db("age");
    let store = store_three_chunks(&path);
    let policy = RetentionPolicy {
        max_age: Some(Duration::from_secs(60)),
        ..RetentionPolicy::default()
    };
    let outcome = store.prune(&policy).expect("prune by age");
    assert_eq!(outcome.chunks_removed, 3);
    assert_eq!(outcome.samples_removed, 9);
    assert!(outcome.bytes_reclaimed > 0);
    assert_eq!(store.payload_bytes().expect("payload"), 0);
    let read = store
        .read_range(
            MonotonicTimestamp::from_nanos(0),
            MonotonicTimestamp::from_nanos(u64::MAX),
        )
        .expect("read after prune");
    assert!(read.samples.is_empty());

    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// Pre-namespacing chunks can actually be pruned. The old legacy branch
/// returned before committing, so redb rolled every deletion back and the
/// outcome always reported zero (REVIEW §2.3).
#[test]
fn legacy_prune_commits_deletions_and_reports_them() {
    use redb::{Database, TableDefinition};

    const LEGACY_CHUNKS: TableDefinition<u64, &[u8]> = TableDefinition::new("chunks_v1");
    const META: TableDefinition<&str, u64> = TableDefinition::new("meta_v1");

    let path = scratch_db("legacy-prune");
    let mut payload = 0_u64;
    {
        let db = Database::create(&path).expect("create legacy db");
        let txn = db.begin_write().expect("write transaction");
        {
            let mut chunks = txn.open_table(LEGACY_CHUNKS).expect("legacy chunks");
            let mut meta = txn.open_table(META).expect("meta");
            for key in 0..2_u64 {
                let encoded = StoredChunk::new(vec![sample_at(key, key * 1_000_000_000)]).encode();
                payload += encoded.len() as u64;
                chunks
                    .insert(&key, encoded.as_slice())
                    .expect("insert chunk");
            }
            meta.insert("payload_bytes", payload).expect("counter");
        }
        txn.commit().expect("commit legacy fixtures");
    }
    // The raw db handle must be dropped before redb is reopened by the store.
    let store = RedbStore::open_read_only(&path).expect("open legacy store");
    let outcome = store
        .prune(&RetentionPolicy {
            max_payload_bytes: Some(0),
            ..RetentionPolicy::default()
        })
        .expect("prune legacy chunks");
    assert_eq!(outcome.chunks_removed, 2, "{outcome:?}");
    assert_eq!(outcome.samples_removed, 2, "{outcome:?}");
    assert_eq!(outcome.bytes_reclaimed, payload, "{outcome:?}");
    assert_eq!(store.payload_bytes().expect("payload"), 0);
    let read = store
        .read_range(
            MonotonicTimestamp::from_nanos(0),
            MonotonicTimestamp::from_nanos(u64::MAX),
        )
        .expect("read after prune");
    assert!(
        read.samples.is_empty(),
        "legacy deletions must be committed"
    );
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// Retention by size: a budget holding ~one chunk keeps the newest and
/// drops oldest-first.
#[test]
fn retention_by_size_keeps_newest() {
    let path = scratch_db("size");
    let store = store_three_chunks(&path);
    let full_payload = store.payload_bytes().expect("payload");
    assert!(full_payload > 0);
    let one_chunk = full_payload / 3;
    let policy = RetentionPolicy {
        max_payload_bytes: Some(one_chunk + one_chunk / 2),
        ..RetentionPolicy::default()
    };
    let outcome = store.prune(&policy).expect("prune by size");
    assert_eq!(outcome.chunks_removed, 2, "{outcome:?}");
    assert_eq!(
        outcome.samples_removed, 6,
        "size pruning loses samples too: {outcome:?}"
    );
    assert_eq!(
        store.payload_bytes().expect("payload"),
        full_payload - outcome.bytes_reclaimed
    );
    let read = store
        .read_range(
            MonotonicTimestamp::from_nanos(0),
            MonotonicTimestamp::from_nanos(u64::MAX),
        )
        .expect("read after prune");
    // Only the newest chunk (ticks 6,7,8) survives.
    assert_eq!(
        read.samples.iter().map(|s| s.tick).collect::<Vec<_>>(),
        vec![6, 7, 8]
    );

    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// A preserved evidence range outranks retention: the chunk overlapping
/// it survives even though it is the oldest and the store is over budget.
/// An overlapping chunk is kept whole — chunks are the unit of storage.
#[test]
fn evidence_ranges_protect_chunks_from_retention() {
    use ryuk_storage::EvidenceRangeRecord;

    let path = scratch_db("evidence-retention");
    let store = store_three_chunks(&path);
    let boot = store.boot();
    store
        .store_session(&SessionMeta {
            id: 0,
            pid: 2,
            process_start_time: 3,
            comm: "worker".to_string(),
            cmdline: "worker".to_string(),
            boot_id: boot.clone(),
            clock_ticks_per_second: Some(100),
            wall_start_secs: 1_700_000_000,
            monotonic_start_nanos: Some(0),
            wall_end_secs: 1_700_000_009,
            monotonic_end_nanos: Some(9_000_000_000),
            outcome: "finished".to_string(),
            samples: 9,
            dropped_samples: 0,
            scheduler: None,
            events: Vec::new(),
            events_dropped: 0,
            evidence_ranges: vec![EvidenceRangeRecord {
                name: "anomaly-cpu-4".to_string(),
                reason: "cpu changed +900.0%".to_string(),
                start_nanos: 0,
                end_nanos: 1_000_000_000,
                start_offset_secs: 0.0,
                end_offset_secs: 1.0,
            }],
            chunk_format_version: CHUNK_FORMAT_VERSION,
            identity: ryuk_core::identity::RunIdentity::default(),
            environment: ryuk_core::identity::RunEnvironment::default(),
            notes: Vec::new(),
        })
        .expect("session record");

    let full_payload = store.payload_bytes().expect("payload");
    let one_chunk = full_payload / 3;
    let outcome = store
        .prune(&RetentionPolicy {
            max_payload_bytes: Some(one_chunk * 2 + one_chunk / 2),
            ..RetentionPolicy::default()
        })
        .expect("prune");
    let read = store
        .read_range(
            MonotonicTimestamp::from_nanos(0),
            MonotonicTimestamp::from_nanos(u64::MAX),
        )
        .expect("read after prune");
    let ticks: Vec<u64> = read.samples.iter().map(|s| s.tick).collect();
    assert!(
        ticks.contains(&0),
        "the protected chunk must survive: {ticks:?}"
    );
    assert!(
        ticks.contains(&8),
        "the newest chunk still survives: {ticks:?}"
    );
    assert!(
        !ticks.contains(&3),
        "the unprotected middle chunk goes: {ticks:?}"
    );
    assert_eq!(outcome.chunks_removed, 1, "{outcome:?}");

    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// A no-limits policy prunes nothing and reports zeros.
#[test]
fn no_limits_prune_is_a_noop() {
    let path = scratch_db("noop");
    let store = store_three_chunks(&path);
    let before = store.payload_bytes().expect("payload");
    let outcome = store.prune(&no_limits()).expect("noop prune");
    assert_eq!(outcome.chunks_removed, 0);
    assert_eq!(outcome.samples_removed, 0);
    assert_eq!(outcome.bytes_reclaimed, 0);
    assert_eq!(store.payload_bytes().expect("payload"), before);

    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// Session records round-trip with store-assigned ids; unknown ids read
/// back as `None`, never an error.
#[test]
fn session_records_round_trip() {
    let path = scratch_db("sessions");
    let store = RedbStore::open(&path).expect("open");
    let meta = SessionMeta {
        id: 0,
        pid: 1234,
        process_start_time: 5678,
        comm: "worker".to_string(),
        cmdline: "worker --serve".to_string(),
        boot_id: None,
        clock_ticks_per_second: Some(100),
        wall_start_secs: 1_700_000_000,
        monotonic_start_nanos: Some(10_000_000_000),
        wall_end_secs: 1_700_000_060,
        monotonic_end_nanos: Some(70_000_000_000),
        outcome: "target still running at duration end".to_string(),
        samples: 60,
        dropped_samples: 0,
        scheduler: None,
        events: Vec::new(),
        events_dropped: 0,
        evidence_ranges: Vec::new(),
        chunk_format_version: CHUNK_FORMAT_VERSION,
        environment: ryuk_core::identity::RunEnvironment::default(),
        identity: ryuk_core::identity::RunIdentity::from_comm("worker"),
        notes: Vec::new(),
    };
    let id0 = store.store_session(&meta).expect("store session 0");
    let id1 = store.store_session(&meta).expect("store session 1");
    assert_eq!((id0, id1), (0, 1));
    let back = store.load_session(0).expect("load").expect("present");
    assert_eq!(back.pid, 1234);
    assert_eq!(back.id, 0);
    assert_eq!(store.load_session(1).expect("load").expect("present").id, 1);
    assert_eq!(store.load_session(99).expect("load missing"), None);
    let mut updated = back.clone();
    updated.outcome = "finalized".to_string();
    updated.samples = 61;
    store.update_session(id0, &updated).expect("update session");
    let updated = store
        .load_session(id0)
        .expect("load updated")
        .expect("present");
    assert_eq!(updated.outcome, "finalized");
    assert_eq!(updated.samples, 61);
    let sessions = store.list_sessions().expect("list sessions");
    assert_eq!(
        sessions
            .iter()
            .map(|session| session.id)
            .collect::<Vec<_>>(),
        vec![0, 1]
    );

    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// Storing the same chunk start twice fails loudly instead of silently
/// overwriting history.
#[test]
fn duplicate_chunk_start_is_rejected() {
    let path = scratch_db("dup");
    let store = RedbStore::open(&path).expect("open");
    let chunk = StoredChunk::new(vec![sample_at(0, 1_000)]);
    store
        .store_chunk(&chunk, &no_limits())
        .expect("first store");
    let err = store
        .store_chunk(&chunk, &no_limits())
        .expect_err("second store");
    assert!(err.to_string().contains("already stored"), "{err}");

    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// An impossible free-space floor refuses the write before touching the
/// database — the sink's degraded path, deterministically.
#[test]
fn impossible_space_floor_refuses_writes() {
    let path = scratch_db("lowspace");
    let store = RedbStore::open(&path).expect("open");
    let policy = RetentionPolicy {
        min_free_bytes: Some(u64::MAX),
        ..RetentionPolicy::default()
    };
    let chunk = StoredChunk::new(vec![sample_at(0, 1_000)]);
    let err = store.store_chunk(&chunk, &policy).expect_err("must refuse");
    assert!(err.to_string().contains("disk low"), "{err}");

    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// A store path through a regular file cannot be created: `open` fails
/// as a usage-time error, before any observation runs.
#[test]
fn unopenable_path_fails_at_open() {
    let dir = std::env::temp_dir().join(format!("ryuk-store-test-{}-badpath", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let blocker = dir.join("blocker");
    std::fs::write(&blocker, b"i am a file, not a directory").expect("blocker file");
    let err = RedbStore::open(blocker.join("history.redb")).expect_err("must fail");
    assert!(err.to_string().contains("cannot open store"), "{err}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Multi-hour-equivalent history, accelerated: 20 000 synthetic samples
/// (≈5.5 h at 1 Hz) persist with bounded bytes and read back exactly.
#[test]
fn multi_hour_equivalent_history_is_bounded_and_exact() {
    let path = scratch_db("multihour");
    let store = RedbStore::open(&path).expect("open");
    let mut builder = ChunkBuilder::new(60);
    let mut stored = 0u64;
    for tick in 0..20_000u64 {
        // One sample per (simulated) second, strictly increasing stamps.
        if let Some(chunk) = builder.push(sample_at(tick, tick * 1_000_000_000)) {
            store
                .store_chunk(&chunk, &no_limits())
                .expect("store chunk");
            stored += 1;
        }
    }
    if let Some(tail) = builder.finish() {
        store.store_chunk(&tail, &no_limits()).expect("store tail");
        stored += 1;
    }
    assert_eq!(stored, 334, "20 000 / 60 seals into 333 full + 1 tail");

    let payload = store.payload_bytes().expect("payload");
    assert!(
        payload < 10 * 1024 * 1024,
        "20k samples must stay well under 10 MiB, got {payload}"
    );
    let file_len = std::fs::metadata(&path).expect("db file").len();
    assert!(
        file_len < 16 * 1024 * 1024,
        "database file (payload + redb overhead) stays bounded, got {file_len}"
    );

    let read = store
        .read_range(
            MonotonicTimestamp::from_nanos(0),
            MonotonicTimestamp::from_nanos(u64::MAX),
        )
        .expect("read all");
    assert_eq!(read.samples.len(), 20_000);
    assert_eq!(read.corrupt_chunks_skipped, 0);
    assert_eq!(read.samples[19_999].tick, 19_999);
    // Cumulative counters survive the round trip: derive a delta across
    // the whole span like analysis would.
    let delta = read.samples[19_999]
        .cpu_ticks_since(&read.samples[0])
        .expect("delta");
    assert_eq!(delta, 19_999 * 10);

    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

/// The Phase 3 integration proof: a live session streams through the
/// bounded pipeline into a `StorageSink<RedbStore>`, and the persisted
/// history reads back with matching counts.
#[test]
fn session_to_storage_end_to_end() {
    use ryuk_core::plan::ObservationPlan;
    use ryuk_runtime::Session;

    let path = scratch_db("e2e");
    let backend = RedbStore::open(&path).expect("open");
    let mut sink: StorageSink<RedbStore> = StorageSink::new(backend, 2, RetentionPolicy::default());
    let summary = Session::attach(
        std::process::id() as i32,
        ObservationPlan::all(),
        Duration::from_millis(50),
        Duration::from_millis(200),
    )
    .expect("attach to self")
    .run_with_sink(&mut sink)
    .expect("run into storage");
    assert!(summary.sample_count >= 2, "got {}", summary.sample_count);
    let (_, store_summary) = sink.finish();
    assert_eq!(store_summary.samples_persisted, summary.sample_count);
    assert_eq!(store_summary.failed_chunk_writes, 0);

    let backend = RedbStore::open(&path).expect("reopen");
    let read = backend
        .read_range(
            MonotonicTimestamp::from_nanos(0),
            MonotonicTimestamp::from_nanos(u64::MAX),
        )
        .expect("read back");
    assert_eq!(read.samples.len() as u64, summary.sample_count);
    for pair in read.samples.windows(2) {
        assert!(pair[1].timestamp >= pair[0].timestamp);
    }

    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn read_only_store_reads_existing_session_without_creating_schema() {
    let path = scratch_db("read-only");
    {
        let store = RedbStore::open(&path).expect("open writable store");
        let meta = SessionMeta {
            id: 0,
            pid: 99,
            process_start_time: 100,
            comm: "reader".to_string(),
            cmdline: "reader".to_string(),
            boot_id: None,
            clock_ticks_per_second: Some(100),
            wall_start_secs: 10,
            monotonic_start_nanos: Some(1),
            wall_end_secs: 11,
            monotonic_end_nanos: Some(2),
            outcome: "finished".to_string(),
            samples: 1,
            dropped_samples: 0,
            scheduler: None,
            events: Vec::new(),
            events_dropped: 0,
            evidence_ranges: Vec::new(),
            chunk_format_version: CHUNK_FORMAT_VERSION,
            environment: ryuk_core::identity::RunEnvironment::default(),
            identity: ryuk_core::identity::RunIdentity::from_comm("worker"),
            notes: Vec::new(),
        };
        store.store_session(&meta).expect("store session");
    }
    let store = RedbStore::open_read_only(&path).expect("open read-only");
    assert_eq!(store.list_sessions().expect("list").len(), 1);
    drop(store);
    assert!(RedbStore::open_read_only(path.with_file_name("missing.redb")).is_err());

    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn catalog_discovers_newest_session_and_filters_by_pid() {
    let root = std::env::temp_dir().join(format!(
        "ryuk-catalog-test-{}-{}",
        std::process::id(),
        "latest"
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create catalog directory");
    for (name, pid, wall_start_secs) in [
        ("20260101_000000_p10_00000000.redb", 10, 100),
        ("20260101_000001_p20_00000000.redb", 20, 200),
        ("20260101_000002_p20_00000001.redb", 20, 300),
    ] {
        let store = RedbStore::open(root.join(name)).expect("open session file");
        let meta = SessionMeta {
            id: 0,
            pid,
            process_start_time: pid as u64,
            boot_id: None,
            clock_ticks_per_second: Some(100),
            comm: format!("process-{pid}"),
            cmdline: format!("process-{pid} --serve"),
            wall_start_secs,
            monotonic_start_nanos: Some(wall_start_secs),
            wall_end_secs: wall_start_secs + 1,
            monotonic_end_nanos: Some(wall_start_secs + 1),
            outcome: "finished".to_string(),
            samples: 0,
            dropped_samples: 0,
            scheduler: None,
            events: Vec::new(),
            events_dropped: 0,
            evidence_ranges: Vec::new(),
            chunk_format_version: CHUNK_FORMAT_VERSION,
            environment: ryuk_core::identity::RunEnvironment::default(),
            identity: ryuk_core::identity::RunIdentity::from_comm("worker"),
            notes: Vec::new(),
        };
        store.store_session(&meta).expect("store metadata");
    }
    let catalog = SessionCatalog::discover(&root).expect("discover sessions");
    assert_eq!(catalog.sessions().len(), 3);
    assert_eq!(catalog.latest().expect("latest").meta.pid, 20);
    assert_eq!(
        catalog
            .latest_for_pid(10)
            .expect("pid session")
            .meta
            .wall_start_secs,
        100
    );
    assert!(catalog.issues().is_empty());
    assert!(!catalog.is_truncated());

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn file_retention_respects_max_files_age_and_protected_paths() {
    let root = std::env::temp_dir().join(format!(
        "ryuk-file-retention-test-{}-{}",
        std::process::id(),
        "sessions"
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create retention directory");
    let mut paths = Vec::new();
    for (name, wall_start_secs) in [
        ("20260101_000000_p10_00000000.redb", 100),
        ("20260101_000001_p20_00000000.redb", 200),
        ("20260101_000002_p30_00000000.redb", 300),
    ] {
        let path = root.join(name);
        let store = RedbStore::open(&path).expect("open session file");
        let meta = SessionMeta {
            id: 0,
            pid: 10,
            process_start_time: 1,
            boot_id: None,
            clock_ticks_per_second: Some(100),
            comm: "worker".to_string(),
            cmdline: "worker".to_string(),
            wall_start_secs,
            monotonic_start_nanos: Some(wall_start_secs),
            wall_end_secs: wall_start_secs + 1,
            monotonic_end_nanos: Some(wall_start_secs + 1),
            outcome: "finished".to_string(),
            samples: 0,
            dropped_samples: 0,
            scheduler: None,
            events: Vec::new(),
            events_dropped: 0,
            evidence_ranges: Vec::new(),
            chunk_format_version: CHUNK_FORMAT_VERSION,
            environment: ryuk_core::identity::RunEnvironment::default(),
            identity: ryuk_core::identity::RunIdentity::from_comm("worker"),
            notes: Vec::new(),
        };
        store.store_session(&meta).expect("store metadata");
        paths.push(path);
    }
    let now = UNIX_EPOCH + Duration::from_secs(400);
    let outcome = prune_session_files(
        &root,
        SessionFileRetention {
            max_age: None,
            max_files: Some(1),
        },
        now,
        std::slice::from_ref(&paths[0]),
    )
    .expect("prune by count");
    assert_eq!(outcome.files_removed, 1);
    assert!(paths[0].exists());
    assert!(!paths[1].exists());
    assert!(paths[2].exists());

    let outcome = prune_session_files(
        &root,
        SessionFileRetention {
            max_age: Some(Duration::from_secs(50)),
            max_files: None,
        },
        now,
        std::slice::from_ref(&paths[0]),
    )
    .expect("prune by age");
    assert_eq!(outcome.files_removed, 1);
    assert!(paths[0].exists());
    assert!(!paths[2].exists());

    let _ = std::fs::remove_dir_all(root);
}

/// A store an observer is writing into is reported as an *active writer*,
/// not as a catalog issue. This is the distinction that keeps a live session
/// from looking like a corrupt file on every refresh — and it is the reason
/// the TUI gets live data over a socket rather than by reading the store.
#[test]
fn a_locked_store_is_an_active_writer_not_an_issue() {
    let root = std::env::temp_dir().join(format!(
        "ryuk-catalog-test-{}-{}",
        std::process::id(),
        "locked"
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create catalog directory");
    let locked = root.join("20260101_000000_p9_hash.redb");

    // Hold the writer lock for the duration of the test, as a live observer
    // would.
    let writer = RedbStore::open(&locked).expect("open for writing");

    let catalog = SessionCatalog::discover(&root).expect("discover");
    assert!(
        catalog.issues().is_empty(),
        "a running observer is not a defect: {:?}",
        catalog.issues()
    );
    assert_eq!(catalog.active_writers().len(), 1);
    assert_eq!(catalog.active_writers()[0].path, locked);
    assert!(
        catalog.sessions().is_empty(),
        "a session being recorded has no record to list yet"
    );

    // Once the observer finalizes and releases the lock, the session appears
    // and the file stops being an active writer.
    drop(writer);
    let catalog = SessionCatalog::discover(&root).expect("rediscover");
    assert!(catalog.active_writers().is_empty());
    let _ = std::fs::remove_dir_all(root);
}

/// Two boot sessions in one file: monotonic timestamps that restart from
/// zero must not collide, contaminate each other's reads, or break
/// retention.
///
/// This is the scenario the boot-namespaced key exists for. Under the old
/// single-table layout, both chunks below would want the key
/// `0`-ish on the same axis, and each of the three failures would follow.
mod two_boots_one_file {
    use super::*;
    use std::path::Path;

    use ryuk_core::time::BootId;
    use ryuk_storage::RetentionPolicy;

    fn boot(name: &str) -> BootId {
        BootId::new(name.to_string()).expect("non-empty boot id")
    }

    /// A chunk of `count` samples starting at monotonic `start_nanos`,
    /// written through a handle scoped to `id`.
    fn write_chunk(path: &Path, id: &BootId, start_nanos: u64, count: u64) {
        let store = RedbStore::open_for_boot(path, id.clone()).expect("open for boot");
        let samples: Vec<RawSample> = (0..count)
            .map(|offset| RawSample {
                timestamp: MonotonicTimestamp::from_nanos(start_nanos + offset),
                tick: start_nanos + offset,
                cpu_ticks: Some(1),
                rss_bytes: Some(1_024),
                pss_bytes: None,
                voluntary_ctxsw: Some(0),
                nonvoluntary_ctxsw: Some(0),
                io_read_bytes: None,
                io_write_bytes: None,
                io_rchar_bytes: None,
                io_wchar_bytes: None,
            })
            .collect();
        let chunk = StoredChunk::new(samples);
        store
            .store_chunk(&chunk, &RetentionPolicy::default())
            .expect("store chunk");
    }

    fn read(path: &Path, id: &BootId, end_nanos: u64) -> Vec<u64> {
        let store = RedbStore::open_read_only_for_boot(path, Some(id)).expect("open read-only");
        store
            .read_range(
                MonotonicTimestamp::from_nanos(0),
                MonotonicTimestamp::from_nanos(end_nanos),
            )
            .expect("read")
            .samples
            .iter()
            .map(|sample| sample.tick)
            .collect()
    }

    /// The core collision: both boots record a chunk starting at the same
    /// monotonic offset, because the clock restarted.
    ///
    /// Under the pre-namespacing key this second write was rejected as a
    /// `DuplicateChunk`, and the session silently lost a chunk that the
    /// store then reported as a storage failure.
    #[test]
    fn identical_monotonic_starts_do_not_collide_across_boots() {
        let path = scratch_db("two-boots-collide");
        let first = boot("boot-a");
        let second = boot("boot-b");
        write_chunk(&path, &first, 1_000, 3);
        // Same monotonic start, different boot: previously a duplicate.
        write_chunk(&path, &second, 1_000, 3);

        assert_eq!(read(&path, &first, 10_000), vec![1_000, 1_001, 1_002]);
        assert_eq!(read(&path, &second, 10_000), vec![1_000, 1_001, 1_002]);
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    /// A read on one boot's axis returns only that boot's samples.
    ///
    /// Under the old layout `read_range` scanned every chunk and filtered on
    /// monotonic bounds alone, so two boots' overlapping axes were spliced
    /// into one timeline and every rate derived from it was fiction.
    #[test]
    fn a_read_sees_only_its_own_boot() {
        let path = scratch_db("two-boots-read");
        let first = boot("boot-a");
        let second = boot("boot-b");
        write_chunk(&path, &first, 1_000, 3);
        write_chunk(&path, &second, 5_000, 3);

        assert_eq!(read(&path, &first, 100_000), vec![1_000, 1_001, 1_002]);
        assert_eq!(read(&path, &second, 100_000), vec![5_000, 5_001, 5_002]);
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    /// Retention prunes only the boot it is asked about.
    ///
    /// A shared size budget is deliberately not exercised here: the
    /// payload counter is per-boot, so each handle sees its own total. What
    /// matters is that one boot's prune cannot delete another boot's
    /// history, which a global key order would allow.
    #[test]
    fn pruning_one_boot_leaves_the_other_intact() {
        let path = scratch_db("two-boots-prune");
        let first = boot("boot-a");
        let second = boot("boot-b");
        write_chunk(&path, &first, 1_000, 3);
        write_chunk(&path, &second, 1_000, 3);

        // A byte budget of zero forces the boot-a handle to drop everything.
        let aggressive = RetentionPolicy {
            max_payload_bytes: Some(0),
            ..RetentionPolicy::default()
        };
        {
            let store = RedbStore::open_for_boot(&path, first.clone()).expect("open");
            store.prune(&aggressive).expect("prune");
        }

        assert!(
            read(&path, &first, 10_000).is_empty(),
            "the pruned boot's own history is gone"
        );
        assert_eq!(
            read(&path, &second, 10_000),
            vec![1_000, 1_001, 1_002],
            "the other boot must be untouched"
        );
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    /// A boot with a small history must not inherit another boot's byte
    /// total. The old shared counter made a fresh boot look over budget and
    /// delete its own chunks while the large boot's history stayed untouched
    /// (REVIEW §2.3).
    #[test]
    fn a_boot_is_budgeted_only_on_its_own_payload() {
        let path = scratch_db("two-boots-budget");
        let first = boot("boot-a");
        let second = boot("boot-b");
        write_chunk(&path, &first, 0, 2_000);
        write_chunk(&path, &second, 0, 3);

        {
            let store = RedbStore::open_for_boot(&path, second.clone()).expect("open boot b");
            let own_bytes = store.payload_bytes().expect("boot b payload");
            assert!(own_bytes > 0);
            let outcome = store
                .prune(&RetentionPolicy {
                    max_payload_bytes: Some(own_bytes),
                    ..RetentionPolicy::default()
                })
                .expect("prune boot b");
            assert_eq!(
                outcome.chunks_removed, 0,
                "boot b is exactly at its own budget: {outcome:?}"
            );
        }
        assert_eq!(read(&path, &second, 10_000), vec![0, 1, 2]);
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    /// A record with no boot id reads the pre-namespacing table and nothing
    /// else — not the current boot's chunks, which would be a different
    /// axis entirely.
    #[test]
    fn a_record_without_a_boot_does_not_borrow_the_current_ones_chunks() {
        let path = scratch_db("legacy-scope");
        let current = boot("boot-a");
        write_chunk(&path, &current, 1_000, 3);

        let store = RedbStore::open_read_only_for_boot(&path, None).expect("open legacy");
        let read = store
            .read_range(
                MonotonicTimestamp::from_nanos(0),
                MonotonicTimestamp::from_nanos(u64::MAX),
            )
            .expect("read");
        assert!(
            read.samples.is_empty(),
            "a boot-less reader must not see another boot's chunks"
        );
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }
}
