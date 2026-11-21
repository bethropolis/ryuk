use ryuk_core::time::MonotonicTimestamp;
use ryuk_storage::SessionMeta;

pub fn wall_range_to_monotonic(
    session: &SessionMeta,
    wall_start_secs: u64,
    wall_end_secs: u64,
) -> Option<(MonotonicTimestamp, MonotonicTimestamp)> {
    let anchor = session.monotonic_start_nanos?;
    if wall_end_secs < wall_start_secs || wall_start_secs < session.wall_start_secs {
        return None;
    }
    let start_offset = wall_start_secs.saturating_sub(session.wall_start_secs);
    let end_offset = wall_end_secs.saturating_sub(session.wall_start_secs);
    let start = anchor.saturating_add(start_offset.saturating_mul(1_000_000_000));
    let end = anchor.saturating_add(end_offset.saturating_mul(1_000_000_000));
    Some((
        MonotonicTimestamp::from_nanos(start),
        MonotonicTimestamp::from_nanos(end),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryuk_storage::CHUNK_FORMAT_VERSION;

    fn session() -> SessionMeta {
        SessionMeta {
            id: 1,
            pid: 10,
            process_start_time: 20,
            comm: "worker".to_string(),
            cmdline: "worker".to_string(),
            wall_start_secs: 1_000,
            boot_id: None,
            clock_ticks_per_second: Some(100),
            monotonic_start_nanos: Some(5_000_000_000),
            wall_end_secs: 1_060,
            monotonic_end_nanos: Some(65_000_000_000),
            outcome: "finished".to_string(),
            samples: 60,
            dropped_samples: 0,
            scheduler: None,
            events: Vec::new(),
            events_dropped: 0,
            evidence_ranges: Vec::new(),
            chunk_format_version: CHUNK_FORMAT_VERSION,
            environment: ryuk_core::identity::RunEnvironment::default(),
            identity: ryuk_core::identity::RunIdentity::default(),
            notes: Vec::new(),
        }
    }

    #[test]
    fn maps_wall_window_through_session_anchor() {
        let (start, end) = wall_range_to_monotonic(&session(), 1_010, 1_020).expect("range");
        assert_eq!(start.as_nanos(), 15_000_000_000);
        assert_eq!(end.as_nanos(), 25_000_000_000);
    }

    #[test]
    fn rejects_windows_before_anchor_or_reversed_ranges() {
        assert!(wall_range_to_monotonic(&session(), 999, 1_020).is_none());
        assert!(wall_range_to_monotonic(&session(), 1_020, 1_010).is_none());
    }

    #[test]
    fn old_session_without_anchor_remains_explicitly_unavailable() {
        let mut old = session();
        old.monotonic_start_nanos = None;
        assert!(wall_range_to_monotonic(&old, 1_010, 1_020).is_none());
    }
}
