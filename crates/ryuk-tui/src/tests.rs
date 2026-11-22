use std::path::Path;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::*;
use crate::actions::Action;
use crate::format::{format_seconds, truncate};
use crate::input::{action_for, action_for_mouse};
use crate::model::load_ledger;
use crate::ui_state::{Target, UiState};
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ryuk_core::sample::RawSample;
use ryuk_core::time::MonotonicTimestamp;
use ryuk_storage::{
    CHUNK_FORMAT_VERSION, ChunkBuilder, ChunkStore, RedbStore, RetentionPolicy, SessionMeta,
    StoragePaths,
};

fn temp_root(label: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("ryuk-tui-{label}-{}", std::process::id()))
}

fn paths(root: &Path) -> StoragePaths {
    StoragePaths::from_values(
        Some(root.join("data").as_os_str()),
        Some(root.join("state").as_os_str()),
        Some(root.join("config").as_os_str()),
        Some(root.as_os_str()),
    )
}

fn sample(nanos: u64, cpu: u64, rss: u64) -> RawSample {
    sample_at(nanos, 0, cpu, rss)
}

/// A sample with an explicit tick, for ordering assertions.
fn sample_at(nanos: u64, tick: u64, cpu: u64, rss: u64) -> RawSample {
    RawSample {
        timestamp: MonotonicTimestamp::from_nanos(nanos),
        tick,
        cpu_ticks: Some(cpu),
        rss_bytes: Some(rss),
        pss_bytes: None,
        voluntary_ctxsw: Some(0),
        nonvoluntary_ctxsw: Some(0),
        io_read_bytes: None,
        io_write_bytes: None,
        io_rchar_bytes: None,
        io_wchar_bytes: None,
    }
}

fn session_meta(samples: u64, end_nanos: u64) -> SessionMeta {
    SessionMeta {
        id: 0,
        pid: 2,
        process_start_time: 3,
        comm: "worker".to_string(),
        cmdline: "worker".to_string(),
        boot_id: None,
        clock_ticks_per_second: Some(100),
        wall_start_secs: 1_700_000_000,
        monotonic_start_nanos: Some(0),
        wall_end_secs: 1_700_000_000 + samples,
        monotonic_end_nanos: Some(end_nanos),
        outcome: "finished".to_string(),
        samples,
        dropped_samples: 0,
        scheduler: None,
        events: Vec::new(),
        events_dropped: 0,
        evidence_ranges: Vec::new(),
        chunk_format_version: CHUNK_FORMAT_VERSION,
        environment: ryuk_core::identity::RunEnvironment::default(),
        identity: ryuk_core::identity::RunIdentity::from_comm("worker"),
        notes: Vec::new(),
    }
}

fn seed_session(root: &Path, samples: &[RawSample], chunk_size: usize) -> StoragePaths {
    let paths = paths(root);
    std::fs::create_dir_all(paths.sessions_dir()).expect("sessions directory");
    let store = RedbStore::open(paths.sessions_dir().join("20260101_000000_p2_hash.redb"))
        .expect("session store");
    let mut builder = ChunkBuilder::new(chunk_size);
    for sample in samples {
        if let Some(chunk) = builder.push(*sample) {
            store
                .store_chunk(&chunk, &RetentionPolicy::default())
                .expect("chunk");
        }
    }
    if let Some(chunk) = builder.finish() {
        store
            .store_chunk(&chunk, &RetentionPolicy::default())
            .expect("tail chunk");
    }
    store
        .store_session(&session_meta(samples.len() as u64, 1_000_000_000))
        .expect("metadata");
    drop(store);
    paths
}

#[test]
fn zero_argument_ledger_loads_newest_session() {
    let root = temp_root("load");
    let _ = std::fs::remove_dir_all(&root);
    let paths = seed_session(
        &root,
        &[sample(0, 0, 100), sample(1_000_000_000, 100, 200)],
        3,
    );

    let view = load_ledger(&paths, None, None, None, 100).expect("ledger");
    assert_eq!(view.sessions.len(), 1);
    assert_eq!(view.sessions[0].meta.pid, 2);
    assert!(!view.sessions[0].live);
    assert_eq!(
        view.active_store_path,
        paths.sessions_dir().join("20260101_000000_p2_hash.redb")
    );

    let _ = std::fs::remove_dir_all(root);
}

/// A new observer on a PID already in history must appear as its own live
/// row; it must not hide behind the stored run or relabel it as live.
#[test]
fn a_live_tracker_does_not_consume_a_stored_run_with_the_same_pid() {
    use ryuk_storage::{SessionTracker, write_tracker};

    let root = temp_root("live-pid");
    let _ = std::fs::remove_dir_all(&root);
    let storage_paths = seed_session(&root, &[sample(0, 0, 100)], 1);
    let stored_path = storage_paths
        .sessions_dir()
        .join("20260101_000000_p2_hash.redb");
    let tracker = SessionTracker {
        target_pid: 2,
        observer_pid: std::process::id() as i32,
        session_file: root.join("live-session.redb"),
        comm: "worker".to_string(),
        started_at: 1_700_000_001,
        duration_secs: None,
        live_socket: None,
        identity: ryuk_core::identity::RunIdentity::default(),
    };
    write_tracker(&storage_paths, &tracker).expect("tracker");

    let view = load_ledger(&storage_paths, None, None, None, 100).expect("ledger");
    assert_eq!(view.sessions.len(), 2, "{:?}", view.sessions);
    let stored = view
        .sessions
        .iter()
        .find(|item| item.path == stored_path)
        .expect("stored run");
    assert!(!stored.live, "a finished run must stay finished");
    let live = view
        .sessions
        .iter()
        .find(|item| item.path == tracker.session_file)
        .expect("live run");
    assert!(live.live, "the new observer must be visible");

    let _ = std::fs::remove_dir_all(root);
}

/// `--session <id>` selects by stored session id, and an unknown id is an
/// explicit error rather than a silent fallback to the newest run.
#[test]
fn ledger_selects_a_session_by_id() {
    let root = temp_root("select-id");
    let _ = std::fs::remove_dir_all(&root);
    let paths = seed_session(&root, &[sample(0, 0, 100)], 1);

    let view = load_ledger(&paths, None, Some(0), None, 100).expect("ledger");
    assert_eq!(view.selected, 0);
    assert!(load_ledger(&paths, None, Some(999), None, 100).is_err());

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn ledger_renders_with_ratatui_test_backend() {
    let root = temp_root("render");
    let _ = std::fs::remove_dir_all(&root);
    let paths = seed_session(&root, &[sample(0, 0, 100)], 1);

    let view = load_ledger(&paths, None, None, None, 100).expect("ledger");
    let backend = ratatui::backend::TestBackend::new(120, 35);
    let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
    terminal
        .draw(|frame| render(frame, &view, &mut UiState::new()))
        .expect("draw");

    let rendered = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("RYUK LEDGER"));
    assert!(rendered.contains("CPU Dynamics"));
    assert!(rendered.contains("Memory Footprint"));
    assert!(rendered.contains("Scheduler Wakeup"));

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn focus_cycles_through_every_panel() {
    let mut focus = Focus::Sessions;
    focus = focus.next();
    assert_eq!(focus, Focus::Timeline);
    focus = focus.next();
    assert_eq!(focus, Focus::Evidence);
    focus = focus.next();
    assert_eq!(focus, Focus::Sessions);
}

#[test]
fn keys_map_to_actions_and_ignore_non_presses() {
    let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
    assert_eq!(action_for(&press(KeyCode::Char('q'))), Some(Action::Quit));
    assert_eq!(action_for(&press(KeyCode::Esc)), Some(Action::Quit));
    assert_eq!(action_for(&press(KeyCode::Tab)), Some(Action::FocusNext));
    assert_eq!(
        action_for(&press(KeyCode::Char('k'))),
        Some(Action::SelectPrevious)
    );
    assert_eq!(action_for(&press(KeyCode::Char('+'))), Some(Action::ZoomIn));
    assert_eq!(
        action_for(&press(KeyCode::Char('-'))),
        Some(Action::ZoomOut)
    );
    assert_eq!(action_for(&press(KeyCode::Char('x'))), None);

    let release = KeyEvent {
        kind: KeyEventKind::Release,
        ..press(KeyCode::Char('q'))
    };
    assert_eq!(action_for(&release), None);
}

#[test]
fn new_keys_map_to_new_actions() {
    use crate::ui_state::View;

    let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
    assert_eq!(
        action_for(&press(KeyCode::Char('1'))),
        Some(Action::SwitchView(View::Overview))
    );
    assert_eq!(
        action_for(&press(KeyCode::Char('3'))),
        Some(Action::SwitchView(View::Scheduler))
    );
    assert_eq!(
        action_for(&press(KeyCode::Char('f'))),
        Some(Action::ToggleMaximize)
    );
    assert_eq!(
        action_for(&press(KeyCode::Char('?'))),
        Some(Action::OpenHelp)
    );
    assert_eq!(
        action_for(&press(KeyCode::Char(':'))),
        Some(Action::OpenPalette)
    );
    let ctrl_p = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL);
    assert_eq!(action_for(&ctrl_p), Some(Action::OpenPalette));
    assert_eq!(action_for(&press(KeyCode::Char('x'))), None);
}

#[test]
fn cursor_keys_map_to_cursor_actions() {
    let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
    assert_eq!(
        action_for(&press(KeyCode::Char('h'))),
        Some(Action::CursorLeft)
    );
    assert_eq!(
        action_for(&press(KeyCode::Char('l'))),
        Some(Action::CursorRight)
    );
    assert_eq!(action_for(&press(KeyCode::Left)), Some(Action::CursorLeft));
    assert_eq!(
        action_for(&press(KeyCode::Right)),
        Some(Action::CursorRight)
    );
    assert_eq!(action_for(&press(KeyCode::Home)), Some(Action::CursorStart));
    assert_eq!(action_for(&press(KeyCode::End)), Some(Action::CursorEnd));
    assert_eq!(
        action_for(&press(KeyCode::Char(']'))),
        Some(Action::ViewportZoomIn)
    );
    assert_eq!(
        action_for(&press(KeyCode::Char('['))),
        Some(Action::ViewportZoomOut)
    );
}

#[test]
fn range_anchor_pins_lifts_and_orders_either_way() {
    use crate::ui_state::UiState;

    let mut ui = UiState::new();
    assert_eq!(ui.range(), None);
    // Toggling with no cursor places one at the start, then pins there:
    // a zero-width range, honest about being a single point.
    ui.toggle_anchor(10);
    assert_eq!(ui.cursor(), Some(0));
    assert_eq!(ui.range(), Some((0, 0)));
    // Moving the cursor extends; direction does not matter.
    ui.move_cursor(4, 10);
    assert_eq!(ui.range(), Some((0, 4)));
    ui.set_cursor(Some(0), 10);
    ui.set_anchor(Some(7), 10);
    assert_eq!(ui.range(), Some((0, 7)), "anchor past cursor still orders");
    // Toggling lifts the anchor but keeps the cursor.
    ui.toggle_anchor(10);
    assert_eq!(ui.range(), None);
    assert_eq!(ui.cursor(), Some(0));
    // Reload clamps both ends.
    ui.set_anchor(Some(9), 10);
    ui.set_cursor(Some(9), 10);
    ui.clamp_cursor(4);
    assert_eq!(ui.range(), Some((3, 3)));
    ui.clamp_cursor(0);
    assert_eq!(ui.range(), None);
}

#[test]
fn cursor_steps_and_clamps_at_both_ends() {
    use crate::ui_state::UiState;

    let mut ui = UiState::new();
    assert_eq!(ui.cursor(), None);
    // From nothing, the direction of travel decides the entry point.
    ui.move_cursor(1, 10);
    assert_eq!(ui.cursor(), Some(0));
    ui.move_cursor(-1, 10);
    assert_eq!(ui.cursor(), Some(0), "at the start, left clamps");
    ui.move_cursor(1, 10);
    ui.move_cursor(1, 10);
    assert_eq!(ui.cursor(), Some(2));
    ui.set_cursor(Some(usize::MAX), 10);
    assert_eq!(ui.cursor(), Some(9), "past-the-end clamps to last");
    ui.move_cursor(1, 10);
    assert_eq!(ui.cursor(), Some(9), "right clamps at the end");
    // A shorter run re-clamps; an empty one clears.
    ui.clamp_cursor(3);
    assert_eq!(ui.cursor(), Some(2));
    ui.clamp_cursor(0);
    assert_eq!(ui.cursor(), None);
}

#[test]
fn chart_clicks_map_columns_to_point_indices() {
    use crate::ui_state::{TimelineGeometry, UiState};
    use ratatui::layout::Rect;

    let geometry = TimelineGeometry {
        charts: [Rect::new(10, 5, 100, 10), Rect::new(110, 5, 100, 10)],
        minimap: Rect::new(10, 16, 200, 1),
        points: 11,
        window: None,
    };
    // Ten usable columns per ten steps: left edge is point 0, right is 10.
    assert_eq!(geometry.index_at(0, 11), Some(0));
    assert_eq!(geometry.index_at(0, 109), Some(10));
    assert_eq!(geometry.index_at(1, 111), Some(0));
    assert_eq!(geometry.index_at(2, 11), None, "no third chart");
    assert_eq!(
        TimelineGeometry {
            charts: [Rect::new(0, 0, 0, 0), Rect::new(0, 0, 0, 0)],
            minimap: Rect::new(0, 0, 0, 0),
            points: 11,
            window: None,
        }
        .index_at(0, 5),
        None,
        "a zero-width chart maps nowhere"
    );
    assert_eq!(
        TimelineGeometry {
            charts: [Rect::new(10, 5, 100, 10), Rect::new(110, 5, 100, 10)],
            minimap: Rect::new(10, 16, 200, 1),
            points: 0,
            window: None,
        }
        .index_at(0, 50),
        None,
        "no points maps nowhere"
    );
    // Zoomed clicks land inside the visible window, not at that fraction of
    // the whole run (REVIEW §3.5).
    let zoomed = TimelineGeometry {
        charts: [Rect::new(10, 5, 100, 10), Rect::new(110, 5, 100, 10)],
        minimap: Rect::new(10, 16, 200, 1),
        points: 101,
        window: Some((24, 76)),
    };
    assert_eq!(zoomed.index_at(0, 11), Some(24));
    assert_eq!(zoomed.index_at(0, 109), Some(75));
    assert_eq!(zoomed.minimap_index_at(11), Some(0), "minimap is unzoomed");
    let _ = UiState::new();
}

#[test]
fn viewport_zooms_around_a_center_and_returns_to_full() {
    use crate::ui_state::UiState;

    let mut ui = UiState::new();
    assert_eq!(ui.viewport(), None);
    assert_eq!(ui.viewport_indices(100), None);
    // Zoom in at the middle: a quarter window, centered.
    ui.zoom_viewport(Some(0.5), 2.0, 100);
    assert_eq!(ui.viewport(), Some((0.25, 0.75)));
    assert_eq!(ui.viewport_indices(100), Some((24, 76)));
    // Again around the cursor fraction: eighths.
    ui.zoom_viewport(Some(0.5), 2.0, 100);
    assert_eq!(ui.viewport(), Some((0.375, 0.625)));
    // Zooming out restores, then clears: a 99% window behaves like full
    // but would still render brackets, so it collapses instead.
    ui.zoom_viewport(Some(0.5), 0.5, 100);
    assert_eq!(ui.viewport(), Some((0.25, 0.75)));
    ui.zoom_viewport(Some(0.5), 0.5, 100);
    assert_eq!(ui.viewport(), None);
    // Edges clamp inside the run rather than sliding past it.
    ui.zoom_viewport(Some(0.0), 2.0, 100);
    assert_eq!(ui.viewport(), Some((0.0, 0.25)));
    ui.zoom_viewport(Some(1.0), 4.0, 100);
    let (lo, hi) = ui.viewport().expect("zoomed");
    assert!(lo >= 0.0 && hi <= 1.0, "{lo} {hi}");
    assert!(hi - lo >= 2.0 / 99.0, "never narrower than two points");
    // Degenerate inputs change nothing.
    ui.clear_viewport();
    ui.zoom_viewport(Some(0.5), 2.0, 1);
    assert_eq!(ui.viewport(), None);
    ui.zoom_viewport(Some(f64::NAN), 2.0, 100);
    assert_eq!(ui.viewport(), None, "NaN centers nothing");
}

#[test]
fn minimap_click_jumps_the_cursor() {
    use crate::model::Focus;
    use crate::ui_state::{TimelineGeometry, UiState};
    use ratatui::layout::Rect;

    let mut ui = UiState::new();
    ui.hits_mut()
        .push(Rect::new(10, 20, 100, 1), Target::Minimap);
    ui.set_timeline_geometry(Some(TimelineGeometry {
        charts: [Rect::new(10, 5, 100, 10), Rect::new(110, 5, 100, 10)],
        minimap: Rect::new(10, 20, 100, 1),
        points: 101,
        window: None,
    }));
    let click = |column| MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row: 20,
        modifiers: KeyModifiers::NONE,
    };
    assert_eq!(
        action_for_mouse(&click(11), &mut ui),
        Some(Action::FocusPanel(Focus::Timeline))
    );
    assert_eq!(ui.cursor(), Some(0));
    assert_eq!(
        action_for_mouse(&click(109), &mut ui),
        Some(Action::FocusAndMaximize(Focus::Timeline))
    );
    assert_eq!(ui.cursor(), Some(100));
}

#[test]
fn note_keys_map_to_jump_and_create() {
    let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
    assert_eq!(
        action_for(&press(KeyCode::Char('n'))),
        Some(Action::NoteNext)
    );
    assert_eq!(
        action_for(&press(KeyCode::Char('N'))),
        Some(Action::NotePrev)
    );
    assert_eq!(
        action_for(&press(KeyCode::Char('a'))),
        Some(Action::NoteCreate)
    );
    let shift_n = KeyEvent::new(KeyCode::Char('n'), KeyModifiers::SHIFT);
    assert_eq!(action_for(&shift_n), Some(Action::NotePrev));
}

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
fn chart_click_positions_the_cursor() {
    use crate::model::Focus;
    use crate::ui_state::{TimelineGeometry, UiState};

    let mut ui = UiState::new();
    ui.hits_mut()
        .push(Rect::new(10, 5, 100, 10), Target::TimelineChart(0));
    ui.set_timeline_geometry(Some(TimelineGeometry {
        charts: [Rect::new(10, 5, 100, 10), Rect::new(110, 5, 100, 10)],
        minimap: Rect::new(10, 16, 200, 1),
        points: 11,
        window: None,
    }));
    let click = |column| MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row: 6,
        modifiers: KeyModifiers::NONE,
    };
    assert_eq!(
        action_for_mouse(&click(11), &mut ui),
        Some(Action::FocusPanel(Focus::Timeline))
    );
    assert_eq!(ui.cursor(), Some(0));
    assert_eq!(
        action_for_mouse(&click(109), &mut ui),
        Some(Action::FocusAndMaximize(Focus::Timeline))
    );
    assert_eq!(ui.cursor(), Some(10));
}

#[test]
fn palette_filter_matches_labels_and_keys() {
    use crate::ui_state::{PaletteState, palette_rows};

    let rows = palette_rows(&[]);
    let all = PaletteState::default();
    assert_eq!(all.filter(&rows).len(), rows.len());
    let quit = PaletteState {
        query: "quit".to_string(),
        selected: 0,
    };
    let matched = quit.filter(&rows);
    assert_eq!(matched.len(), 1);
    assert_eq!(rows[matched[0]].label, "Quit");
    let none = PaletteState {
        query: "zzz-no-such-action".to_string(),
        selected: 0,
    };
    assert!(none.filter(&rows).is_empty());
}

/// A stored session with partial scheduler coverage must state the
/// limitation in the ledger: percentiles over a partial filter read as whole
/// ones if nothing says otherwise.
#[test]
fn incomplete_coverage_is_shown_not_hidden() {
    use crate::fixtures::{Fixture, view};

    let mut view = view(Fixture::Steady);
    let mut summary = view
        .scheduler
        .clone()
        .expect("steady fixture has scheduler");
    summary.coverage = Some(ryuk_core::scheduler::SchedulerCoverage {
        discovered: 8,
        registered: 7,
        unregistered: 1,
        ..ryuk_core::scheduler::SchedulerCoverage::default()
    });
    view.scheduler = Some(summary);

    let backend = ratatui::backend::TestBackend::new(140, 35);
    let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
    terminal
        .draw(|frame| render(frame, &view, &mut UiState::new()))
        .expect("draw");
    let rendered = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(
        rendered.contains("1 thread(s) not yet in the filter"),
        "the ledger must state the coverage limitation:\n{rendered}"
    );
}

#[test]
fn clicks_map_through_hit_regions() {
    use crate::model::Focus;
    use crate::ui_state::UiState;

    let mut ui = UiState::new();
    ui.hits_mut()
        .push(Rect::new(0, 0, 30, 10), Target::Panel(Focus::Timeline));
    ui.hits_mut()
        .push(Rect::new(1, 2, 10, 2), Target::Session(1));
    let click = |column, row| MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    assert_eq!(
        action_for_mouse(&click(2, 3), &mut ui),
        Some(Action::SelectSession(1))
    );
    assert_eq!(
        action_for_mouse(&click(2, 5), &mut ui),
        Some(Action::FocusPanel(Focus::Timeline))
    );
    assert_eq!(action_for_mouse(&click(30, 0), &mut ui), None);
    assert_eq!(
        action_for_mouse(
            &MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            },
            &mut ui
        ),
        Some(Action::SelectPrevious)
    );
}

#[test]
fn double_click_focuses_and_maximizes() {
    use crate::model::Focus;
    use crate::ui_state::UiState;

    let mut ui = UiState::new();
    ui.hits_mut()
        .push(Rect::new(0, 0, 30, 10), Target::Panel(Focus::Timeline));
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 2,
        row: 5,
        modifiers: KeyModifiers::NONE,
    };
    assert_eq!(
        action_for_mouse(&click, &mut ui),
        Some(Action::FocusPanel(Focus::Timeline))
    );
    assert_eq!(
        action_for_mouse(&click, &mut ui),
        Some(Action::FocusAndMaximize(Focus::Timeline))
    );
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

/// The live path, end to end inside the view: a real socket delivers
/// observations, the TUI's live state folds them in, and the derived
/// timeline reflects them.
///
/// This is the test that would fail if the TUI were still reading only
/// stored history — a running session's store is locked and its record is
/// not written until finalize, so a store-only ledger shows nothing at all
/// while a session runs.
#[test]
fn a_live_session_reaches_the_rendered_view() {
    use std::os::unix::net::UnixListener;

    let root = std::env::temp_dir().join(format!("ryuk-tui-liveview-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("socket dir");
    let socket = root.join("live.sock");
    let paths = StoragePaths::from_values(
        Some(root.join("data").as_os_str()),
        Some(root.join("state").as_os_str()),
        Some(root.join("config").as_os_str()),
        Some(root.as_os_str()),
    );

    // A finished stored session, so the view has something to select.
    seed_session(&root, &[sample(0, 0, 100)], 1);

    // A live session for the same PID publishing on a socket, with its
    // tracker present — the two facts the session list uses to mark a row
    // live and to offer a socket.
    let tracker = paths.run_dir().join("2.pid");
    std::fs::create_dir_all(paths.run_dir()).expect("run dir");
    std::fs::write(&tracker, "{}").expect("tracker");
    let listener = UnixListener::bind(&socket).expect("bind");
    let producer = std::thread::spawn(move || {
        use std::io::Write;
        let (mut stream, _address) = listener.accept().expect("accept");
        let header = ryuk_core::live::LiveHeader {
            pid: 2,
            process_start_time: 3,
            comm: "worker".to_string(),
            cmdline: "worker".to_string(),
            monotonic_start_nanos: 0,
            wall_start_secs: 1_700_000_000,
            clock_ticks_per_second: 100,
            interval_nanos: 1_000_000_000,
            store_path: None,
        };
        let mut burst = Vec::new();
        burst.extend(ryuk_core::live::encode(
            &ryuk_core::live::LiveMessage::Header(header),
        ));
        for (tick, cpu) in [(1_u64, 50_u64), (2, 150)] {
            burst.extend(ryuk_core::live::encode(
                &ryuk_core::live::LiveMessage::Samples(ryuk_core::live::SampleBatch::single(
                    sample_at(tick * 1_000_000_000, tick, cpu, 8_192),
                )),
            ));
        }
        stream.write_all(&burst).expect("write");
        std::thread::sleep(std::time::Duration::from_millis(300));
    });

    // Drive the same code the event loop drives: connect, drain, ingest,
    // derive, render.
    let mut client = crate::live::LiveClient::connect(&socket).expect("connect");
    let mut live = crate::live::LiveSession::new();
    for _ in 0..5 {
        let drained = client.drain().expect("drain");
        for message in drained.messages() {
            live.ingest(message.clone());
        }
        if live.len() == 2 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    producer.join().expect("producer");

    assert_eq!(live.header().expect("header").pid, 2);
    assert_eq!(live.len(), 2, "both live samples must be folded in");

    // A live view renders: the badge and the chart both come from it.
    let mut view = load_ledger(&paths, None, None, None, 100).expect("ledger");
    assert!(view.live.is_none(), "stored view has no live state yet");
    view.live = Some(live);
    view.points = ryuk_analysis::timeline(&view.live.as_ref().expect("live").to_vec(), 100);
    view.summary = ryuk_analysis::summarize(&view.live.as_ref().expect("live").to_vec(), 100);

    let backend = ratatui::backend::TestBackend::new(120, 35);
    let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
    terminal
        .draw(|frame| render(frame, &view, &mut UiState::new()))
        .expect("draw");
    let rendered = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("LIVE"), "a live row must say so");
    assert!(rendered.contains("RYUK LEDGER"));

    let _ = std::fs::remove_dir_all(root);
}

/// While streaming, the wakeup card must show the live numbers and must
/// mark them approximate. A live P99 read as a final one is a wrong
/// number, and the `≈` is what keeps it honest.
#[test]
fn a_live_wakeup_card_shows_approximate_percentiles() {
    let root = std::env::temp_dir().join(format!("ryuk-tui-livepct-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let paths = seed_session(&root, &[sample(0, 0, 100)], 1);

    let mut view = load_ledger(&paths, None, None, None, 100).expect("ledger");
    let mut live = crate::live::LiveSession::new();
    live.ingest(ryuk_core::live::LiveMessage::Scheduler(
        ryuk_core::live::SchedulerSnapshot {
            wakeups: 40,
            paired: 30,
            unpaired: 10,
            p50_nanos: Some(25_000),
            p99_nanos: Some(4_000_000),
            buckets: [1, 2, 3, 4, 5, 6],
            lost_events: 0,
        },
    ));
    view.live = Some(live);

    let backend = ratatui::backend::TestBackend::new(140, 35);
    let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
    terminal
        .draw(|frame| render(frame, &view, &mut UiState::new()))
        .expect("draw");
    let rendered = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    // The value formatting is the shared `fmt_latency`, so these strings
    // match what `ryuk report` prints for the same measurement. U+00B5 is
    // the micro sign; U+03BC is a Greek letter that merely looks like one.
    assert!(
        rendered.contains("\u{2248}P50: 25 \u{b5}s"),
        "live median must be shown and marked approximate:\n{rendered}"
    );
    assert!(
        rendered.contains("\u{2248}P99: 4 ms"),
        "live tail must be shown and marked approximate:\n{rendered}"
    );
    let _ = std::fs::remove_dir_all(root);
}

/// A live session with nothing paired yet has no delays to report. The card
/// must say so rather than show zero, because zero is a real measurement
/// and this is an absence.
#[test]
fn an_unpaired_live_session_reports_no_delays() {
    let root = std::env::temp_dir().join(format!("ryuk-tui-liveunpaired-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let paths = seed_session(&root, &[sample(0, 0, 100)], 1);

    let mut view = load_ledger(&paths, None, None, None, 100).expect("ledger");
    let mut live = crate::live::LiveSession::new();
    live.ingest(ryuk_core::live::LiveMessage::Scheduler(
        ryuk_core::live::SchedulerSnapshot {
            wakeups: 3,
            paired: 0,
            unpaired: 3,
            p50_nanos: None,
            p99_nanos: None,
            buckets: [0; 6],
            lost_events: 0,
        },
    ));
    view.live = Some(live);

    let backend = ratatui::backend::TestBackend::new(140, 35);
    let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
    terminal
        .draw(|frame| render(frame, &view, &mut UiState::new()))
        .expect("draw");
    let rendered = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(
        rendered.contains("\u{2248}P50: \u{2014}"),
        "absent delays must read as absent, not zero:\n{rendered}"
    );
    let _ = std::fs::remove_dir_all(root);
}

/// Loss has to be visible in the view, not just counted in the model: a
/// viewer who cannot see the seam would read the gap as the target's
/// behaviour.
#[test]
fn live_loss_is_reported_in_the_view() {
    let mut live = crate::live::LiveSession::new();
    live.ingest(ryuk_core::live::LiveMessage::Samples(
        ryuk_core::live::SampleBatch {
            samples: vec![sample(0, 0, 1)],
            dropped: 5,
        },
    ));
    let summary = live.loss_summary().expect("loss must be described");
    assert!(summary.contains("dropped"), "{summary}");

    let root = std::env::temp_dir().join(format!("ryuk-tui-lossview-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let paths = StoragePaths::from_values(
        Some(root.join("data").as_os_str()),
        Some(root.join("state").as_os_str()),
        Some(root.join("config").as_os_str()),
        Some(root.as_os_str()),
    );
    seed_session(&root, &[sample(0, 0, 100)], 1);
    let mut view = load_ledger(&paths, None, None, None, 100).expect("ledger");
    view.live = Some(live);
    let backend = ratatui::backend::TestBackend::new(140, 35);
    let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
    terminal
        .draw(|frame| render(frame, &view, &mut UiState::new()))
        .expect("draw");
    let rendered = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(
        rendered.contains("dropped"),
        "the header must state the loss:\n{rendered}"
    );
    let _ = std::fs::remove_dir_all(root);
}
