//! Синхронизация коллекции (ADR 0003): выгрузка изменений и применение строк с сервера.

use super::*;
use core_model::{PlaylistKind, ScannedTrack};

fn db_with_root() -> Db {
    let db = Db::open_in_memory().unwrap();
    db.add_root("/music").unwrap();
    db
}

fn local(db: &mut Db, path: &str, title: &str) -> RecordingId {
    let t = ScannedTrack {
        path: path.to_string(),
        size_bytes: 1000,
        mtime_ms: 1_700_000_000_000,
        title: title.to_string(),
        artist: "Artist".to_string(),
        album: "Album".to_string(),
        duration_ms: Some(180_000),
        ..Default::default()
    };
    db.upsert_local_track("/music", &t).unwrap().0
}

fn track(title: &str) -> TrackRef {
    TrackRef { title: title.into(), artist: "Artist".into(), album: "Album".into(), duration_ms: Some(180_000), ..TrackRef::default() }
}

fn uid_of(db: &Db, id: RecordingId) -> String {
    db.conn.query_row("SELECT uid FROM recordings WHERE id = ?1", [id.0], |r| r.get(0)).unwrap()
}

#[test]
fn export_lists_changes_since_mark_without_paths() {
    let mut db = db_with_root();
    let rec = local(&mut db, "/music/a.mp3", "Song A");
    let p = db.create_playlist("Mix", PlaylistKind::Manual, None).unwrap();
    db.add_playlist_items(p, &[NewPlaylistItem { recording_id: rec, preferred_candidate_id: None, source_key: None, raw_import_ref: None }])
        .unwrap();
    db.set_favorite(rec, true).unwrap();
    db.append_history_full(rec, None, 5_000, 120_000, true).unwrap();

    let pls = db.sync_playlists_since(0).unwrap();
    assert_eq!(pls.len(), 1);
    assert_eq!(pls[0].name, "Mix");
    assert!(!pls[0].imported);
    let items = db.sync_items_since(0).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].playlist_uid, pls[0].uid);
    assert_eq!(items[0].recording_uid, uid_of(&db, rec));
    assert_eq!(db.sync_favorites_since(0).unwrap().len(), 1);
    assert_eq!(db.sync_history_since(0, 100).unwrap()[0].played_at, 5_000);
    assert!(db.sync_history_since(5_000, 100).unwrap().is_empty());
    assert_eq!(db.sync_recordings_changed_since(0).unwrap(), vec![rec]);

    let r = db.sync_recording(rec).unwrap().unwrap();
    assert_eq!(r.track.title, "Song A");
    assert_eq!(r.track.path, None, "путь файла не уходит на сервер");

    // После отметки ничего нового нет.
    let mark = pls[0].updated_at.max(items[0].updated_at);
    assert!(db.sync_playlists_since(mark).unwrap().is_empty());
    assert!(db.sync_items_since(mark).unwrap().is_empty());

    db.set_favorite(rec, false).unwrap();
    let tombs = db.sync_tombstones_since(0).unwrap();
    assert!(tombs.iter().any(|t| t.table == "favorites"));
}

#[test]
fn unknown_recording_is_created_with_server_uid_and_found_again() {
    let mut db = Db::open_in_memory().unwrap();
    let id = db.sync_apply_recording("remote-uid-1", &track("Far Away"), 4, 1_000).unwrap();
    assert_eq!(uid_of(&db, id), "remote-uid-1");
    assert_eq!(db.metadata_origin(id).unwrap().as_deref(), Some("import:sync"));
    assert_eq!(db.sync_find_recording("remote-uid-1").unwrap(), Some(id));
    // Повтор не создаёт дубль.
    assert_eq!(db.sync_apply_recording("remote-uid-1", &track("Far Away"), 4, 1_000).unwrap(), id);
}

#[test]
fn recording_matching_own_library_gets_an_alias() {
    let mut db = db_with_root();
    let own = local(&mut db, "/music/b.mp3", "Song B");
    let id = db.sync_apply_recording("their-uid", &track("Song B"), 0, 1_000).unwrap();
    assert_eq!(id, own);
    assert_ne!(uid_of(&db, own), "their-uid", "свой uid не меняется");
    assert_eq!(db.sync_find_recording("their-uid").unwrap(), Some(own));
}

#[test]
fn playlist_and_items_apply_with_last_writer_wins() {
    let mut db = Db::open_in_memory().unwrap();
    let rec = db.sync_apply_recording("r1", &track("One"), 0, 1).unwrap();

    assert_eq!(db.sync_apply_item("i1", "p1", Some(rec), 0, 10, 10, false).unwrap(), ApplyOutcome::NeedPlaylist);
    assert_eq!(db.sync_apply_playlist("p1", "Road", false, 100, false).unwrap(), ApplyOutcome::Changed);
    assert_eq!(db.sync_apply_item("i1", "p1", None, 0, 10, 10, false).unwrap(), ApplyOutcome::NeedRecording);
    assert_eq!(db.sync_apply_item("i1", "p1", Some(rec), 0, 10, 10, false).unwrap(), ApplyOutcome::Changed);

    // Старое не затирает новое, новое переименовывает.
    assert_eq!(db.sync_apply_playlist("p1", "Old name", false, 50, false).unwrap(), ApplyOutcome::Skipped);
    assert_eq!(db.sync_apply_playlist("p1", "Road trip", false, 200, false).unwrap(), ApplyOutcome::Changed);
    let pl = db.list_playlists().unwrap();
    assert_eq!(pl.len(), 1);
    assert_eq!(pl[0].name, "Road trip");
    assert_eq!(db.playlist_tracks(pl[0].id).unwrap().len(), 1);

    // Применённое не уходит обратно как своё новое изменение (время то же, что пришло).
    assert!(db.sync_playlists_since(200).unwrap().is_empty());
    assert!(db.sync_items_since(10).unwrap().is_empty());

    // Удаление строки и плейлиста.
    assert_eq!(db.sync_apply_item("i1", "p1", Some(rec), 0, 10, 300, true).unwrap(), ApplyOutcome::Changed);
    assert!(db.playlist_tracks(pl[0].id).unwrap().is_empty());
    assert_eq!(db.sync_tombstones_since(299).unwrap()[0].deleted_at, 300, "метка получила время сервера");
    assert_eq!(db.sync_apply_playlist("p1", "", false, 400, true).unwrap(), ApplyOutcome::Changed);
    assert!(db.list_playlists().unwrap().is_empty());
    // Удалённый здесь позже не воскресает от старой версии.
    assert_eq!(db.sync_apply_playlist("p1", "Road trip", false, 350, false).unwrap(), ApplyOutcome::Skipped);
}

#[test]
fn favorites_converge_when_added_on_two_devices() {
    let mut db = Db::open_in_memory().unwrap();
    let rec = db.sync_apply_recording("r1", &track("Fav"), 0, 1).unwrap();
    db.set_favorite(rec, true).unwrap();
    let mine: String = db.conn.query_row("SELECT uid FROM favorites", [], |r| r.get(0)).unwrap();

    // Чужой uid больше своего: остаётся свой.
    let bigger = format!("{mine}z");
    assert_eq!(db.sync_apply_favorite(&bigger, Some(rec), 5, 5, false).unwrap(), ApplyOutcome::Skipped);
    // Чужой uid меньше: берём его, свой помечаем удалённым.
    assert_eq!(db.sync_apply_favorite("0", Some(rec), 5, 5, false).unwrap(), ApplyOutcome::Changed);
    let now: String = db.conn.query_row("SELECT uid FROM favorites", [], |r| r.get(0)).unwrap();
    assert_eq!(now, "0");
    assert!(db.sync_tombstones_since(0).unwrap().iter().any(|t| t.uid == mine));

    assert_eq!(db.sync_apply_favorite("0", Some(rec), 5, 9, true).unwrap(), ApplyOutcome::Changed);
    assert!(!db.is_favorite(rec).unwrap());
}

#[test]
fn history_is_added_once_and_deleted_by_uid() {
    let mut db = Db::open_in_memory().unwrap();
    let rec = db.sync_apply_recording("r1", &track("H"), 0, 1).unwrap();
    assert_eq!(db.sync_apply_history("h1", Some(rec), 1_000, 60_000, true, false).unwrap(), ApplyOutcome::Changed);
    assert_eq!(db.sync_apply_history("h1", Some(rec), 1_000, 60_000, true, false).unwrap(), ApplyOutcome::Skipped);
    // То же прослушивание под другим uid (восстановлено из копии) не дублируется.
    assert_eq!(db.sync_apply_history("h2", Some(rec), 1_000, 60_000, true, false).unwrap(), ApplyOutcome::Skipped);
    assert_eq!(db.sync_apply_history("h1", None, 1_000, 0, false, true).unwrap(), ApplyOutcome::Changed);
    assert!(db.history_dump().unwrap().is_empty());
    // Удалённое здесь не возвращается.
    assert_eq!(db.sync_apply_history("h1", Some(rec), 1_000, 60_000, true, false).unwrap(), ApplyOutcome::Skipped);
}

#[test]
fn rescan_keeps_tracks_that_favorites_and_history_point_to() {
    let mut db = db_with_root();
    let fav = local(&mut db, "/music/f.mp3", "Fav");
    let gone = local(&mut db, "/music/g.mp3", "Gone");
    db.set_favorite(fav, true).unwrap();
    // Папка просканирована заново, обоих файлов больше нет.
    db.remove_local_files_not_in("/music", &std::collections::HashSet::new()).unwrap();
    assert!(db.is_favorite(fav).unwrap(), "избранное не теряется вместе с файлом");
    assert_eq!(db.metadata_origin(gone).unwrap(), None, "запись без ссылок удалена");
}

#[test]
fn every_synced_setting_is_tracked_by_the_trigger() {
    let db = Db::open_in_memory().unwrap();
    let family: Vec<String> = crate::SYNCED_PREFIXES.iter().map(|p| format!("{p}0")).collect();
    let keys: Vec<&str> = crate::SYNCED_SETTINGS.iter().copied().chain(family.iter().map(String::as_str)).collect();
    for key in &keys {
        db.set_setting(key, "v1").unwrap();
    }
    db.set_setting("wave.queue", "[]").unwrap();
    db.set_setting("playback.volume", "0.5").unwrap();
    // Повторная запись существующей настройки (обычное сохранение в программе) тоже проходит.
    for key in &keys {
        db.set_setting(key, "v2").unwrap();
    }
    let changed = db.sync_settings_since(0).unwrap();
    assert_eq!(changed.len(), keys.len(), "у каждой настройки из списка есть триггер");
    assert!(changed.iter().all(|s| s.key != "playback.volume"), "громкость не синхронизируется");
}

#[test]
fn settings_apply_last_writer_wins_without_echo() {
    let mut db = Db::open_in_memory().unwrap();
    db.set_setting("ui.theme", "dark").unwrap();
    let mine = db.sync_settings_since(0).unwrap()[0].updated_at;
    // Старое не затирает своё, новое — затирает; время остаётся пришедшим.
    assert_eq!(db.sync_apply_setting("ui.theme", "light", mine - 1).unwrap(), ApplyOutcome::Skipped);
    assert_eq!(db.sync_apply_setting("ui.theme", "light", mine + 10).unwrap(), ApplyOutcome::Changed);
    assert_eq!(db.get_setting("ui.theme").unwrap().as_deref(), Some("light"));
    assert!(db.sync_settings_since(mine + 10).unwrap().is_empty(), "применённое не уходит обратно");
    // Чужие ключи с сервера не принимаются.
    assert_eq!(db.sync_apply_setting("account.email", "x", i64::MAX).unwrap(), ApplyOutcome::Skipped);
    assert_eq!(db.get_setting("account.email").unwrap(), None);
}

#[test]
fn saved_releases_apply_with_deletion_winning_ties() {
    let db = Db::open_in_memory().unwrap();
    assert_eq!(db.sync_apply_saved_release("deezer:1", "{}", true, 5).unwrap(), ApplyOutcome::Skipped);
    assert_eq!(db.sync_apply_saved_release("deezer:1", "{}", false, 5).unwrap(), ApplyOutcome::Changed);
    assert_eq!(db.sync_apply_saved_release("deezer:1", "{}", false, 5).unwrap(), ApplyOutcome::Skipped);
    assert_eq!(db.sync_apply_saved_release("deezer:1", "{}", true, 5).unwrap(), ApplyOutcome::Changed);
    assert_eq!(db.sync_apply_saved_release("deezer:1", "{}", false, 4).unwrap(), ApplyOutcome::Skipped);
    assert!(db.sync_saved_releases_since(4).unwrap()[0].deleted);
}

#[test]
fn copy_search_picks_playlist_items_whose_local_file_is_gone() {
    let mut db = db_with_root();
    let gone = local(&mut db, "/music/gone.mp3", "Gone");
    let unused = local(&mut db, "/music/unused.mp3", "Unused");
    let kept = local(&mut db, "/music/kept.mp3", "Kept");
    let csv = db.insert_placeholder_recording("Csv", "Artist", "", None, None, core_model::PlaylistImportFormat::Csv).unwrap();
    let p = db.create_playlist("Mix", PlaylistKind::Imported, Some(core_model::PlaylistImportFormat::Csv)).unwrap();
    let item = |rec, key: Option<&str>| NewPlaylistItem {
        recording_id: rec,
        preferred_candidate_id: None,
        source_key: key.map(str::to_owned),
        raw_import_ref: None,
    };
    db.add_playlist_items(p, &[item(gone, None), item(kept, None), item(csv, Some("k"))]).unwrap();
    for rec in [gone, unused] {
        db.conn.execute("DELETE FROM local_files WHERE candidate_id IN (SELECT id FROM audio_candidates WHERE recording_id = ?1)", [rec.0]).unwrap();
        db.conn.execute("DELETE FROM audio_candidates WHERE recording_id = ?1", [rec.0]).unwrap();
    }
    assert_eq!(db.sync_recordings_needing_copy(1_000, 100, 10).unwrap(), vec![gone]);

    // копия нашлась у другой записи: строка переходит на неё
    let candidate = db.playlist_tracks(p).unwrap()[1].candidate_id.unwrap();
    assert_eq!(db.relink_playlist_items(gone, kept, candidate).unwrap(), 1);
    assert_eq!(db.playlist_tracks(p).unwrap()[0].candidate_id, Some(candidate));
    assert!(db.sync_recordings_needing_copy(1_000, 100, 10).unwrap().is_empty());
}

#[test]
fn copy_search_picks_synced_placeholders_once_per_period() {
    let mut db = Db::open_in_memory().unwrap();
    let rec = db.sync_apply_recording("r1", &track("Lonely"), 0, 1).unwrap();
    assert_eq!(db.sync_recordings_needing_copy(1_000, 100, 10).unwrap(), vec![rec]);
    db.sync_mark_copy_tried(rec, 1_000).unwrap();
    assert!(db.sync_recordings_needing_copy(1_050, 100, 10).unwrap().is_empty());
    assert_eq!(db.sync_recordings_needing_copy(1_200, 100, 10).unwrap(), vec![rec]);
}

#[test]
fn rating_from_other_device_applies_through_alias() {
    let mut db = db_with_root();
    let own = local(&mut db, "/music/c.mp3", "Song C");
    // Первая привязка через алиас: оценка с сервера новее локальной версии.
    let far_future = 4_000_000_000_000_i64;
    let id = db.sync_apply_recording("their-uid", &track("Song C"), 4, far_future).unwrap();
    assert_eq!(id, own);
    let rating: i64 = db.conn.query_row("SELECT rating FROM recordings WHERE id = ?1", [own.0], |r| r.get(0)).unwrap();
    assert_eq!(rating, 4, "оценка применяется в ветке создания алиаса");

    // Повторная версия через найденный алиас (uid другой) тоже применяется.
    db.sync_apply_recording("their-uid", &track("Song C"), 2, far_future + 1).unwrap();
    let rating: i64 = db.conn.query_row("SELECT rating FROM recordings WHERE id = ?1", [own.0], |r| r.get(0)).unwrap();
    assert_eq!(rating, 2, "оценка переносится через алиас, свой uid не меняется");
    assert_ne!(uid_of(&db, own), "their-uid");

    // Более старая версия не перетирает.
    db.sync_apply_recording("their-uid", &track("Song C"), 5, far_future - 1).unwrap();
    let rating: i64 = db.conn.query_row("SELECT rating FROM recordings WHERE id = ?1", [own.0], |r| r.get(0)).unwrap();
    assert_eq!(rating, 2);
}

#[test]
fn favorite_removed_here_does_not_return_with_smaller_uid() {
    let mut db = Db::open_in_memory().unwrap();
    let rec = db.sync_apply_recording("r1", &track("Fav"), 0, 1).unwrap();
    db.set_favorite(rec, true).unwrap();
    let mine: String = db.conn.query_row("SELECT uid FROM favorites", [], |r| r.get(0)).unwrap();
    // Меньший uid удалили здесь позже, чем он изменён: при слиянии он не должен вернуться.
    db.conn
        .execute("INSERT INTO sync_tombstones (table_name, uid, deleted_at) VALUES ('favorites', '0', 1000)", [])
        .unwrap();
    assert_eq!(db.sync_apply_favorite("0", Some(rec), 5, 5, false).unwrap(), ApplyOutcome::Skipped);
    let now: String = db.conn.query_row("SELECT uid FROM favorites", [], |r| r.get(0)).unwrap();
    assert_eq!(now, mine);
}

/// Избранное с телефона: копия известна только по провайдеру и id — её можно слушать, название источника обычное.
#[test]
fn network_track_from_phone_is_playable() {
    let mut db = Db::open_in_memory().unwrap();
    let mut add = |uid: &str, provider: &str, external: &str| {
        let mut t = track(uid);
        t.provider = Some(provider.into());
        t.external_id = Some(external.into());
        let id = db.sync_apply_recording(uid, &t, 0, 1_000).unwrap();
        db.candidate_rows_for_recording(id).unwrap().remove(0)
    };
    let yt = add("u1", "adapter:zerodb-ytdlp/youtube", "abcdefghijk");
    assert_eq!((yt.provider_name.as_str(), yt.stream_allowed, yt.download_allowed), ("YouTube", true, true));
    assert_eq!(yt.external_url.as_deref(), Some("https://www.youtube.com/watch?v=abcdefghijk"));
    let sc = add("u2", "adapter:zerodb-ytdlp/soundcloud", "https://soundcloud.com/a/t");
    assert_eq!((sc.provider_name.as_str(), sc.stream_allowed, sc.download_allowed), ("SoundCloud", true, false));
    assert_eq!(sc.external_url.as_deref(), Some("https://soundcloud.com/a/t"));
}

/// Миграция 14 чинит уже записанные копии и не трогает обычные; итог тот же, что у новой записи.
#[test]
fn migration_14_repairs_tracks_from_phone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v13.db");
    let ids = [
        ("adapter:zerodb-ytdlp/youtube", "abcdefghijk"),
        ("adapter:zerodb-ytdlp/ytmusic", "abcdefghijk"),
        ("adapter:zerodb-ytdlp/soundcloud", "https://soundcloud.com/a/t"),
        ("adapter:zerodb-ytdlp/deezer", "42"),
        ("audius", "x1"),
        ("internet_archive", "item/a.mp3"),
        ("jamendo", "7"),
        ("opensubsonic:home", "t1"),
    ];
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(PRAGMAS).unwrap();
        for sql in &crate::schema::MIGRATIONS[..13] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", 13).unwrap();
        conn.execute(
            "INSERT INTO recordings (title, title_norm, artist_display, artist_norm, metadata_origin, created_at, updated_at)
             VALUES ('Old', 'old', 'Artist', 'artist', 'ExternalAdapter', 1, 1)",
            [],
        )
        .unwrap();
        let add = "INSERT INTO audio_candidates (recording_id, provider_id, provider_display_name, external_id, metadata_origin, download_allowed)
                   VALUES (1, ?1, ?1, ?2, ?3, 1)";
        for (provider, external) in ids {
            conn.execute(add, [provider, external, "ExternalAdapter"]).unwrap();
        }
        conn.execute(add, ["audius", "denied", "remote:audius"]).unwrap();
    }
    let db = Db::open(&path).unwrap();
    let rows = db.candidate_rows_for_recording(RecordingId(1)).unwrap();
    assert_eq!(rows.len(), ids.len() + 1);
    for (row, (provider, external)) in rows.iter().zip(ids) {
        let (name, download) = crate::remote::provider_defaults(provider);
        assert!(row.stream_allowed, "{provider}");
        assert_eq!((row.provider_name.as_str(), row.download_allowed), (name, download), "{provider}");
        assert_eq!(row.external_url, crate::remote::track_page(provider, external), "{provider}");
    }
    assert!(!rows[ids.len()].stream_allowed, "запрет источника остаётся");
}
