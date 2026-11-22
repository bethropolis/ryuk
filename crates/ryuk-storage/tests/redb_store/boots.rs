mod two_boots_one_file {
    use crate::common::*;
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
