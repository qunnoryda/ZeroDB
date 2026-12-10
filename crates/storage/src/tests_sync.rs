//! Миграция 8: стабильные `uid`, `updated_at` и метки удалений для синхронизации.

use super::*;
use core_model::PlaylistKind;
use rusqlite::params;

/// Минимальная запись фонотеки через SQL: нужна для проверки триггеров без полного пайплайна.
fn insert_recording(conn: &Connection, title: &str) -> i64 {
    conn.execute(
        "INSERT INTO recordings (title, title_norm, artist_display, artist_norm, metadata_origin, created_at, updated_at)
         VALUES (?1, ?1, 'Artist', 'artist', 'LocalFileTags', 1, 1)",
        params![title],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn uid_of(conn: &Connection, table: &str, rowid: i64) -> Option<String> {
    conn.query_row(&format!("SELECT uid FROM {table} WHERE rowid = ?1"), params![rowid], |r| r.get(0))
        .unwrap()
}

fn updated_at_of(conn: &Connection, table: &str, rowid: i64) -> i64 {
    conn.query_row(&format!("SELECT updated_at FROM {table} WHERE rowid = ?1"), params![rowid], |r| r.get(0))
        .unwrap()
}

fn tombstones(conn: &Connection, table: &str) -> Vec<String> {
    let mut stmt = conn
        .prepare("SELECT uid FROM sync_tombstones WHERE table_name = ?1 ORDER BY uid")
        .unwrap();
    stmt.query_map(params![table], |r| r.get::<_, String>(0)).unwrap().map(|r| r.unwrap()).collect()
}

#[test]
fn uid_is_filled_on_insert_and_unique_for_every_table() {
    let db = Db::open_in_memory().unwrap();
    let c = &db.conn;
    let r1 = insert_recording(c, "a");
    let r2 = insert_recording(c, "b");
    c.execute("INSERT INTO playlists (name, source_kind, created_at, updated_at) VALUES ('p', 'manual', 1, 1)", []).unwrap();
    let pl = c.last_insert_rowid();
    c.execute(
        "INSERT INTO playlist_items (playlist_id, position, recording_id, added_at) VALUES (?1, 0, ?2, 1)",
        params![pl, r1],
    )
    .unwrap();
    let item = c.last_insert_rowid();
    c.execute("INSERT INTO favorites (recording_id, created_at) VALUES (?1, 1)", params![r1]).unwrap();
    c.execute("INSERT INTO play_history (recording_id, played_at, listened_ms) VALUES (?1, 1, 1)", params![r2]).unwrap();
    let hist = c.last_insert_rowid();

    let cases = [
        ("recordings", r1),
        ("recordings", r2),
        ("playlists", pl),
        ("playlist_items", item),
        ("favorites", r1),
        ("play_history", hist),
    ];
    let mut seen = std::collections::HashSet::new();
    for (table, rowid) in cases {
        let uid = uid_of(c, table, rowid).unwrap_or_else(|| panic!("uid пуст в {table}"));
        assert_eq!(uid.len(), 32, "{table}: ожидался hex из 16 байт");
        assert!(uid.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert!(seen.insert(uid), "uid повторился");
    }
}

#[test]
fn explicit_uid_is_kept_and_duplicates_are_rejected() {
    let db = Db::open_in_memory().unwrap();
    let c = &db.conn;
    c.execute(
        "INSERT INTO recordings (title, title_norm, artist_display, artist_norm, metadata_origin, created_at, updated_at, uid)
         VALUES ('x', 'x', 'A', 'a', 'LocalFileTags', 1, 1, 'fixed')",
        [],
    )
    .unwrap();
    assert_eq!(uid_of(c, "recordings", c.last_insert_rowid()).as_deref(), Some("fixed"));
    let dup = c.execute(
        "INSERT INTO recordings (title, title_norm, artist_display, artist_norm, metadata_origin, created_at, updated_at, uid)
         VALUES ('y', 'y', 'A', 'a', 'LocalFileTags', 1, 1, 'fixed')",
        [],
    );
    assert!(dup.is_err());
}

#[test]
fn updated_at_changes_on_update_and_respects_explicit_value() {
    let db = Db::open_in_memory().unwrap();
    let c = &db.conn;
    let rec = insert_recording(c, "t");
    c.execute("INSERT INTO favorites (recording_id, created_at) VALUES (?1, 5)", params![rec]).unwrap();
    // updated_at у favorites заполняется из created_at только при миграции; при вставке — текущее время.
    let fav_ts = updated_at_of(c, "favorites", rec);
    assert!(fav_ts > 1_700_000_000_000, "updated_at должен быть в мс Unix: {fav_ts}");

    // Обычный UPDATE без явного updated_at — время меняется.
    c.execute("UPDATE favorites SET created_at = 6 WHERE recording_id = ?1", params![rec]).unwrap();
    assert!(updated_at_of(c, "favorites", rec) >= fav_ts);

    // Явно заданное updated_at не перетирается триггером.
    c.execute("UPDATE recordings SET updated_at = 42 WHERE id = ?1", params![rec]).unwrap();
    assert_eq!(updated_at_of(c, "recordings", rec), 42);

    // Изменение рейтинга (обычный UPDATE кода) двигает updated_at записи.
    c.execute("UPDATE recordings SET rating = 3 WHERE id = ?1", params![rec]).unwrap();
    assert!(updated_at_of(c, "recordings", rec) > 42);

    // Вставка без updated_at у playlist_items получает время.
    c.execute("INSERT INTO playlists (name, source_kind, created_at, updated_at) VALUES ('p', 'manual', 1, 1)", []).unwrap();
    let pl = c.last_insert_rowid();
    c.execute("INSERT INTO playlist_items (playlist_id, position, recording_id, added_at) VALUES (?1, 0, ?2, 1)", params![pl, rec]).unwrap();
    let item = c.last_insert_rowid();
    assert!(updated_at_of(c, "playlist_items", item) > 1_700_000_000_000);
    c.execute("UPDATE playlist_items SET position = 7 WHERE rowid = ?1", params![item]).unwrap();
    c.execute("UPDATE playlist_items SET updated_at = 9 WHERE rowid = ?1", params![item]).unwrap();
    assert_eq!(updated_at_of(c, "playlist_items", item), 9);
}

#[test]
fn deletes_write_tombstones_with_old_uid() {
    let mut db = Db::open_in_memory().unwrap();
    let rec = insert_recording(&db.conn, "t");

    // Избранное.
    db.conn.execute("INSERT INTO favorites (recording_id, created_at) VALUES (?1, 1)", params![rec]).unwrap();
    let fav_uid = uid_of(&db.conn, "favorites", rec).unwrap();
    db.set_favorite(RecordingId(rec), false).unwrap();
    assert_eq!(tombstones(&db.conn, "favorites"), vec![fav_uid]);

    // История.
    db.conn.execute("INSERT INTO play_history (recording_id, played_at, listened_ms) VALUES (?1, 1, 1)", params![rec]).unwrap();
    let hist_uid = uid_of(&db.conn, "play_history", db.conn.last_insert_rowid()).unwrap();
    db.clear_history().unwrap();
    assert_eq!(tombstones(&db.conn, "play_history"), vec![hist_uid]);

    // Элемент плейлиста.
    let pl = db.create_playlist("p", PlaylistKind::Manual, None).unwrap();
    let pl_uid = uid_of(&db.conn, "playlists", pl.0).unwrap();
    let new_item = NewPlaylistItem {
        recording_id: RecordingId(rec),
        preferred_candidate_id: None,
        source_key: None,
        raw_import_ref: None,
    };
    let item_id = db.add_playlist_items(pl, &[new_item]).unwrap()[0];
    let item_uid = uid_of(&db.conn, "playlist_items", item_id.0).unwrap();
    db.remove_playlist_items(pl, &[item_id]).unwrap();
    assert_eq!(tombstones(&db.conn, "playlist_items"), vec![item_uid]);

    // Плейлист целиком.
    db.delete_playlist(pl).unwrap();
    assert_eq!(tombstones(&db.conn, "playlists"), vec![pl_uid]);
}

#[test]
fn migration_8_from_v7_keeps_rows_and_fills_uids() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v7.db");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(PRAGMAS).unwrap();
        for sql in &crate::schema::MIGRATIONS[..7] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", 7).unwrap();
        conn.execute_batch(
            "INSERT INTO recordings (title, title_norm, artist_display, artist_norm, metadata_origin, created_at, updated_at)
               VALUES ('Old', 'old', 'Artist', 'artist', 'LocalFileTags', 1, 1);
             INSERT INTO playlists (name, source_kind, created_at, updated_at) VALUES ('P', 'manual', 10, 11);
             INSERT INTO playlist_items (playlist_id, position, recording_id, added_at) VALUES (1, 0, 1, 77);
             INSERT INTO favorites (recording_id, created_at) VALUES (1, 88);
             INSERT INTO play_history (recording_id, played_at, listened_ms) VALUES (1, 99, 1);",
        )
        .unwrap();
    }
    let db = Db::open(&path).unwrap();
    let v: i64 = db.conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
    assert_eq!(v, SCHEMA_VERSION);

    let c = &db.conn;
    assert_eq!(db.recording_meta(RecordingId(1)).unwrap().unwrap().title, "Old");
    assert_eq!(c.query_row("SELECT name FROM playlists", [], |r| r.get::<_, String>(0)).unwrap(), "P");
    assert_eq!(updated_at_of(c, "playlist_items", 1), 77);
    assert_eq!(updated_at_of(c, "favorites", 1), 88);
    for (table, rowid) in [("recordings", 1), ("playlists", 1), ("playlist_items", 1), ("favorites", 1), ("play_history", 1)] {
        let uid = uid_of(c, table, rowid).unwrap_or_else(|| panic!("uid пуст в {table} после миграции"));
        assert_eq!(uid.len(), 32);
    }
    // Старые строки не попадают в tombstones при миграции.
    assert!(tombstones(c, "favorites").is_empty());
}

#[test]
fn migration_9_from_v8_adds_artist_online_counts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v8.db");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(PRAGMAS).unwrap();
        for sql in &crate::schema::MIGRATIONS[..8] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", 8).unwrap();
        insert_recording(&conn, "Old");
    }
    let db = Db::open(&path).unwrap();
    let v: i64 = db.conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
    assert_eq!(v, SCHEMA_VERSION);
    assert_eq!(db.recording_meta(RecordingId(1)).unwrap().unwrap().title, "Old");
    assert!(db.store_artist_online_counts("Artist", 3, Some(30)).unwrap());
    assert_eq!(db.artist_online_counts().unwrap().get("artist"), Some(&(3, 30)));
}
