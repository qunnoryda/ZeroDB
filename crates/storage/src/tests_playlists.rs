use super::*;
use core_model::{AvailabilityBadge, MatchMethod, MatchStatus, PlaylistId, PlaylistImportFormat, PlaylistItemId, PlaylistKind};

fn db_with_root() -> Db {
    let db = Db::open_in_memory().unwrap();
    db.add_root("/music").unwrap();
    db
}

/// Локальный файл: создаёт запись и локальную копию.
fn local(db: &mut Db, path: &str, title: &str, isrc: Option<&str>) -> (RecordingId, CandidateId) {
    let t = ScannedTrack {
        path: path.to_string(),
        size_bytes: 1000,
        mtime_ms: 1_700_000_000_000,
        title: title.to_string(),
        artist: "Artist".to_string(),
        album: "Album".to_string(),
        duration_ms: Some(180_000),
        isrc: isrc.map(str::to_string),
        ..Default::default()
    };
    db.upsert_local_track("/music", &t).unwrap()
}

fn item(recording: RecordingId, source_key: Option<&str>) -> NewPlaylistItem {
    NewPlaylistItem {
        recording_id: recording,
        preferred_candidate_id: None,
        source_key: source_key.map(str::to_string),
        raw_import_ref: None,
    }
}

fn mapping(key: &str, recording: RecordingId, confidence: f32, method: MatchMethod) -> TrackMapping {
    TrackMapping {
        source_key: key.to_string(),
        recording_id: recording,
        confidence,
        method,
        verified_by_user: false,
    }
}

#[test]
fn create_rename_delete_playlist() {
    let mut db = db_with_root();
    let id = db.create_playlist("Mix", PlaylistKind::Manual, None).unwrap();
    let rows = db.list_playlists().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name, "Mix");
    assert_eq!(rows[0].track_count, 0);

    db.rename_playlist(id, "Renamed").unwrap();
    assert_eq!(db.playlist_row(id).unwrap().unwrap().name, "Renamed");
    assert!(db.rename_playlist(PlaylistId(999), "x").is_err());

    db.delete_playlist(id).unwrap();
    assert!(db.list_playlists().unwrap().is_empty());
    assert!(db.playlist_row(id).unwrap().is_none());
}

#[test]
fn add_move_remove_keeps_positions_contiguous() {
    let mut db = db_with_root();
    let (a, _) = local(&mut db, "/music/a.mp3", "A", None);
    let (b, _) = local(&mut db, "/music/b.mp3", "B", None);
    let (c, _) = local(&mut db, "/music/c.mp3", "C", None);
    let pl = db.create_playlist("P", PlaylistKind::Manual, None).unwrap();
    let ids = db.add_playlist_items(pl, &[item(a, None), item(b, None), item(c, None)]).unwrap();
    assert_eq!(ids.len(), 3);

    db.move_playlist_item(pl, ids[0], 2).unwrap();
    let order: Vec<i64> = db.playlist_item_records(pl).unwrap().iter().map(|r| r.recording_id.0).collect();
    assert_eq!(order, vec![b.0, c.0, a.0]);

    // Порядок [b, c, a]: средний элемент — c (ids[2] здесь — строка c).
    db.remove_playlist_items(pl, &[ids[2]]).unwrap();
    let recs = db.playlist_item_records(pl).unwrap();
    assert_eq!(recs.iter().map(|r| r.recording_id.0).collect::<Vec<_>>(), vec![b.0, a.0]);
    assert_eq!(recs.iter().map(|r| r.position).collect::<Vec<_>>(), vec![0, 1]);

    // Перенос за пределы длины ограничивается концом списка: [b, a] -> [a, b] (двигаем b).
    db.move_playlist_item(pl, ids[1], 99).unwrap();
    let recs = db.playlist_item_records(pl).unwrap();
    assert_eq!(recs.iter().map(|r| r.recording_id.0).collect::<Vec<_>>(), vec![a.0, b.0]);
    assert_eq!(recs.iter().map(|r| r.position).collect::<Vec<_>>(), vec![0, 1]);
    assert_eq!(db.playlist_item(ids[1]).unwrap().unwrap().position, 1);
    assert!(db.playlist_item(PlaylistItemId(12345)).unwrap().is_none());
    assert!(db.move_playlist_item(pl, ids[2], 0).is_err());
}

#[test]
fn add_to_front_keeps_batch_order_and_shifts_old_rows() {
    let mut db = db_with_root();
    let (a, _) = local(&mut db, "/music/a.mp3", "A", None);
    let (b, _) = local(&mut db, "/music/b.mp3", "B", None);
    let (c, _) = local(&mut db, "/music/c.mp3", "C", None);
    let pl = db.create_playlist("P", PlaylistKind::Manual, None).unwrap();
    db.add_playlist_items(pl, &[item(a, None)]).unwrap();
    db.add_playlist_items_front(pl, &[item(b, None), item(c, None)]).unwrap();
    let recs = db.playlist_item_records(pl).unwrap();
    assert_eq!(recs.iter().map(|r| r.recording_id.0).collect::<Vec<_>>(), vec![b.0, c.0, a.0]);
    assert_eq!(recs.iter().map(|r| r.position).collect::<Vec<_>>(), vec![0, 1, 2]);
    // В пустой плейлист — то же, что в конец.
    let empty = db.create_playlist("E", PlaylistKind::Manual, None).unwrap();
    db.add_playlist_items_front(empty, &[item(a, None)]).unwrap();
    assert_eq!(db.playlist_item_records(empty).unwrap()[0].position, 0);
}

#[test]
fn preview_playlist_is_hidden_until_kept_and_deleted_without_tombstones() {
    let mut db = db_with_root();
    let (a, _) = local(&mut db, "/music/a.mp3", "A", None);
    let pv = db.create_preview_playlist("Preview", PlaylistKind::Imported, None).unwrap();
    db.add_playlist_items(pv, &[item(a, None)]).unwrap();
    assert!(db.list_playlists().unwrap().is_empty());
    assert!(db.playlist_row(pv).unwrap().unwrap().preview);
    assert!(db.sync_playlists_since(0).unwrap().is_empty());
    assert!(db.sync_items_since(0).unwrap().is_empty());
    assert_eq!(db.preview_playlist_ids().unwrap(), vec![pv]);

    // удалённый просмотр не оставляет меток удаления
    assert!(db.delete_preview_playlist(pv).unwrap());
    assert!(db.playlist_row(pv).unwrap().is_none());
    let tombs: i64 = db.conn.query_row("SELECT COUNT(*) FROM sync_tombstones", [], |r| r.get(0)).unwrap();
    assert_eq!(tombs, 0);

    // оставленный — обычный плейлист: в списке и в синхронизации вместе со строками
    let kept = db.create_preview_playlist("Kept", PlaylistKind::Imported, None).unwrap();
    db.add_playlist_items(kept, &[item(a, None)]).unwrap();
    assert!(db.keep_preview_playlist(kept).unwrap());
    assert!(!db.keep_preview_playlist(kept).unwrap());
    assert!(!db.playlist_row(kept).unwrap().unwrap().preview);
    assert_eq!(db.list_playlists().unwrap().len(), 1);
    assert_eq!(db.sync_playlists_since(0).unwrap().len(), 1);
    assert_eq!(db.sync_items_since(0).unwrap().len(), 1);
    // обычный плейлист этим путём не удаляется
    assert!(!db.delete_preview_playlist(kept).unwrap());
}

#[test]
fn duplicates_of_same_recording_are_allowed() {
    let mut db = db_with_root();
    let (a, _) = local(&mut db, "/music/a.mp3", "A", None);
    let pl = db.create_playlist("P", PlaylistKind::Manual, None).unwrap();
    let ids = db.add_playlist_items(pl, &[item(a, None), item(a, None)]).unwrap();
    assert_ne!(ids[0], ids[1]);
    assert_eq!(db.playlist_tracks(pl).unwrap().len(), 2);
}

#[test]
fn placeholder_is_searchable_but_not_in_library_and_follows_playlist_lifetime() {
    let mut db = db_with_root();
    let (local_rec, _) = local(&mut db, "/music/a.mp3", "Local", None);
    let ph = db
        .insert_placeholder_recording("Zebra Song", "Ghost", "", Some(200_000), Some("USX000000001"), PlaylistImportFormat::M3u)
        .unwrap();
    assert_eq!(db.metadata_origin(ph).unwrap().as_deref(), Some("import:m3u"));

    // Есть в FTS, но не в фонотеке.
    let fts: i64 = db
        .conn
        .query_row("SELECT COUNT(*) FROM recordings_fts WHERE recordings_fts MATCH 'zebra'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(fts, 1);
    assert_eq!(db.count_tracks().unwrap(), 1);
    let tracks = db.list_tracks(0, 100).unwrap();
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].recording_id, local_rec);

    let p1 = db.create_playlist("One", PlaylistKind::Imported, Some(PlaylistImportFormat::M3u)).unwrap();
    let p2 = db.create_playlist("Two", PlaylistKind::Manual, None).unwrap();
    db.add_playlist_items(p1, &[item(ph, None)]).unwrap();
    db.add_playlist_items(p2, &[item(ph, None)]).unwrap();

    // Удаление первого плейлиста: заглушка нужна второму.
    db.delete_playlist(p1).unwrap();
    assert!(db.metadata_origin(ph).unwrap().is_some());

    // Удаление последнего: заглушка уходит.
    db.delete_playlist(p2).unwrap();
    assert!(db.metadata_origin(ph).unwrap().is_none());
    assert_eq!(db.count_tracks().unwrap(), 1);
}

#[test]
fn placeholder_gets_local_badge_after_relink() {
    let mut db = db_with_root();
    let (local_rec, local_cand) = local(&mut db, "/music/a.mp3", "Local", None);
    let ph = db
        .insert_placeholder_recording("Song", "Artist", "", None, None, PlaylistImportFormat::Csv)
        .unwrap();
    let pl = db.create_playlist("P", PlaylistKind::Imported, Some(PlaylistImportFormat::Csv)).unwrap();
    let ids = db.add_playlist_items(pl, &[item(ph, Some("k"))]).unwrap();

    let before = db.playlist_tracks(pl).unwrap();
    assert_eq!(before[0].badge, AvailabilityBadge::MetadataOnly);
    assert_eq!(before[0].candidate_id, None);

    db.set_playlist_item_recording(ids[0], local_rec, Some(local_cand)).unwrap();
    let after = db.playlist_tracks(pl).unwrap();
    assert_eq!(after[0].badge, AvailabilityBadge::LocalReady);
    assert_eq!(after[0].candidate_id, Some(local_cand));
    assert_eq!(after[0].recording_id, local_rec);
}

#[test]
fn verified_mapping_is_not_overwritten_without_force() {
    let mut db = db_with_root();
    let (r1, _) = local(&mut db, "/music/a.mp3", "A", None);
    let (r2, _) = local(&mut db, "/music/b.mp3", "B", None);

    let mut m = mapping("key", r1, 0.7, MatchMethod::FuzzyLocal);
    m.verified_by_user = true;
    assert!(db.upsert_track_mapping(&m, false).unwrap());

    let other = mapping("key", r2, 0.1, MatchMethod::None);
    assert!(!db.upsert_track_mapping(&other, false).unwrap());
    let stored = db.track_mapping("key").unwrap().unwrap();
    assert_eq!(stored.recording_id, r1);
    assert!(stored.verified_by_user);
    assert_eq!(stored.method, MatchMethod::FuzzyLocal);

    assert!(db.upsert_track_mapping(&other, true).unwrap());
    let forced = db.track_mapping("key").unwrap().unwrap();
    assert_eq!(forced.recording_id, r2);
    assert_eq!(forced.method, MatchMethod::None);
}

#[test]
fn track_mappings_batch_lookup() {
    let mut db = db_with_root();
    let (r1, _) = local(&mut db, "/music/a.mp3", "A", None);
    db.upsert_track_mapping(&mapping("k1", r1, 0.9, MatchMethod::Isrc), false).unwrap();
    db.upsert_track_mapping(&mapping("k2", r1, 0.5, MatchMethod::FuzzyLocal), false).unwrap();
    let keys: Vec<String> = vec!["k1".into(), "k2".into(), "missing".into()];
    let map = db.track_mappings_for(&keys).unwrap();
    assert_eq!(map.len(), 2);
    assert_eq!(map["k2"].method, MatchMethod::FuzzyLocal);
}

#[test]
fn counts_doubtful_and_not_found_in_playlist_list() {
    let mut db = db_with_root();
    let (r1, c1) = local(&mut db, "/music/a.mp3", "A", None);
    let (r2, _) = local(&mut db, "/music/b.mp3", "B", None);
    let (r3, _) = local(&mut db, "/music/c.mp3", "C", None);
    db.upsert_track_mapping(&mapping("auto", r1, 0.9, MatchMethod::FuzzyLocal), false).unwrap();
    db.upsert_track_mapping(&mapping("doubt", r2, 0.7, MatchMethod::FuzzyLocal), false).unwrap();
    db.upsert_track_mapping(&mapping("gone", r3, 0.0, MatchMethod::None), false).unwrap();

    let pl = db.create_playlist("Import", PlaylistKind::Imported, Some(PlaylistImportFormat::Xspf)).unwrap();
    let mut manual = item(r3, None);
    manual.preferred_candidate_id = Some(c1);
    db.add_playlist_items(
        pl,
        &[item(r1, Some("auto")), item(r2, Some("doubt")), item(r3, Some("gone")), manual],
    )
    .unwrap();

    let row = db.playlist_row(pl).unwrap().unwrap();
    assert_eq!(row.track_count, 4);
    assert_eq!(row.doubtful_count, 1);
    assert_eq!(row.not_found_count, 1);
    assert_eq!(row.import_format, Some(PlaylistImportFormat::Xspf));
    assert_eq!(row.duration_ms, 4 * 180_000);

    let tracks = db.playlist_tracks(pl).unwrap();
    let statuses: Vec<Option<MatchStatus>> = tracks.iter().map(|t| t.match_status).collect();
    assert_eq!(
        statuses,
        vec![Some(MatchStatus::Auto), Some(MatchStatus::Doubtful), Some(MatchStatus::NotFound), None]
    );
    assert_eq!(tracks[3].candidate_id, Some(c1));
}

#[test]
fn match_status_rule() {
    assert_eq!(match_status(MatchMethod::None, 1.0, true), MatchStatus::NotFound);
    assert_eq!(match_status(MatchMethod::FuzzyLocal, 0.1, true), MatchStatus::Confirmed);
    assert_eq!(match_status(MatchMethod::LocalPath, 0.0, false), MatchStatus::Auto);
    assert_eq!(match_status(MatchMethod::Isrc, 0.0, false), MatchStatus::Auto);
    assert_eq!(match_status(MatchMethod::FuzzyRemote, 0.85, false), MatchStatus::Auto);
    assert_eq!(match_status(MatchMethod::FuzzyRemote, 0.84, false), MatchStatus::Doubtful);
}

#[test]
fn local_path_lookup_ignores_case_and_slash_direction() {
    let mut db = db_with_root();
    let (rec, cand) = local(&mut db, "F:\\Music\\Artist\\Song.FLAC", "Song", None);
    assert_eq!(
        db.local_candidate_by_path("f:/music/artist/song.flac").unwrap(),
        Some((rec, cand))
    );
    assert_eq!(
        db.local_candidate_by_path("F:\\MUSIC\\Artist\\Song.FLAC").unwrap(),
        Some((rec, cand))
    );
    assert_eq!(db.local_candidate_by_path("F:/Music/Other.flac").unwrap(), None);
}

#[test]
fn isrc_lookup_and_match_pool_contain_only_local_copies() {
    let mut db = db_with_root();
    let (rec, cand) = local(&mut db, "/music/a.mp3", "A", Some("USRC17607839"));
    db.insert_placeholder_recording("P", "X", "", None, Some("USRC17607839"), PlaylistImportFormat::Json)
        .unwrap();

    let found = db.recordings_by_isrc("usrc17607839").unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].recording_id, rec);
    assert_eq!(found[0].candidate_id, cand);
    assert_eq!(found[0].isrc.as_deref(), Some("USRC17607839"));

    let pool = db.local_match_pool().unwrap();
    assert_eq!(pool.len(), 1);
    assert_eq!(pool[0].duration_ms, Some(180_000));
}

#[test]
fn bulk_add_600_items() {
    let mut db = db_with_root();
    let (rec, _) = local(&mut db, "/music/a.mp3", "A", None);
    let pl = db.create_playlist("Big", PlaylistKind::Manual, None).unwrap();
    let items: Vec<NewPlaylistItem> = (0..600).map(|_| item(rec, None)).collect();
    let ids = db.add_playlist_items(pl, &items).unwrap();
    assert_eq!(ids.len(), 600);
    assert_eq!(db.playlist_row(pl).unwrap().unwrap().track_count, 600);
    let recs = db.playlist_item_records(pl).unwrap();
    assert!(recs.iter().enumerate().all(|(i, r)| r.position as usize == i));
}

#[test]
fn migration_6_adds_source_key() {
    let db = Db::open_in_memory().unwrap();
    let v: i64 = db.conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
    assert!(v >= 6);
    db.conn.prepare("SELECT source_key FROM playlist_items").unwrap();
}
