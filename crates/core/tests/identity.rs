//! Определение названия и исполнителя по сети для файлов без тегов (фоновый проход и «Обновить»).
//! Сеть — фейк из `common`.

mod common;

use std::time::Duration;

use common::*;
use core_model::*;
use providers::covers::CoverStore;
use storage::Db;

const FILE_TITLE: &str = "Just Your Doll - Snow Strippers";

fn music_with_untagged_file(tmp: &std::path::Path) -> std::path::PathBuf {
    let music = tmp.join("music");
    std::fs::create_dir_all(&music).unwrap();
    write_wav(&music.join(format!("{FILE_TITLE}.wav")), None);
    music
}

/// Ждёт, пока в списке фонотеки появится запись с исполнителем `artist`.
fn wait_for_artist(h: &Harness, artist: &'static str) {
    wait_for(&h.rx, |e| match e {
        CoreEvent::Library(LibraryEvent::Tracks { rows, .. }) => rows.iter().any(|r| r.artist == artist),
        _ => false,
    });
}

#[test]
fn untagged_file_gets_identity_and_cover_from_background_pass() {
    let tmp = tempfile::tempdir().unwrap();
    let music = music_with_untagged_file(tmp.path());
    let covers = tmp.path().join("covers");
    let db_path = tmp.path().join("library.db");
    let cover = png(64, 64, [200, 60, 20]);

    let h = start(&db_path, &covers, Options { serve: true, cover, ..Default::default() });
    add_root_and_scan(&h, &music);
    // Списки присылаются после применения обложки, поэтому к событию о новом исполнителе обложка уже есть.
    wait_for_artist(&h, "Just Your Doll");
    sync(&h.core, &h.rx);
    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();

    let db = Db::open(&db_path).unwrap();
    let id = recording_titled(&db_path, "Snow Strippers");
    let meta = db.recording_meta(id).unwrap().unwrap();
    assert_eq!(meta.title, "Snow Strippers");
    assert_eq!(meta.artist, "Just Your Doll");
    assert_eq!(meta.mb_recording_id.as_deref(), Some(REC_MBID));
    assert!(meta.cover_key.is_some());
    let origin = db.metadata_origin(id).unwrap().unwrap();
    assert!(origin.contains("title=MusicBrainz"), "{origin}");
    assert!(origin.contains("artist=MusicBrainz"), "{origin}");
    assert!(origin.contains("cover=CoverArtArchive"), "{origin}");
    // Поиск находит запись по новому исполнителю (FTS обновлён).
    assert_eq!(db.search("doll", 10).unwrap().len(), 1);
    assert!(db.search("Неизвестный", 10).unwrap().is_empty());
}

#[test]
fn identity_only_pass_leaves_existing_cover_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let music = music_with_untagged_file(tmp.path());
    let covers = tmp.path().join("covers");
    let db_path = tmp.path().join("library.db");
    let existing = png(40, 40, [30, 120, 220]);
    let key = CoverStore::new(&covers).unwrap().store(&existing).unwrap().0.0;

    // Сеть выключена при сканировании: фоновый проход не идёт.
    set_setting(&db_path, "metadata.online", "0");
    let h = start(&db_path, &covers, Options { serve: true, cover: png(8, 8, [1, 2, 3]), ..Default::default() });
    add_root_and_scan(&h, &music);
    let rid = recording_titled(&db_path, FILE_TITLE);
    Db::open(&db_path).unwrap().set_recording_cover(rid, &key, 0x0011_2233, "LocalFileTags").unwrap();

    // Включаем: у записи есть обложка, но исполнитель неизвестен — определяем только его.
    h.calls.lock().unwrap().clear();
    h.core.send(UiCommand::SetOnlineMetadata { enabled: true });
    wait_for_artist(&h, "Just Your Doll");
    sync(&h.core, &h.rx);
    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();

    assert_eq!(count(&h.calls, "caa"), 0, "обложку у записи с обложкой не ищем");
    assert_eq!(count(&h.calls, "download"), 0);
    assert_eq!(count(&h.calls, "dz_search"), 0, "определение завершилось на MusicBrainz");
    assert!(count(&h.calls, "mb") >= 1);

    let db = Db::open(&db_path).unwrap();
    let meta = db.recording_meta(rid).unwrap().unwrap();
    assert_eq!(meta.artist, "Just Your Doll");
    assert_eq!(meta.cover_key.as_deref(), Some(key.as_str()), "обложка не меняется");
    assert_eq!(db.metadata_origin(rid).unwrap().unwrap(), "tags=LocalFileTags;cover=LocalFileTags;title=MusicBrainz;artist=MusicBrainz");
}

#[test]
fn rescan_keeps_identity_while_file_stays_untagged() {
    let tmp = tempfile::tempdir().unwrap();
    let music = music_with_untagged_file(tmp.path());
    let covers = tmp.path().join("covers");
    let db_path = tmp.path().join("library.db");
    let file = music.join(format!("{FILE_TITLE}.wav"));

    let h = start(&db_path, &covers, Options { serve: true, cover: png(16, 16, [9, 9, 9]), ..Default::default() });
    add_root_and_scan(&h, &music);
    wait_for_artist(&h, "Just Your Doll");
    sync(&h.core, &h.rx);

    // Файл перезаписан (новый mtime), тегов по-прежнему нет: пересканирование читает его заново.
    std::thread::sleep(Duration::from_millis(60));
    write_wav(&file, None);
    h.core.send(UiCommand::Library(LibraryCommand::Rescan));
    wait_for(&h.rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::ScanProgress { done: true, .. })));
    let events = sync(&h.core, &h.rx);
    let last_tracks = events.iter().rev().find_map(|e| match e {
        CoreEvent::Library(LibraryEvent::Tracks { rows, .. }) => Some(rows.clone()),
        _ => None,
    });
    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();

    let db = Db::open(&db_path).unwrap();
    let id = recording_titled(&db_path, "Snow Strippers");
    let meta = db.recording_meta(id).unwrap().unwrap();
    assert_eq!(meta.artist, "Just Your Doll", "пересканирование не возвращает заглушку");
    assert_eq!(meta.title, "Snow Strippers");
    if let Some(rows) = last_tracks {
        assert!(rows.iter().all(|r| r.artist != "Неизвестный исполнитель"));
    }
}

#[test]
fn identity_with_no_match_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let music = music_with_untagged_file(tmp.path());
    let covers = tmp.path().join("covers");
    let db_path = tmp.path().join("library.db");

    let h = start(&db_path, &covers, Options { serve: false, ..Default::default() });
    add_root_and_scan(&h, &music);
    // Ждём завершения фонового прохода: список запросов к сети ещё не пуст, значит проход шёл.
    wait_until(|| count(&h.calls, "itunes") >= 1);
    sync(&h.core, &h.rx);
    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();

    let db = Db::open(&db_path).unwrap();
    let rows = db.list_tracks(0, 10).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].title, FILE_TITLE);
    assert_eq!(rows[0].artist, "Неизвестный исполнитель");
}
