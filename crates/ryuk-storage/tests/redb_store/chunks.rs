use crate::common::*;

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
