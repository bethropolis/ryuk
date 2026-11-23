use crate::common::*;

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

/// The live-session integration proof: a live session streams through the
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
