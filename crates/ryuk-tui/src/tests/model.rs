use super::*;

#[test]
fn note_offsets_map_to_nearest_points() {
    use crate::model::note_point_indices;
    use ryuk_analysis::TimelinePoint;
    use ryuk_core::time::MonotonicTimestamp;
    use ryuk_storage::SessionNote;

    let point = |secs: u64| TimelinePoint {
        timestamp: MonotonicTimestamp::from_nanos(secs * 1_000_000_000),
        elapsed_nanos: secs * 1_000_000_000,
        cpu_ticks: None,
        cpu_percent: Some(10.0),
        rss_bytes: Some(1000),
        pss_bytes: None,
        context_switch_delta: None,
        io_read_delta: None,
        io_write_delta: None,
    };
    let points: Vec<TimelinePoint> = (0..10).map(point).collect();
    let note = |start: f64, end: Option<f64>| {
        SessionNote::try_new(start, end, None, "x".to_string()).expect("note")
    };
    // Exact, nearest-below, nearest-above, and clamped past the end.
    assert_eq!(note_point_indices(&[note(4.0, None)], &points), vec![4]);
    assert_eq!(note_point_indices(&[note(4.4, None)], &points), vec![4]);
    assert_eq!(note_point_indices(&[note(4.6, None)], &points), vec![5]);
    assert_eq!(note_point_indices(&[note(99.0, None)], &points), vec![9]);
    // Intervals mark both ends; duplicates collapse.
    assert_eq!(
        note_point_indices(&[note(2.0, Some(5.0)), note(5.0, None)], &points),
        vec![2, 5]
    );
    assert!(note_point_indices(&[], &points).is_empty());
    assert!(note_point_indices(&[note(1.0, None)], &[]).is_empty());
}

#[test]
fn note_jumps_wrap_around_the_run() {
    use crate::model::next_note_index;

    let indices = vec![2, 5, 8];
    assert_eq!(next_note_index(&indices, None, true), Some(2));
    assert_eq!(next_note_index(&indices, None, false), Some(8));
    assert_eq!(next_note_index(&indices, Some(0), true), Some(2));
    assert_eq!(next_note_index(&indices, Some(2), true), Some(5));
    assert_eq!(next_note_index(&indices, Some(8), true), Some(2), "wraps");
    assert_eq!(next_note_index(&indices, Some(8), false), Some(5));
    assert_eq!(next_note_index(&indices, Some(2), false), Some(8), "wraps");
    assert_eq!(next_note_index(&[], Some(4), true), None);
}

#[test]
fn truncate_respects_character_boundaries() {
    assert_eq!(truncate("worker", 10), "worker");
    assert_eq!(truncate("a-very-long-comm-name", 10), "a-very-lo…");
    assert_eq!(truncate("日本語のプロセス名", 4), "日本語…");
}

#[test]
fn durations_use_the_largest_sensible_unit() {
    assert_eq!(format_seconds(59), "59s");
    assert_eq!(format_seconds(60), "1m 0s");
    assert_eq!(format_seconds(3_600), "1h 0m");
    assert_eq!(format_seconds(3_661), "1h 1m");
}
