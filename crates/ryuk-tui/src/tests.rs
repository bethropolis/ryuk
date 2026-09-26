use std::path::Path;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::*;
use crate::app::{Action, action_for};
use crate::format::{format_seconds, truncate};
use crate::model::load_ledger;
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
    RawSample {
        timestamp: MonotonicTimestamp::from_nanos(nanos),
        tick: 0,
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
        chunk_format_version: CHUNK_FORMAT_VERSION,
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

    let view = load_ledger(&paths, None, None, 100).expect("ledger");
    assert_eq!(view.sessions.len(), 1);
    assert_eq!(view.sessions[0].meta.pid, 2);
    assert!(!view.sessions[0].live);
    assert_eq!(
        view.active_store_path,
        paths.sessions_dir().join("20260101_000000_p2_hash.redb")
    );

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn ledger_renders_with_ratatui_test_backend() {
    let root = temp_root("render");
    let _ = std::fs::remove_dir_all(&root);
    let paths = seed_session(&root, &[sample(0, 0, 100)], 1);

    let view = load_ledger(&paths, None, None, 100).expect("ledger");
    let backend = ratatui::backend::TestBackend::new(120, 35);
    let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
    terminal.draw(|frame| render(frame, &view)).expect("draw");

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
