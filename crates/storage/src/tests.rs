use super::*;
use crate::playlists::NewPlaylistItem;
use core_model::{PlaylistKind, RecordingId};
use std::collections::HashSet;
use std::time::Instant;

fn track(path: &str, title: &str, artist: &str, album: &str, track_no: Option<u32>) -> ScannedTrack {
    ScannedTrack {
        path: path.to_string(),
        size_bytes: 1000,
        mtime_ms: 1_700_000_000_000,
        title: title.to_string(),
        artist: artist.to_string(),
        album: album.to_string(),
        track_no,
        duration_ms: Some(180_000),
        ..Default::default()
    }
}

fn db_with_root() -> Db {
    let db = Db::open_in_memory().unwrap();
    db.add_root("/music").unwrap();
    db
}

#[test]
fn migrations_from_zero_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lib.db");
    {
        let db = Db::open(&path).unwrap();
        let v: i64 = db
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        assert_eq!(SCHEMA_VERSION, 15);
        db.conn.prepare("SELECT rating FROM recordings").unwrap();
        // Таблицы миграции 3 на месте.
        db.conn.prepare("SELECT service, query_key, response, fetched_at FROM metadata_cache").unwrap();
        db.conn.prepare("SELECT recording_id, plain, synced, instrumental, source, fetched_at FROM lyrics").unwrap();
        // Колонки миграции 2 и FTS-таблица на месте.
        db.conn
            .prepare("SELECT album_artist, genre, rg_album_peak FROM recordings")
            .unwrap();
        db.conn.prepare("SELECT title FROM recordings_fts").unwrap();
        let fk: i64 = db
            .conn
            .pragma_query_value(None, "foreign_keys", |r| r.get(0))
            .unwrap();
        assert_eq!(fk, 1);
        db.set_setting("k", "v").unwrap();
    }
    // Повторное открытие: миграции не применяются заново, данные сохраняются.
    let db = Db::open(&path).unwrap();
    let v: i64 = db
        .conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(v, SCHEMA_VERSION);
    assert_eq!(db.get_setting("k").unwrap().as_deref(), Some("v"));
}

#[test]
fn upsert_same_path_twice_updates_single_row() {
    let mut db = db_with_root();
    let (rid, cid) = db
        .upsert_local_track("/music", &track("/music/a.flac", "Old Title", "Artist", "Album", Some(1)))
        .unwrap();
    let (rid2, cid2) = db
        .upsert_local_track(
            "/music",
            &ScannedTrack {
                size_bytes: 2000,
                ..track("/music/a.flac", "New Title", "Artist", "Album", Some(1))
            },
        )
        .unwrap();
    assert_eq!(rid, rid2);
    assert_eq!(cid, cid2);
    assert_eq!(db.count_tracks().unwrap(), 1);

    let known = db.known_local_files("/music").unwrap();
    assert_eq!(known["/music/a.flac"], (2000, 1_700_000_000_000));
    assert_eq!(
        db.local_path_for_candidate(cid).unwrap().as_deref(),
        Some("/music/a.flac")
    );
    // FTS-триггер переиндексировал название.
    assert!(db.search("Old", 10).unwrap().is_empty());
    assert_eq!(db.search("New", 10).unwrap().len(), 1);
}

#[test]
fn remove_local_files_not_in_deletes_missing_only() {
    let mut db = db_with_root();
    db.upsert_local_track("/music", &track("/music/a.mp3", "Alpha", "X", "", None))
        .unwrap();
    db.upsert_local_track("/music", &track("/music/b.mp3", "Beta", "X", "", None))
        .unwrap();
    let (_, cid_c) = db
        .upsert_local_track("/music", &track("/music/c.mp3", "Gamma", "X", "", None))
        .unwrap();
    let seen: HashSet<String> = ["/music/a.mp3", "/music/b.mp3"]
        .iter()
        .map(|s| s.to_string())
        .collect();

    assert_eq!(db.remove_local_files_not_in("/music", &seen).unwrap(), 1);
    assert_eq!(db.count_tracks().unwrap(), 2);
    assert_eq!(db.local_path_for_candidate(cid_c).unwrap(), None);
    assert!(db.search("Gamma", 10).unwrap().is_empty());
    assert_eq!(db.known_local_files("/music").unwrap().len(), 2);
}

#[test]
fn remove_root_removes_its_files() {
    let mut db = db_with_root();
    db.upsert_local_track("/music", &track("/music/a.mp3", "Alpha", "X", "", None))
        .unwrap();
    db.remove_root("/music").unwrap();
    assert!(db.list_roots().unwrap().is_empty());
    assert_eq!(db.count_tracks().unwrap(), 0);
    let n: i64 = db
        .conn
        .query_row("SELECT COUNT(*) FROM recordings", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 0);
}

#[test]
fn upsert_into_unknown_root_fails() {
    let mut db = db_with_root();
    let err = db.upsert_local_track("/elsewhere", &track("/elsewhere/a.mp3", "A", "B", "", None));
    assert!(err.is_err());
}

#[test]
fn list_order_is_artist_album_track_title() {
    let mut db = db_with_root();
    let tracks = [
        track("/music/1.mp3", "Zed", "B", "X", Some(1)),
        track("/music/2.mp3", "Alpha", "A", "Y", Some(1)),
        track("/music/3.mp3", "Beta", "A", "X", Some(2)),
        track("/music/4.mp3", "Gamma", "A", "X", Some(1)),
    ];
    db.upsert_local_tracks("/music", &tracks).unwrap();
    let titles: Vec<String> = db
        .list_tracks(0, 100)
        .unwrap()
        .into_iter()
        .map(|r| r.title)
        .collect();
    assert_eq!(titles, ["Gamma", "Beta", "Alpha", "Zed"]);

    // Пагинация.
    let page: Vec<String> = db
        .list_tracks(1, 2)
        .unwrap()
        .into_iter()
        .map(|r| r.title)
        .collect();
    assert_eq!(page, ["Beta", "Alpha"]);
}

#[test]
fn search_cyrillic_and_prefix() {
    let mut db = db_with_root();
    db.upsert_local_track(
        "/music",
        &track("/music/m.mp3", "Маяки на горизонте", "Кино", "Звезда", None),
    )
    .unwrap();
    db.upsert_local_track("/music", &track("/music/l.mp3", "Lighthouse", "Keeper", "Beacon", None))
        .unwrap();

    assert_eq!(db.search("Маяки", 10).unwrap().len(), 1);
    assert_eq!(db.search("маяк", 10).unwrap().len(), 1, "префикс без учёта регистра");
    assert_eq!(db.search("lig", 10).unwrap().len(), 1, "латинский префикс");
    assert_eq!(db.search("кино маяки", 10).unwrap().len(), 1, "несколько токенов");
    assert!(db.search("nothing-here", 10).unwrap().is_empty());
    assert!(db.search("", 10).unwrap().is_empty());
    assert!(db.search("   \"  ", 10).unwrap().is_empty());
}

#[test]
fn favorites_roundtrip() {
    let mut db = db_with_root();
    let (rid, _) = db
        .upsert_local_track("/music", &track("/music/a.mp3", "Alpha", "X", "", None))
        .unwrap();
    assert!(!db.is_favorite(rid).unwrap());
    db.set_favorite(rid, true).unwrap();
    db.set_favorite(rid, true).unwrap();
    assert!(db.is_favorite(rid).unwrap());
    assert!(db.list_tracks(0, 10).unwrap()[0].is_favorite);
    assert!(db.track_for_recording(rid).unwrap().unwrap().is_favorite);
    db.set_favorite(rid, false).unwrap();
    assert!(!db.is_favorite(rid).unwrap());
    assert!(!db.list_tracks(0, 10).unwrap()[0].is_favorite);
}

#[test]
fn history_and_settings() {
    let mut db = db_with_root();
    let (rid, _) = db
        .upsert_local_track("/music", &track("/music/a.mp3", "Alpha", "X", "", None))
        .unwrap();
    db.append_history(rid, 1_700_000_000_000, 42_000).unwrap();
    assert_eq!(db.get_setting("missing").unwrap(), None);
    db.set_setting("volume", "0.5").unwrap();
    db.set_setting("volume", "0.7").unwrap();
    assert_eq!(db.get_setting("volume").unwrap().as_deref(), Some("0.7"));
}

#[test]
fn favorites_list_newest_first() {
    let mut db = db_with_root();
    let mut ids = Vec::new();
    for (file, title) in [("a", "Alpha"), ("b", "Beta"), ("c", "Gamma")] {
        let (rid, _) = db
            .upsert_local_track("/music", &track(&format!("/music/{file}.mp3"), title, "X", "", None))
            .unwrap();
        ids.push(rid);
    }
    assert!(db.list_favorites().unwrap().is_empty());
    // Разные миллисекунды добавления: порядок определяется created_at.
    for id in [ids[0], ids[2], ids[1]] {
        db.set_favorite(id, true).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    let favs = db.list_favorites().unwrap();
    let titles: Vec<_> = favs.iter().map(|t| t.title.as_str()).collect();
    assert_eq!(titles, ["Beta", "Gamma", "Alpha"]);
    assert!(favs.iter().all(|t| t.is_favorite));

    db.set_favorite(ids[2], false).unwrap();
    let titles: Vec<_> = db.list_favorites().unwrap().into_iter().map(|t| t.title).collect();
    assert_eq!(titles, ["Beta", "Alpha"]);
}

#[test]
fn move_favorite_reorders_list() {
    let mut db = db_with_root();
    let mut ids = Vec::new();
    for (file, title) in [("a", "Alpha"), ("b", "Beta"), ("c", "Gamma")] {
        let (rid, _) = db
            .upsert_local_track("/music", &track(&format!("/music/{file}.mp3"), title, "X", "", None))
            .unwrap();
        ids.push(rid);
    }
    for id in [ids[0], ids[1], ids[2]] {
        db.set_favorite(id, true).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    // Список: Gamma, Beta, Alpha. Последний (Alpha) переносим на первое место.
    let titles = |db: &Db| -> Vec<String> {
        db.list_favorites().unwrap().into_iter().map(|t| t.title).collect()
    };
    assert_eq!(titles(&db), ["Gamma", "Beta", "Alpha"]);
    db.move_favorite(ids[0], 0).unwrap();
    assert_eq!(titles(&db), ["Alpha", "Gamma", "Beta"]);
    // Перенос в середину и назад: порядок повторяет индексы, времена остаются строго убывающими.
    db.move_favorite(ids[0], 2).unwrap();
    assert_eq!(titles(&db), ["Gamma", "Beta", "Alpha"]);
    db.move_favorite(ids[2], 1).unwrap();
    assert_eq!(titles(&db), ["Beta", "Gamma", "Alpha"]);
}

#[test]
fn add_favorites_keeps_list_order_and_skips_existing() {
    let mut db = db_with_root();
    let mut ids = Vec::new();
    for (file, title) in [("a", "Alpha"), ("b", "Beta"), ("c", "Gamma")] {
        let (rid, _) = db
            .upsert_local_track("/music", &track(&format!("/music/{file}.mp3"), title, "X", "", None))
            .unwrap();
        ids.push(rid);
    }
    db.set_favorite(ids[1], true).unwrap();
    // первая в списке — самая новая; уже избранная не считается
    assert_eq!(db.add_favorites(&[ids[2], ids[0], ids[1]]).unwrap(), 2);
    let titles: Vec<_> = db.list_favorites().unwrap().into_iter().map(|t| t.title).collect();
    assert_eq!(titles, ["Gamma", "Alpha", "Beta"]);
    assert_eq!(db.add_favorites(&ids).unwrap(), 0);
}

#[test]
fn history_newest_first_with_limit_and_clear() {
    let mut db = db_with_root();
    let (a, _) = db
        .upsert_local_track("/music", &track("/music/a.mp3", "Alpha", "X", "", None))
        .unwrap();
    let (b, _) = db
        .upsert_local_track("/music", &track("/music/b.mp3", "Beta", "X", "", None))
        .unwrap();
    db.set_favorite(a, true).unwrap();
    db.append_history(a, 1_000, 40_000).unwrap();
    db.append_history(b, 2_000, 31_000).unwrap();
    db.append_history(a, 3_000, 45_000).unwrap();

    let rows = db.list_history(10).unwrap();
    let played: Vec<_> = rows.iter().map(|r| r.played_at_ms).collect();
    assert_eq!(played, [3_000, 2_000, 1_000]);
    assert_eq!(rows[0].track.recording_id, a);
    assert_eq!(rows[0].listened_ms, 45_000);
    assert!(rows[0].track.is_favorite);
    assert_eq!(rows[1].track.title, "Beta");
    assert_eq!(db.list_history(2).unwrap().len(), 2);

    // Очистка истории не трогает избранное.
    db.clear_history().unwrap();
    assert!(db.list_history(10).unwrap().is_empty());
    assert_eq!(db.list_favorites().unwrap().len(), 1);
}

#[test]
fn history_includes_remote_recordings_with_source() {
    let mut db = db_with_root();
    let (a, _) = db
        .upsert_local_track("/music", &track("/music/a.mp3", "Alpha", "X", "", None))
        .unwrap();
    let rec = crate::remote::NewRemoteRecording {
        title: "Online".into(),
        artist: "Y".into(),
        album: String::new(),
        version_tag: String::new(),
        duration_ms: Some(200_000),
        isrc: None,
        origin: "remote:jamendo".into(),
    };
    let cand = crate::remote::NewRemoteCandidate {
        provider_key: "jamendo".into(),
        provider_name: "Jamendo".into(),
        external_id: "42".into(),
        origin: "remote:jamendo".into(),
        codec: None,
        bitrate_kbps: None,
        license_url: None,
        license_label: None,
        download_allowed: false,
        stream_allowed: true,
        external_url: None,
    };
    let p = db.promote_remote(None, Some(&rec), &[cand]).unwrap();
    db.append_history_full(a, None, 1_000, 60_000, false).unwrap();
    db.append_history_full(p.recording_id, Some(p.candidates[0]), 2_000, 60_000, false).unwrap();

    let rows = db.list_history(10).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].track.title, "Online");
    assert_eq!(rows[0].track.source.as_deref(), Some("Jamendo"));
    assert_eq!(rows[0].track.candidate_id, p.candidates[0]);
    assert_eq!(rows[1].track.source, None);
}

#[test]
fn history_completed_flag_and_single_removal() {
    let mut db = db_with_root();
    let (a, c) = db
        .upsert_local_track("/music", &track("/music/a.mp3", "Alpha", "X", "", None))
        .unwrap();
    db.append_history_full(a, Some(c), 1_000, 200_000, true).unwrap();
    db.append_history_full(a, None, 2_000, 60_000, false).unwrap();
    let rows = db.list_history(10).unwrap();
    assert_eq!(rows.iter().map(|r| r.completed).collect::<Vec<_>>(), [false, true]);

    // Убирается только одно прослушивание.
    db.remove_history_entry(a, 2_000).unwrap();
    let rows = db.list_history(10).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].played_at_ms, 1_000);
}

#[test]
fn queue_roundtrip_with_duplicates() {
    let mut db = db_with_root();
    let (r1, c1) = db
        .upsert_local_track("/music", &track("/music/a.mp3", "Alpha", "X", "", None))
        .unwrap();
    let (r2, _) = db
        .upsert_local_track("/music", &track("/music/b.mp3", "Beta", "X", "", None))
        .unwrap();

    let entries: Vec<QueueItem> = vec![
        (QueueEntryId(10), r1, Some(c1)),
        (QueueEntryId(11), r2, None),
        (QueueEntryId(12), r1, None), // дубликат записи
    ];
    db.save_queue(&entries, Some(QueueEntryId(11))).unwrap();
    let (loaded, active) = db.load_queue().unwrap();
    assert_eq!(loaded, entries);
    assert_eq!(active, Some(QueueEntryId(11)));

    // Повторное сохранение заменяет очередь целиком; без активного элемента.
    db.save_queue(&entries[1..2], None).unwrap();
    let (loaded, active) = db.load_queue().unwrap();
    assert_eq!(loaded, entries[1..2].to_vec());
    assert_eq!(active, None);

    // Временные идентификаторы не сохраняются.
    assert!(db.save_queue(&[(QueueEntryId(20), RecordingId(-1), None)], None).is_err());
    // Неудачное сохранение откатывается.
    let (loaded, _) = db.load_queue().unwrap();
    assert_eq!(loaded, entries[1..2].to_vec());
}

#[test]
fn cover_key_creates_cover_asset_row() {
    let mut db = db_with_root();
    let mut t = track("/music/a.mp3", "Alpha", "X", "", None);
    t.cover_key = Some(CoverKey("abc123".into()));
    t.accent_rgb = Some(0x00FF_8800);
    let (rid, _) = db.upsert_local_track("/music", &t).unwrap();

    let row = db.track_for_recording(rid).unwrap().unwrap();
    assert_eq!(row.cover_key, Some(CoverKey("abc123".into())));
    let n: i64 = db
        .conn
        .query_row(
            "SELECT COUNT(*) FROM cover_assets WHERE cover_key = 'abc123'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 1);
    // Повторный upsert с той же обложкой не ломает FK и не дублирует строку.
    db.upsert_local_track("/music", &t).unwrap();
}

#[test]
fn bulk_upsert_10k_in_one_batch() {
    let mut db = db_with_root();
    let tracks: Vec<ScannedTrack> = (0u32..10_000)
        .map(|i| {
            track(
                &format!("/music/{i:05}.flac"),
                &format!("Track {i}"),
                "Artist",
                "Album",
                Some(i % 20 + 1),
            )
        })
        .collect();
    let t0 = Instant::now();
    let out = db.upsert_local_tracks("/music", &tracks).unwrap();
    let elapsed = t0.elapsed();
    eprintln!("10 000 upserts in one batch: {elapsed:?}");
    assert_eq!(out.len(), 10_000);
    assert_eq!(db.count_tracks().unwrap(), 10_000);
    assert_eq!(db.list_tracks(0, 5).unwrap().len(), 5);
}

#[test]
fn replaygain_values_are_read_by_recording_id() {
    let mut db = db_with_root();
    let mut t = track("/music/a.flac", "a", "artist", "album", Some(1));
    t.replaygain_track_gain_db = Some(-6.5);
    t.replaygain_track_peak = Some(0.75);
    db.upsert_local_tracks("/music", &[t, track("/music/b.flac", "b", "artist", "album", Some(2))]).unwrap();
    let rows = db.list_tracks(0, 10).unwrap();
    let a = rows.iter().find(|r| r.title == "a").unwrap().recording_id;
    let b = rows.iter().find(|r| r.title == "b").unwrap().recording_id;

    let tags = db.replaygain_for_recording(a).unwrap().unwrap();
    assert_eq!(tags.track_gain_db, Some(-6.5));
    assert_eq!(tags.track_peak, Some(0.75));
    assert_eq!(tags.album_gain_db, None);
    assert_eq!(tags.album_peak, None);
    assert_eq!(db.replaygain_for_recording(b).unwrap().unwrap(), ReplayGainTags::default());
    assert_eq!(db.replaygain_for_recording(RecordingId(9_999)).unwrap(), None);
}

#[test]
fn migration_3_from_v2_database_keeps_data() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v2.db");
    {
        // База, созданная версией 2: миграции 1–2 и одна запись.
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(PRAGMAS).unwrap();
        for sql in &crate::schema::MIGRATIONS[..2] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", 2).unwrap();
        conn.execute(
            "INSERT INTO recordings (title, title_norm, artist_display, artist_norm, metadata_origin, created_at, updated_at)
             VALUES ('Old', 'old', 'Artist', 'artist', 'LocalFileTags', 1, 1)",
            [],
        )
        .unwrap();
    }
    let db = Db::open(&path).unwrap();
    let v: i64 = db.conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
    assert_eq!(v, SCHEMA_VERSION);
    let meta = db.recording_meta(RecordingId(1)).unwrap().unwrap();
    assert_eq!(meta.title, "Old");
    // Новые таблицы работают на перенесённой записи.
    db.lyrics_put(
        RecordingId(1),
        &LyricsRow { plain: Some("p".into()), synced: None, instrumental: false, source: "LRCLIB".into(), fetched_at_ms: 5 },
    )
    .unwrap();
    assert_eq!(db.lyrics_get(RecordingId(1)).unwrap().unwrap().plain.as_deref(), Some("p"));
}

#[test]
fn metadata_cache_round_trip_and_overwrite() {
    let db = Db::open_in_memory().unwrap();
    assert_eq!(db.cache_get("musicbrainz", "k").unwrap(), None);
    db.cache_put("musicbrainz", "k", "[]", 100).unwrap();
    assert_eq!(
        db.cache_get("musicbrainz", "k").unwrap(),
        Some(CacheEntry { body: "[]".into(), fetched_at_ms: 100 })
    );
    // Тот же ключ в другом сервисе — отдельная запись.
    assert_eq!(db.cache_get("deezer", "k").unwrap(), None);
    db.cache_put("musicbrainz", "k", "[1]", 200).unwrap();
    assert_eq!(db.cache_get("musicbrainz", "k").unwrap().unwrap().body, "[1]");
}

#[test]
fn lyrics_negative_result_and_cascade_on_delete() {
    let mut db = db_with_root();
    let (rid, _) = db.upsert_local_track("/music", &track("/music/a.flac", "A", "X", "Al", Some(1))).unwrap();
    let negative = LyricsRow { plain: None, synced: None, instrumental: false, source: "LRCLIB".into(), fetched_at_ms: 7 };
    db.lyrics_put(rid, &negative).unwrap();
    assert_eq!(db.lyrics_get(rid).unwrap(), Some(negative));
    // Удаление записи (через удаление корня) удаляет и текст.
    db.remove_root("/music").unwrap();
    assert_eq!(db.lyrics_get(rid).unwrap(), None);
}

#[test]
fn set_recording_cover_never_overwrites_and_merges_origin() {
    let mut db = db_with_root();
    let (rid, _) = db.upsert_local_track("/music", &track("/music/a.flac", "A", "X", "Al", Some(1))).unwrap();
    assert_eq!(db.metadata_origin(rid).unwrap().as_deref(), Some("LocalFileTags"));

    assert!(db.set_recording_cover(rid, &"ab".repeat(32), 0x00AA_BBCC, "CoverArtArchive").unwrap());
    let meta = db.recording_meta(rid).unwrap().unwrap();
    assert_eq!(meta.cover_key.as_deref(), Some("ab".repeat(32).as_str()));
    assert_eq!(db.metadata_origin(rid).unwrap().as_deref(), Some("tags=LocalFileTags;cover=CoverArtArchive"));
    assert_eq!(db.next_recording_without_cover(0).unwrap(), None);

    // Вторая обложка не заменяет первую.
    assert!(!db.set_recording_cover(rid, &"cd".repeat(32), 1, "DeezerPublic").unwrap());
    assert_eq!(db.recording_meta(rid).unwrap().unwrap().cover_key.as_deref(), Some("ab".repeat(32).as_str()));
    // Несуществующая запись — no-op.
    assert!(!db.set_recording_cover(RecordingId(9_999), &"ef".repeat(32), 1, "x").unwrap());
}

#[test]
fn search_cover_is_provisional_and_replaced_by_network_cover() {
    let mut db = db_with_root();
    let (rid, _) = db.upsert_local_track("/music", &track("/music/a.flac", "A", "X", "Al", Some(1))).unwrap();

    assert!(db.set_recording_cover(rid, &"ab".repeat(32), 0, crate::SEARCH_COVER_SOURCE).unwrap());
    let meta = db.recording_meta(rid).unwrap().unwrap();
    assert_eq!(meta.cover_key.as_deref(), Some("ab".repeat(32).as_str()));
    assert!(meta.cover_provisional);
    // Вторая миниатюра из поиска не заменяет первую.
    assert!(!db.set_recording_cover(rid, &"cd".repeat(32), 0, crate::SEARCH_COVER_SOURCE).unwrap());

    // Обложка из сети заменяет миниатюру и сама уже не временная.
    assert!(db.set_recording_cover(rid, &"ef".repeat(32), 7, "CoverArtArchive").unwrap());
    let meta = db.recording_meta(rid).unwrap().unwrap();
    assert_eq!(meta.cover_key.as_deref(), Some("ef".repeat(32).as_str()));
    assert!(!meta.cover_provisional);
    assert_eq!(db.metadata_origin(rid).unwrap().as_deref(), Some("tags=LocalFileTags;cover=CoverArtArchive"));
    assert!(!db.set_recording_cover(rid, &"ab".repeat(32), 0, crate::SEARCH_COVER_SOURCE).unwrap());
}

#[test]
fn rescan_keeps_downloaded_cover_and_matched_ids() {
    let mut db = db_with_root();
    let (rid, _) = db.upsert_local_track("/music", &track("/music/a.flac", "A", "X", "Al", Some(1))).unwrap();
    db.set_recording_cover(rid, &"ab".repeat(32), 1, "CoverArtArchive").unwrap();
    db.set_matched_ids(rid, Some("mbid-1"), Some("USABC1234567")).unwrap();
    // Файл переиндексирован без встроенной обложки и без тегов ISRC/MBID.
    db.upsert_local_track("/music", &track("/music/a.flac", "A", "X", "Al", Some(1))).unwrap();
    let meta = db.recording_meta(rid).unwrap().unwrap();
    assert_eq!(meta.cover_key.as_deref(), Some("ab".repeat(32).as_str()));
    assert_eq!(meta.mb_recording_id.as_deref(), Some("mbid-1"));
    assert_eq!(meta.isrc.as_deref(), Some("USABC1234567"));
}

#[test]
fn next_recording_without_cover_walks_library_in_id_order() {
    let mut db = db_with_root();
    let (a, _) = db.upsert_local_track("/music", &track("/music/a.flac", "A", "X", "Al", Some(1))).unwrap();
    let (b, _) = db.upsert_local_track("/music", &track("/music/b.flac", "B", "X", "Al", Some(2))).unwrap();
    let (c, _) = db.upsert_local_track("/music", &track("/music/c.flac", "C", "X", "Al", Some(3))).unwrap();
    db.set_recording_cover(b, &"ab".repeat(32), 1, "CoverArtArchive").unwrap();
    assert_eq!(db.next_recording_without_cover(0).unwrap(), Some(a));
    assert_eq!(db.next_recording_without_cover(a.0).unwrap(), Some(c));
    assert_eq!(db.next_recording_without_cover(c.0).unwrap(), None);
}

#[test]
fn merge_origin_formats_fields() {
    assert_eq!(merge_origin("", "cover", "X"), "cover=X");
    assert_eq!(merge_origin("LocalFileTags", "cover", "X"), "tags=LocalFileTags;cover=X");
    assert_eq!(merge_origin("tags=LocalFileTags;cover=X", "cover", "Y"), "tags=LocalFileTags;cover=Y");
    assert_eq!(merge_origin("tags=T;cover=X", "lyrics", "LRCLIB"), "tags=T;cover=X;lyrics=LRCLIB");
}

fn with_album_artist(mut t: ScannedTrack, album_artist: &str) -> ScannedTrack {
    t.album_artist = album_artist.to_string();
    t
}

#[test]
fn list_artists_groups_by_album_artist_then_artist() {
    let mut db = db_with_root();
    let tracks = [
        // Альбомный исполнитель задан: группа по нему, даже если track artist другой.
        with_album_artist(track("/music/1.mp3", "One", "Guest", "Comp", Some(1)), "Various"),
        with_album_artist(track("/music/2.mp3", "Two", "Guest", "Comp", Some(2)), "Various"),
        track("/music/3.mp3", "Three", "beta", "Solo", Some(1)),
        track("/music/4.mp3", "Four", "Alpha", "", Some(1)),
        track("/music/5.mp3", "Five", "alpha", "Disc", Some(1)),
        track("/music/6.mp3", "Six", "Неизвестный исполнитель", "", None),
    ];
    db.upsert_local_tracks("/music", &tracks).unwrap();
    let artists = db.list_artists().unwrap();
    let names: Vec<&str> = artists.iter().map(|a| a.name.as_str()).collect();
    // Регистр не сворачивается: «Alpha» и «alpha» — разные исполнители; неизвестный — последний.
    assert_eq!(names, ["Alpha", "alpha", "beta", "Various", "Неизвестный исполнитель"]);

    let by_name = |n: &str| artists.iter().find(|a| a.name == n).unwrap().clone();
    let various = by_name("Various");
    assert_eq!((various.track_count, various.album_count), (2, 1));
    assert_eq!(by_name("Alpha").track_count, 1);
    assert_eq!(by_name("Alpha").album_count, 0, "пустой альбом не считается");
    assert_eq!(by_name("alpha").album_count, 1);
    assert!(!artists.iter().any(|a| a.name == "Guest"));
}

/// Сетевая запись (как после «продвижения» из поиска) с одним кандидатом Jamendo.
fn online_recording(db: &mut Db, title: &str, artist: &str, album: &str, external: &str) -> RecordingId {
    let rec = crate::remote::NewRemoteRecording {
        title: title.into(),
        artist: artist.into(),
        album: album.into(),
        version_tag: String::new(),
        duration_ms: Some(200_000),
        isrc: None,
        origin: "remote:jamendo".into(),
    };
    let cand = crate::remote::NewRemoteCandidate {
        provider_key: "jamendo".into(),
        provider_name: "Jamendo".into(),
        external_id: external.into(),
        origin: "remote:jamendo".into(),
        codec: None,
        bitrate_kbps: None,
        license_url: None,
        license_label: None,
        download_allowed: false,
        stream_allowed: true,
        external_url: None,
    };
    db.promote_remote(None, Some(&rec), &[cand]).unwrap().recording_id
}

#[test]
fn list_artists_counts_collection_not_cached_online() {
    let mut db = db_with_root();
    db.upsert_local_tracks("/music", &[track("/music/a.mp3", "One", "Alpha", "Disc", Some(1))]).unwrap();
    // Каталог Deezer не подмешивается: у «alpha» в строке ровно то, что есть в коллекции.
    assert!(db.store_artist_online_counts("alpha", 12, Some(150)).unwrap());
    let artists = db.list_artists().unwrap();
    assert_eq!((artists[0].album_count, artists[0].track_count), (1, 1));

    // Сетевая запись только закешировала/сыграна (не в избранном и не в плейлисте): в список не попадает.
    let cached = online_recording(&mut db, "Cached", "Ghost", "Ghost LP", "1");
    db.append_history_full(cached, None, 1_000, 60_000, true).unwrap();
    // В избранном — попадает, с треками и альбомом.
    let fav = online_recording(&mut db, "Fav", "Net Band", "Net LP", "2");
    db.set_favorite(fav, true).unwrap();
    // В плейлисте — тоже попадает.
    let pl = db.create_playlist("Mix", PlaylistKind::Manual, None).unwrap();
    let net = online_recording(&mut db, "Plist", "Net Band", "Net LP 2", "3");
    db.add_playlist_items(pl, &[NewPlaylistItem { recording_id: net, preferred_candidate_id: None, source_key: None, raw_import_ref: None }])
        .unwrap();

    let artists = db.list_artists().unwrap();
    let names: Vec<&str> = artists.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["Alpha", "Net Band"]);
    let net_band = artists.iter().find(|a| a.name == "Net Band").unwrap();
    assert_eq!((net_band.track_count, net_band.album_count), (2, 2));
    assert!(!artists.iter().any(|a| a.name == "Ghost"));
}

#[test]
fn artist_detail_includes_online_tracks_only_from_collection() {
    let mut db = db_with_root();
    let fav = online_recording(&mut db, "Fav", "Net Band", "Net LP", "2");
    db.set_favorite(fav, true).unwrap();
    online_recording(&mut db, "Cached", "Net Band", "Net LP", "9");
    let page = db.artist_detail("Net Band").unwrap();
    assert_eq!(page.tracks.len(), 1, "закешированный трек того же исполнителя не попадает");
    assert_eq!(page.tracks[0].title, "Fav");
    assert_eq!(page.tracks[0].source.as_deref(), Some("Jamendo"));
    assert!(page.tracks[0].is_favorite);
    assert_eq!(page.albums.len(), 1);
    assert_eq!(page.albums[0].title, "Net LP");
}

#[test]
fn store_artist_online_counts_reports_changes() {
    let db = Db::open_in_memory().unwrap();
    assert!(db.store_artist_online_counts("Daft Punk", 4, Some(40)).unwrap());
    assert!(!db.store_artist_online_counts("daft punk", 4, Some(40)).unwrap(), "то же значение — не изменение");
    assert!(!db.store_artist_online_counts("Daft Punk", 4, None).unwrap(), "без числа треков прежнее сохраняется");
    assert!(db.store_artist_online_counts("Daft Punk", 5, Some(40)).unwrap());
    assert_eq!(db.artist_online_counts().unwrap().get("daft punk"), Some(&(5, 40)));
}

#[test]
fn list_artists_cover_is_from_most_recent_track_with_cover() {
    let mut db = db_with_root();
    let mut old = track("/music/a.mp3", "Old", "Artist", "A", Some(1));
    old.cover_key = Some(CoverKey("old_cover".into()));
    let mut new = track("/music/b.mp3", "New", "Artist", "B", Some(1));
    new.cover_key = Some(CoverKey("new_cover".into()));
    let no_cover = track("/music/c.mp3", "Plain", "Artist", "C", Some(1));
    db.upsert_local_tracks("/music", &[old, new]).unwrap();
    db.upsert_local_tracks("/music", &[no_cover]).unwrap();
    let artists = db.list_artists().unwrap();
    assert_eq!(artists.len(), 1);
    assert_eq!(artists[0].cover_key, Some(CoverKey("new_cover".into())));
    assert_eq!(artists[0].track_count, 3);
    assert_eq!(artists[0].album_count, 3);
}

#[test]
fn artist_detail_returns_albums_and_tracks_in_album_disc_track_order() {
    let mut db = db_with_root();
    let mut t_b2 = track("/music/b2.mp3", "B two", "Band", "Bravo", Some(2));
    t_b2.disc_no = Some(1);
    let mut t_b1 = track("/music/b1.mp3", "B one", "Band", "Bravo", Some(1));
    t_b1.disc_no = Some(1);
    let mut t_a = track("/music/a.mp3", "A", "Band", "Alpha", Some(1));
    t_a.disc_no = Some(2);
    let mut t_a0 = track("/music/a0.mp3", "A0", "Band", "Alpha", Some(1));
    t_a0.disc_no = Some(1);
    let other = track("/music/x.mp3", "X", "Other", "Alpha", Some(1));
    db.upsert_local_tracks("/music", &[t_b2, t_b1, t_a, t_a0, other]).unwrap();

    let page = db.artist_detail("Band").unwrap();
    let titles: Vec<&str> = page.tracks.iter().map(|t| t.title.as_str()).collect();
    assert_eq!(titles, ["A0", "A", "B one", "B two"]);
    let albums: Vec<(&str, u32)> = page.albums.iter().map(|a| (a.title.as_str(), a.track_count)).collect();
    assert_eq!(albums, [("Alpha", 2), ("Bravo", 2)]);
    assert_eq!(page.albums[0].duration_ms, 360_000);

    assert!(db.artist_detail("Nobody").unwrap().tracks.is_empty());
}

#[test]
fn artist_detail_uses_album_artist_group_and_skips_unknown_album() {
    let mut db = db_with_root();
    let compilation = with_album_artist(track("/music/c.mp3", "Track", "Guest", "", Some(1)), "Various");
    db.upsert_local_tracks("/music", &[compilation]).unwrap();
    let page = db.artist_detail("Various").unwrap();
    assert_eq!(page.tracks.len(), 1);
    // Пустое название альбома попадает в альбом с пустым названием (UI подписывает «Без альбома»).
    assert_eq!(page.albums.len(), 1);
    assert_eq!(page.albums[0].title, "");
    assert!(db.artist_detail("Guest").unwrap().tracks.is_empty());
}

// ---------------------------------------------------------------- 1.4

#[test]
fn rating_and_extra_columns_in_rows() {
    let mut db = db_with_root();
    let (rec, _) = db.upsert_local_track("/music", &track("/music/a.flac", "A", "X", "Al", Some(1))).unwrap();
    db.set_rating(rec, 4).unwrap();
    db.append_history(rec, 1_000, 40_000).unwrap();
    db.append_history(rec, 2_000, 40_000).unwrap();
    let row = &db.list_tracks(0, 10).unwrap()[0];
    assert_eq!(row.rating, 4);
    assert_eq!(row.track_no, Some(1));
    assert_eq!(row.plays, 2);
    assert!(row.added_at_ms > 0);
    db.set_favorite(rec, true).unwrap();
    assert_eq!(db.list_favorites().unwrap()[0].rating, 4);
    db.set_rating(rec, 9).unwrap();
    assert_eq!(db.all_ratings().unwrap(), vec![(rec, 5)]);
}

#[test]
fn opened_files_stay_outside_library_until_folder_added() {
    let mut db = Db::open_in_memory().unwrap();
    let t = track("/ext/song.mp3", "Song", "X", "", None);
    let (rec, cand) = db.upsert_opened_file(&t).unwrap();
    assert_eq!(db.count_tracks().unwrap(), 0);
    assert!(db.list_roots().unwrap().is_empty());
    assert_eq!(db.local_path_for_candidate(cand).unwrap().as_deref(), Some("/ext/song.mp3"));
    // Повторное открытие — та же запись.
    assert_eq!(db.upsert_opened_file(&t).unwrap().0, rec);
    // Папку добавили в фонотеку: файл становится её треком.
    db.add_root("/ext").unwrap();
    let (rec2, _) = db.upsert_local_track("/ext", &t).unwrap();
    assert_eq!(rec2, rec);
    assert_eq!(db.count_tracks().unwrap(), 1);
}

#[test]
fn duplicates_and_forget() {
    let mut db = db_with_root();
    db.upsert_local_track("/music", &track("/music/a1.mp3", "Song", "X", "A", None)).unwrap();
    db.upsert_local_track("/music", &track("/music/a2.flac", "song", "x", "B", None)).unwrap();
    db.upsert_local_track("/music", &track("/music/other.mp3", "Other", "X", "A", None)).unwrap();
    let d = db.duplicate_candidates().unwrap();
    assert_eq!(d.len(), 2);
    assert!(d.iter().all(|f| f.title_norm == "song"));
    assert!(db.forget_local_file("/music/a1.mp3").unwrap());
    assert!(db.duplicate_candidates().unwrap().is_empty());
    assert_eq!(db.count_tracks().unwrap(), 2);
}

#[test]
fn backup_track_ref_roundtrip() {
    let mut db = db_with_root();
    let (rec, _) = db.upsert_local_track("/music", &track("/music/a.mp3", "Song", "X", "A", None)).unwrap();
    let r = db.track_ref(rec).unwrap().unwrap();
    assert_eq!(r.path.as_deref(), Some("/music/a.mp3"));
    assert_eq!(db.resolve_track_ref(&r).unwrap(), rec);
    // Другой путь (другой компьютер): находится по названию и исполнителю.
    let moved = TrackRef { path: Some("D:/x/a.mp3".into()), ..r.clone() };
    assert_eq!(db.resolve_track_ref(&moved).unwrap(), rec);
    // Неизвестный трек без копии — запись «только метаданные», не в фонотеке.
    let unknown = TrackRef { title: "Nope".into(), artist: "Y".into(), ..TrackRef::default() };
    let n = db.resolve_track_ref(&unknown).unwrap();
    assert_ne!(n, rec);
    assert_eq!(db.count_tracks().unwrap(), 1);
}

#[test]
fn resume_position_roundtrip() {
    let mut db = db_with_root();
    let (rec, _) = db.upsert_local_track("/music", &track("/music/r.flac", "R", "X", "Al", Some(1))).unwrap();
    assert_eq!(db.resume_position(rec).unwrap(), None);
    db.set_resume_position(rec, 61_000).unwrap();
    assert_eq!(db.resume_position(rec).unwrap(), Some(61_000));
    db.set_resume_position(rec, 95_500).unwrap();
    assert_eq!(db.resume_position(rec).unwrap(), Some(95_500));
    db.clear_resume_position(rec).unwrap();
    assert_eq!(db.resume_position(rec).unwrap(), None);
    // временные записи не сохраняются
    db.set_resume_position(RecordingId(-5), 10_000).unwrap();
    assert_eq!(db.resume_position(RecordingId(-5)).unwrap(), None);
}

#[test]
fn embedded_cover_on_rescan_drops_search_cover_marker() {
    let mut db = db_with_root();
    let (rid, _) = db.upsert_local_track("/music", &track("/music/a.flac", "A", "X", "Al", Some(1))).unwrap();
    assert!(db.set_recording_cover(rid, &"ab".repeat(32), 0, crate::SEARCH_COVER_SOURCE).unwrap());

    // Пересканирование: в файле появилась встроенная обложка — она заменяет поисковую.
    let mut t = track("/music/a.flac", "A", "X", "Al", Some(1));
    t.cover_key = Some(CoverKey("cd".repeat(32)));
    db.upsert_local_track("/music", &t).unwrap();
    let origin = db.metadata_origin(rid).unwrap().unwrap();
    assert!(!origin.contains("cover="), "маркер поисковой обложки снят: {origin}");
    assert_eq!(db.recording_meta(rid).unwrap().unwrap().cover_key.as_deref(), Some("cd".repeat(32).as_str()));

    // Сетевая обложка не перетирает обложку из файла.
    assert!(!db.set_recording_cover(rid, &"ef".repeat(32), 0, "CoverArtArchive").unwrap());
    assert_eq!(db.recording_meta(rid).unwrap().unwrap().cover_key.as_deref(), Some("cd".repeat(32).as_str()));
}

#[test]
fn root_paths_match_ignoring_case_and_separators() {
    let mut db = Db::open_in_memory().unwrap();
    db.add_root("C:\\Music").unwrap();
    // Та же папка, записанная иначе: второго корня быть не должно.
    db.add_root("c:/music/").unwrap();
    assert_eq!(db.list_roots().unwrap(), vec!["C:\\Music".to_string()]);
    db.upsert_local_track("C:\\Music", &track("C:\\Music\\a.mp3", "A", "X", "", None)).unwrap();
    assert_eq!(db.known_local_files("c:/music/").unwrap().len(), 1);
    db.remove_root("c:/MUSIC").unwrap();
    assert!(db.list_roots().unwrap().is_empty());
    assert_eq!(db.count_tracks().unwrap(), 0);
}

#[test]
fn opened_file_is_local_not_network_source() {
    let mut db = Db::open_in_memory().unwrap();
    let t = track("/ext/song.mp3", "Song", "X", "", None);
    let (rec, _) = db.upsert_opened_file(&t).unwrap();
    db.set_favorite(rec, true).unwrap();
    assert_eq!(db.list_favorites().unwrap()[0].source, None);
    let p = db.create_playlist("Mix", PlaylistKind::Manual, None).unwrap();
    db.add_playlist_items(
        p,
        &[NewPlaylistItem { recording_id: rec, preferred_candidate_id: None, source_key: None, raw_import_ref: None }],
    )
    .unwrap();
    let rows = db.playlist_tracks(p).unwrap();
    assert_eq!(rows[0].badge, core_model::AvailabilityBadge::LocalReady);
    assert_eq!(rows[0].source, None);
}

// ---------------------------------------------------------------- пакетные выборки

#[test]
fn batch_lookups_match_single_row_lookups() {
    let mut db = db_with_root();
    let (a, _) = db.upsert_local_track("/music", &track("/music/a.flac", "A", "X", "Al", Some(1))).unwrap();
    let (b, _) = db.upsert_local_track("/music", &track("/music/b.flac", "B", "Y", "Al", Some(2))).unwrap();
    db.append_history(a, 1_000, 40_000).unwrap();
    db.append_history(a, 2_000, 40_000).unwrap();
    db.set_favorite(b, true).unwrap();
    // Запись без локального файла и несуществующий id: в пакетных результатах их быть не должно.
    let ghost = RecordingId(999_999);

    // Больше одной пачки (ID_CHUNK = 500), чтобы проверить разбиение на чанки.
    let mut ids: Vec<RecordingId> = (1_000_000..1_000_700).map(RecordingId).collect();
    ids.extend([a, b, ghost]);

    let tracks = db.tracks_for_recordings(&ids).unwrap();
    let metas = db.recording_metas(&ids).unwrap();
    assert_eq!(tracks.len(), 2);
    assert_eq!(metas.len(), 2);
    for id in [a, b, ghost] {
        // LibraryTrackRow не имеет PartialEq: сравниваем полное Debug-представление.
        let single_track = db.track_for_recording(id).unwrap();
        assert_eq!(format!("{:?}", tracks.get(&id)), format!("{single_track:?}"), "track {id:?}");
        assert_eq!(metas.get(&id).cloned(), db.recording_meta(id).unwrap(), "meta {id:?}");
    }
    assert_eq!(tracks[&a].plays, 2);
    assert_eq!(tracks[&b].plays, 0);
    assert!(tracks[&b].is_favorite);

    assert!(db.tracks_for_recordings(&[]).unwrap().is_empty());
    assert!(db.recording_metas(&[]).unwrap().is_empty());
}

#[test]
fn favorites_and_tracks_report_plays_from_one_aggregate() {
    let mut db = db_with_root();
    let (a, _) = db.upsert_local_track("/music", &track("/music/a.flac", "A", "X", "Al", Some(1))).unwrap();
    let (b, _) = db.upsert_local_track("/music", &track("/music/b.flac", "B", "X", "Al", Some(2))).unwrap();
    db.append_history(a, 1_000, 40_000).unwrap();
    db.append_history(a, 2_000, 40_000).unwrap();
    db.append_history(a, 3_000, 40_000).unwrap();
    db.set_favorite(a, true).unwrap();
    db.set_favorite(b, true).unwrap();
    let favs = db.list_favorites().unwrap();
    let plays_of = |id: RecordingId| favs.iter().find(|t| t.recording_id == id).unwrap().plays;
    assert_eq!(plays_of(a), 3);
    assert_eq!(plays_of(b), 0);
    let all = db.list_tracks(0, 10).unwrap();
    assert_eq!(all.iter().find(|t| t.recording_id == a).unwrap().plays, 3);
}
