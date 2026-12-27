//! Определение исполнителя по сети для файлов без тегов: origin, FTS, пересканирование,
//! кеш счётчика и порядок страницы фонотеки.

use super::*;

const UNKNOWN: &str = "Неизвестный исполнитель";

fn untagged(path: &str, mtime_ms: i64) -> ScannedTrack {
    // Как `providers::local::read_track` для файла без тегов: название — имя файла, исполнитель — заглушка.
    let stem = Path::new(path).file_stem().unwrap().to_string_lossy().into_owned();
    ScannedTrack {
        path: path.to_string(),
        size_bytes: 1000,
        mtime_ms,
        title: stem,
        artist: UNKNOWN.to_string(),
        duration_ms: Some(180_000),
        ..Default::default()
    }
}

fn tagged(path: &str, title: &str, artist: &str, mtime_ms: i64) -> ScannedTrack {
    ScannedTrack {
        title: title.to_string(),
        artist: artist.to_string(),
        ..untagged(path, mtime_ms)
    }
}

fn db_with_root() -> Db {
    let db = Db::open_in_memory().unwrap();
    db.add_root("/music").unwrap();
    db
}

fn origin(db: &Db, id: RecordingId) -> String {
    db.metadata_origin(id).unwrap().unwrap()
}

#[test]
fn identity_replaces_unknown_artist_and_updates_search() {
    let mut db = db_with_root();
    let (rid, _) = db.upsert_local_track("/music", &untagged("/music/Just Your Doll - Snow Strippers.mp3", 1)).unwrap();
    assert!(db.set_recording_identity(rid, "Snow Strippers", "Just Your Doll", "MusicBrainz").unwrap());

    let meta = db.recording_meta(rid).unwrap().unwrap();
    assert_eq!(meta.title, "Snow Strippers");
    assert_eq!(meta.artist, "Just Your Doll");
    assert_eq!(origin(&db, rid), "tags=LocalFileTags;title=MusicBrainz;artist=MusicBrainz");

    // FTS5 индексирует новые значения (триггер обновления), старые больше не находятся.
    let hits = db.search("doll", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].artist, "Just Your Doll");
    assert!(db.search("Неизвестный", 10).unwrap().is_empty());

    // Нормализованные столбцы для сортировки и группировки тоже обновлены.
    let (title_norm, artist_norm): (String, String) = db
        .conn
        .query_row("SELECT title_norm, artist_norm FROM recordings WHERE id = ?1", params![rid.0], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(title_norm, "snow strippers");
    assert_eq!(artist_norm, "just your doll");
}

#[test]
fn identity_never_overrides_a_real_artist() {
    let mut db = db_with_root();
    let (rid, _) = db.upsert_local_track("/music", &tagged("/music/a.mp3", "Song", "Real Artist", 1)).unwrap();
    assert!(!db.set_recording_identity(rid, "Other", "Other Artist", "MusicBrainz").unwrap());
    let meta = db.recording_meta(rid).unwrap().unwrap();
    assert_eq!((meta.title.as_str(), meta.artist.as_str()), ("Song", "Real Artist"));
    assert_eq!(origin(&db, rid), "LocalFileTags");
}

#[test]
fn identity_rejects_empty_values_and_unknown_recordings() {
    let mut db = db_with_root();
    let (rid, _) = db.upsert_local_track("/music", &untagged("/music/x.mp3", 1)).unwrap();
    assert!(!db.set_recording_identity(rid, "  ", "Artist", "MusicBrainz").unwrap());
    assert!(!db.set_recording_identity(rid, "Title", "", "MusicBrainz").unwrap());
    assert!(!db.set_recording_identity(RecordingId(9_999), "T", "A", "MusicBrainz").unwrap());
}

#[test]
fn rescan_keeps_identified_values_while_file_has_no_tags() {
    let mut db = db_with_root();
    let (rid, _) = db.upsert_local_track("/music", &untagged("/music/Just Your Doll - Snow Strippers.mp3", 1)).unwrap();
    db.set_recording_identity(rid, "Snow Strippers", "Just Your Doll", "MusicBrainz").unwrap();

    // Файл изменился (новый mtime), но тегов по-прежнему нет.
    let (again, _) = db.upsert_local_track("/music", &untagged("/music/Just Your Doll - Snow Strippers.mp3", 2)).unwrap();
    assert_eq!(again, rid);
    let meta = db.recording_meta(rid).unwrap().unwrap();
    assert_eq!(meta.title, "Snow Strippers");
    assert_eq!(meta.artist, "Just Your Doll");
    assert_eq!(origin(&db, rid), "tags=LocalFileTags;title=MusicBrainz;artist=MusicBrainz");
}

#[test]
fn rescan_with_real_tags_wins_and_drops_network_origin() {
    let mut db = db_with_root();
    let (rid, _) = db.upsert_local_track("/music", &untagged("/music/a.mp3", 1)).unwrap();
    db.set_recording_identity(rid, "Guessed", "Guessed Artist", "DeezerPublic").unwrap();

    // Пользователь прописал теги: они побеждают, а поля origin от сети сбрасываются.
    db.upsert_local_track("/music", &tagged("/music/a.mp3", "Real Title", "Real Artist", 2)).unwrap();
    let meta = db.recording_meta(rid).unwrap().unwrap();
    assert_eq!((meta.title.as_str(), meta.artist.as_str()), ("Real Title", "Real Artist"));
    assert_eq!(origin(&db, rid), "tags=LocalFileTags");
    assert_eq!(db.search("Guessed", 10).unwrap().len(), 0);
}

#[test]
fn rescan_keeps_identified_artist_when_only_title_is_tagged() {
    let mut db = db_with_root();
    let (rid, _) = db.upsert_local_track("/music", &untagged("/music/a.mp3", 1)).unwrap();
    db.set_recording_identity(rid, "Guessed", "Guessed Artist", "MusicBrainz").unwrap();
    // Теги названия появились, исполнителя нет: название берём из тегов, исполнителя сохраняем.
    db.upsert_local_track("/music", &tagged("/music/a.mp3", "Tagged Title", UNKNOWN, 2)).unwrap();
    let meta = db.recording_meta(rid).unwrap().unwrap();
    assert_eq!(meta.title, "Tagged Title");
    assert_eq!(meta.artist, "Guessed Artist");
    assert_eq!(origin(&db, rid), "tags=LocalFileTags;artist=MusicBrainz");
}

#[test]
fn enrichment_cursor_visits_unknown_artist_even_with_cover() {
    let mut db = db_with_root();
    let (with_cover_unknown, _) = db.upsert_local_track("/music", &untagged("/music/a.mp3", 1)).unwrap();
    let (tagged_no_cover, _) = db.upsert_local_track("/music", &tagged("/music/b.mp3", "B", "Band", 1)).unwrap();
    let (tagged_cover, _) = db.upsert_local_track("/music", &tagged("/music/c.mp3", "C", "Band", 1)).unwrap();
    let (unknown_no_cover, _) = db.upsert_local_track("/music", &untagged("/music/d.mp3", 1)).unwrap();
    db.set_recording_cover(with_cover_unknown, &"ab".repeat(32), 1, "LocalFileTags").unwrap();
    db.set_recording_cover(tagged_cover, &"cd".repeat(32), 1, "LocalFileTags").unwrap();

    assert_eq!(db.next_recording_to_enrich(0).unwrap(), Some(with_cover_unknown));
    assert_eq!(db.next_recording_to_enrich(with_cover_unknown.0).unwrap(), Some(tagged_no_cover));
    assert_eq!(db.next_recording_to_enrich(tagged_no_cover.0).unwrap(), Some(unknown_no_cover));
    assert_eq!(db.next_recording_to_enrich(unknown_no_cover.0).unwrap(), None);
}

#[test]
fn count_tracks_stays_correct_across_writes() {
    let mut db = db_with_root();
    assert_eq!(db.count_tracks().unwrap(), 0);
    db.upsert_local_track("/music", &tagged("/music/a.mp3", "A", "X", 1)).unwrap();
    assert_eq!(db.count_tracks().unwrap(), 1);
    // Повторное чтение из кеша.
    assert_eq!(db.count_tracks().unwrap(), 1);
    db.upsert_local_tracks("/music", &[tagged("/music/b.mp3", "B", "X", 1), tagged("/music/c.mp3", "C", "X", 1)])
        .unwrap();
    assert_eq!(db.count_tracks().unwrap(), 3);
    // Обновление существующего файла число не меняет.
    db.upsert_local_track("/music", &tagged("/music/a.mp3", "A2", "X", 2)).unwrap();
    assert_eq!(db.count_tracks().unwrap(), 3);
    let kept: HashSet<String> = ["/music/a.mp3".to_string()].into_iter().collect();
    assert_eq!(db.remove_local_files_not_in("/music", &kept).unwrap(), 2);
    assert_eq!(db.count_tracks().unwrap(), 1);
    db.remove_root("/music").unwrap();
    assert_eq!(db.count_tracks().unwrap(), 0);
}

#[test]
fn list_tracks_uses_browse_index_without_temp_sort() {
    let db = db_with_root();
    let plan: Vec<String> = {
        let mut stmt = db
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT r.id FROM recordings r CROSS JOIN audio_candidates c
                 ON c.recording_id = r.id AND c.provider_id = 'local'
                 LEFT JOIN favorites f ON f.recording_id = r.id
                 ORDER BY r.artist_norm, r.album_title, r.disc_no, r.track_no, r.title_norm, r.id
                 LIMIT 10 OFFSET 0",
            )
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(3)).unwrap().map(|x| x.unwrap()).collect()
    };
    assert!(plan.iter().any(|l| l.contains("idx_recordings_browse")), "{plan:?}");
    assert!(plan.iter().all(|l| !l.contains("TEMP B-TREE")), "{plan:?}");
}

#[test]
fn moved_track_finds_own_file_by_name_and_length() {
    let mut db = db_with_root();
    db.upsert_local_track("/music", &tagged("/music/a.mp3", "Song", "Artist", 1)).unwrap();
    let own = db.recordings_with_file("song", "ARTIST", None, 7_000).unwrap();
    assert_eq!(own.len(), 1, "регистр не важен, длительность не известна");
    let length = db.recording_meta(own[0]).unwrap().unwrap().duration_ms.unwrap_or(0);
    assert_eq!(db.recordings_with_file("Song", "Artist", Some(length + 5_000), 7_000).unwrap(), own);
    if length > 0 {
        assert!(db.recordings_with_file("Song", "Artist", Some(length + 60_000), 7_000).unwrap().is_empty(), "другая версия");
    }
    assert!(db.recordings_with_file("Song", "Other", None, 7_000).unwrap().is_empty());
    // Запись без файла не подходит.
    db.insert_remote_candidate("Net", "Artist", Some(1_000), "ytdlp/youtube", "x").unwrap();
    assert!(db.recordings_with_file("Net", "Artist", None, 7_000).unwrap().is_empty());
}
