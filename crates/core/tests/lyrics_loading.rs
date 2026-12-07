//! Состояние загрузки текста песни: пока запрос в очереди, событие «текста нет» не отправляется.
//! Событие приходит из кеша (в том числе негативного) или по завершении запроса.

mod common;

use std::time::Duration;

use common::*;
use core_model::*;
use phono_core::enrich::LyricsSummary;
use storage::{Db, LyricsRow};

const TITLE: &str = "Song A";

fn scanned_track(tmp: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let music = tmp.join("music");
    std::fs::create_dir_all(&music).unwrap();
    write_wav(&music.join("a.wav"), Some((TITLE, "Artist A")));
    (music, tmp.join("library.db"))
}

fn play(h: &Harness, id: RecordingId) {
    h.core.send(UiCommand::PlayRecording { recording_id: id, candidate_id: None, enqueue_mode: EnqueueMode::PlayNow });
}

/// Первое событие о тексте для записи (любого вида).
fn first_lyrics_event(h: &Harness, id: RecordingId) -> Option<LyricsData> {
    match wait_for(&h.rx, |e| {
        matches!(e, CoreEvent::Library(LibraryEvent::Lyrics { recording_id, .. }) if *recording_id == id)
    }) {
        CoreEvent::Library(LibraryEvent::Lyrics { lyrics, .. }) => lyrics,
        _ => unreachable!(),
    }
}

fn lyrics_row(plain: Option<&str>, fetched_at_ms: i64) -> LyricsRow {
    LyricsRow {
        plain: plain.map(str::to_owned),
        synced: None,
        instrumental: false,
        source: "LRCLIB".into(),
        fetched_at_ms,
    }
}

#[test]
fn fetch_in_progress_shows_no_missing_state() {
    let tmp = tempfile::tempdir().unwrap();
    let (music, db_path) = scanned_track(tmp.path());
    let h = start(
        &db_path,
        &tmp.path().join("covers"),
        Options {
            lyrics: LyricsMode::Text(LyricsSummary { plain: Some("fetched words".into()), ..Default::default() }),
            lyrics_delay: Duration::from_millis(400),
            ..Default::default()
        },
    );
    add_root_and_scan(&h, &music);
    let id = recording_titled(&db_path, TITLE);

    play(&h, id);
    // Первое событие о тексте — уже с результатом. «Текста нет» во время загрузки не было.
    let lyrics = first_lyrics_event(&h, id).expect("текст должен прийти с результатом сети");
    assert_eq!(lyrics.plain.as_deref(), Some("fetched words"));
    sync(&h.core, &h.rx);
    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
    assert_eq!(count(&h.calls, "lyrics"), 1);
}

#[test]
fn offline_without_cache_reports_none_immediately() {
    let tmp = tempfile::tempdir().unwrap();
    let (music, db_path) = scanned_track(tmp.path());
    set_setting(&db_path, "metadata.online", "0");
    let h = start(&db_path, &tmp.path().join("covers"), Options { lyrics: LyricsMode::Text(LyricsSummary::default()), ..Default::default() });
    add_root_and_scan(&h, &music);
    let id = recording_titled(&db_path, TITLE);

    play(&h, id);
    assert!(first_lyrics_event(&h, id).is_none(), "без сети и кеша сразу «текста нет»");
    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
    assert_eq!(count(&h.calls, "lyrics"), 0);
}

#[test]
fn cached_negative_result_is_reported_without_network() {
    let tmp = tempfile::tempdir().unwrap();
    let (music, db_path) = scanned_track(tmp.path());
    let h = start(&db_path, &tmp.path().join("covers"), Options { lyrics: LyricsMode::Text(LyricsSummary::default()), ..Default::default() });
    add_root_and_scan(&h, &music);
    let id = recording_titled(&db_path, TITLE);
    Db::open(&db_path).unwrap().lyrics_put(id, &lyrics_row(None, now_ms())).unwrap();

    play(&h, id);
    assert!(first_lyrics_event(&h, id).is_none());
    sync(&h.core, &h.rx);
    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
    assert_eq!(count(&h.calls, "lyrics"), 0, "свежий негативный кеш не идёт в сеть");
}

#[test]
fn failed_fetch_ends_loading_with_none_and_stores_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let (music, db_path) = scanned_track(tmp.path());
    let h = start(&db_path, &tmp.path().join("covers"), Options { lyrics: LyricsMode::Fail, ..Default::default() });
    add_root_and_scan(&h, &music);
    let id = recording_titled(&db_path, TITLE);

    play(&h, id);
    assert!(first_lyrics_event(&h, id).is_none(), "после сбоя загрузка завершается «текста нет»");
    sync(&h.core, &h.rx);
    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
    assert_eq!(count(&h.calls, "lyrics"), 1);
    assert!(Db::open(&db_path).unwrap().lyrics_get(id).unwrap().is_none(), "сбой не кешируется");
}

#[test]
fn missing_result_is_cached_and_next_play_is_immediate() {
    let tmp = tempfile::tempdir().unwrap();
    let (music, db_path) = scanned_track(tmp.path());
    let h = start(&db_path, &tmp.path().join("covers"), Options { lyrics: LyricsMode::Missing, ..Default::default() });
    add_root_and_scan(&h, &music);
    let id = recording_titled(&db_path, TITLE);

    play(&h, id);
    assert!(first_lyrics_event(&h, id).is_none());
    sync(&h.core, &h.rx);
    assert_eq!(count(&h.calls, "lyrics"), 1);

    // Второй запуск: отрицательный результат взят из кеша, сеть не трогаем.
    play(&h, id);
    let events = sync(&h.core, &h.rx);
    assert!(events.iter().any(|e| matches!(
        e,
        CoreEvent::Library(LibraryEvent::Lyrics { recording_id, lyrics: None }) if *recording_id == id
    )));
    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
    assert_eq!(count(&h.calls, "lyrics"), 1);
    assert!(Db::open(&db_path).unwrap().lyrics_get(id).unwrap().is_some_and(|r| r.plain.is_none()));
}
