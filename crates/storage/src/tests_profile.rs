//! Страница «Профиль» (storage/src/profile.rs).

use super::*;
use core_model::ProfileQuery;
use rusqlite::params;

const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;
/// Местная полночь «сегодня» (UTC+3).
const TODAY: i64 = 20_000 * DAY - 3 * HOUR;
const LONG: i64 = 120_000;

fn query() -> ProfileQuery {
    ProfileQuery {
        now_ms: TODAY + 12 * HOUR,
        week_starts_ms: std::array::from_fn(|i| TODAY - (6 - i as i64) * DAY),
        recent_from_ms: TODAY - 29 * DAY,
    }
}

fn song(db: &Db, title: &str, artist: &str, isrc: Option<&str>) -> i64 {
    db.conn
        .execute(
            "INSERT INTO recordings (title, title_norm, artist_display, artist_norm, isrc, metadata_origin, created_at, updated_at)
             VALUES (?1, ?1, ?2, ?2, ?3, 'LocalFileTags', 1, 1)",
            params![title, artist, isrc],
        )
        .unwrap();
    db.conn.last_insert_rowid()
}

fn listen(db: &Db, id: i64, at: i64, ms: i64) {
    db.append_history(RecordingId(id), at, ms).unwrap();
}

#[test]
fn empty_history_still_counts_likes() {
    let db = Db::open_in_memory().unwrap();
    let a = song(&db, "A", "X", None);
    db.conn.execute("INSERT INTO favorites (recording_id, created_at) VALUES (?1, 1)", params![a]).unwrap();
    let p = db.profile_summary(&query()).unwrap();
    assert_eq!((p.plays, p.listened_ms, p.likes, p.first_played_ms), (0, 0, 1, None));
    assert!(p.artists.is_empty() && p.tracks.is_empty() && !p.recent);
}

#[test]
fn counts_from_thirty_seconds_and_skips_the_future() {
    let db = Db::open_in_memory().unwrap();
    let a = song(&db, "A", "X", None);
    listen(&db, a, TODAY + HOUR, 29_999);
    listen(&db, a, TODAY + 2 * HOUR, 30_000);
    listen(&db, a, TODAY + 13 * HOUR, LONG); // позже «сейчас»
    let p = db.profile_summary(&query()).unwrap();
    assert_eq!((p.plays, p.listened_ms), (1, 30_000));
    assert_eq!(p.first_played_ms, Some(TODAY + 2 * HOUR));
}

#[test]
fn week_splits_at_local_midnight_and_keeps_empty_days() {
    let db = Db::open_in_memory().unwrap();
    let a = song(&db, "A", "X", None);
    listen(&db, a, TODAY, LONG); // ровно полночь — сегодня
    listen(&db, a, TODAY - 1, 2 * LONG); // за миллисекунду до неё — вчера
    listen(&db, a, TODAY - 6 * DAY, 3 * LONG);
    listen(&db, a, TODAY - 6 * DAY - 1, LONG); // восьмой день в неделю не входит
    let p = db.profile_summary(&query()).unwrap();
    assert_eq!(p.week_ms, [3 * LONG, 0, 0, 0, 0, 2 * LONG, LONG]);
    assert_eq!(p.plays, 4);
}

#[test]
fn few_recent_plays_fall_back_to_all_time() {
    let db = Db::open_in_memory().unwrap();
    let (old, new) = (song(&db, "Old", "Old", None), song(&db, "New", "New", None));
    for i in 0..12 {
        listen(&db, old, TODAY - 40 * DAY + i, LONG);
    }
    listen(&db, old, TODAY - 29 * DAY - 1, LONG); // 31-й день
    for i in 0..8 {
        listen(&db, new, TODAY + i, LONG);
    }
    listen(&db, new, TODAY - 29 * DAY, LONG); // первая минута 30-го дня входит
    let p = db.profile_summary(&query()).unwrap();
    assert!(!p.recent, "9 прослушиваний за 30 дней");
    assert_eq!((p.tracks[0].title.as_str(), p.tracks[0].plays), ("Old", 13));
    assert_eq!((p.artists[0].name.as_str(), p.artists[0].plays), ("Old", 13));

    listen(&db, new, TODAY + 9, LONG);
    let p = db.profile_summary(&query()).unwrap();
    assert!(p.recent, "ровно 10 — уже период");
    assert_eq!(p.tracks.len(), 1);
    assert_eq!((p.artists[0].name.as_str(), p.artists[0].plays), ("New", 10));
}

#[test]
fn songs_sorted_by_plays_then_by_latest_and_limited_to_five() {
    let db = Db::open_in_memory().unwrap();
    let ids: Vec<i64> = (0..7).map(|i| song(&db, &format!("S{i}"), "X", None)).collect();
    for (i, id) in ids.iter().enumerate() {
        listen(&db, *id, TODAY + i as i64, LONG);
    }
    listen(&db, ids[2], TODAY - DAY, LONG);
    let titles: Vec<String> = db.profile_summary(&query()).unwrap().tracks.into_iter().map(|t| t.title).collect();
    assert_eq!(titles, ["S2", "S6", "S5", "S4", "S3"]);
}

#[test]
fn one_song_from_two_sources_is_one_song() {
    let db = Db::open_in_memory().unwrap();
    let a = song(&db, "A", "X", Some("USX"));
    let b = song(&db, "A (YouTube)", "X", Some("USX"));
    listen(&db, a, TODAY, LONG);
    listen(&db, b, TODAY, LONG); // то же прослушивание
    listen(&db, b, TODAY + 1, LONG);
    for id in [a, b] {
        db.conn.execute("INSERT INTO favorites (recording_id, created_at) VALUES (?1, 1)", params![id]).unwrap();
    }
    let p = db.profile_summary(&query()).unwrap();
    assert_eq!((p.plays, p.likes, p.tracks.len()), (2, 1, 1));
    assert_eq!(p.tracks[0].plays, 2);
}

#[test]
fn artists_ignore_case_and_spaces_and_skip_empty_names() {
    let db = Db::open_in_memory().unwrap();
    for (i, name) in ["Дора", "дора", " ДОРА ", "", "  ", UNKNOWN_ARTIST].iter().enumerate() {
        let id = song(&db, &format!("S{i}"), name, None);
        listen(&db, id, TODAY - i as i64, LONG);
    }
    let p = db.profile_summary(&query()).unwrap();
    assert_eq!(p.artists.len(), 1);
    assert_eq!((p.artists[0].name.as_str(), p.artists[0].plays), ("Дора", 3), "написание — самое свежее");
}
