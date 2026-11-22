use crate::common::*;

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
