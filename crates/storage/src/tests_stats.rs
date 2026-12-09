//! Статистика прослушиваний: агрегаты по `play_history` (storage/src/stats.rs).

use super::*;
use crate::stats::MIN_COUNTED_LISTEN_MS;
use rusqlite::params;

const DAY: i64 = 86_400_000;
const HOUR: i64 = 3_600_000;
/// Полночь «сегодня» по UTC (день 20 000 от эпохи). Все времена в тестах строятся от неё.
const BASE: i64 = 20_000 * DAY;
const LONG: i64 = 120_000;
const SHORT: i64 = 10_000;

fn add_recording(db: &Db, title: &str, artist: &str) -> i64 {
    db.conn
        .execute(
            "INSERT INTO recordings (title, title_norm, artist_display, artist_norm, metadata_origin, created_at, updated_at)
             VALUES (?1, ?1, ?2, lower(?2), 'LocalFileTags', 1, 1)",
            params![title, artist],
        )
        .unwrap();
    db.conn.last_insert_rowid()
}

fn listen(db: &Db, recording: i64, played_at: i64, listened_ms: i64) {
    db.conn
        .execute(
            "INSERT INTO play_history (recording_id, played_at, listened_ms, completed) VALUES (?1, ?2, ?3, 0)",
            params![recording, played_at, listened_ms],
        )
        .unwrap();
}

#[test]
fn empty_database_gives_zero_summary() {
    let db = Db::open_in_memory().unwrap();
    let s = db.stats_summary(0, i64::MAX, BASE, 0, 10).unwrap();
    assert_eq!(s.listened_ms, 0);
    assert_eq!(s.plays, 0);
    assert!(s.top_tracks.is_empty());
    assert!(s.top_artists.is_empty());
    assert_eq!(s.week_ms, [0; 7]);
    assert_eq!(s.hours_ms, [0; 24]);
}

#[test]
fn short_listens_do_not_count() {
    let db = Db::open_in_memory().unwrap();
    let a = add_recording(&db, "A", "Artist");
    listen(&db, a, BASE + HOUR, LONG);
    listen(&db, a, BASE + 2 * HOUR, SHORT);
    listen(&db, a, BASE + 3 * HOUR, MIN_COUNTED_LISTEN_MS - 1);
    listen(&db, a, BASE + 4 * HOUR, MIN_COUNTED_LISTEN_MS);
    let (ms, plays) = db.stats_totals(0, i64::MAX).unwrap();
    assert_eq!(plays, 2, "порог 30 с включительно");
    assert_eq!(ms, LONG + MIN_COUNTED_LISTEN_MS);
}

#[test]
fn period_bounds_are_half_open() {
    let db = Db::open_in_memory().unwrap();
    let a = add_recording(&db, "A", "Artist");
    listen(&db, a, BASE, LONG); // начало периода входит
    listen(&db, a, BASE + DAY, LONG); // конец (to) не входит
    let (_, plays) = db.stats_totals(BASE, BASE + DAY).unwrap();
    assert_eq!(plays, 1);
}

#[test]
fn top_tracks_sorted_by_plays_then_time() {
    let db = Db::open_in_memory().unwrap();
    let a = add_recording(&db, "A", "X");
    let b = add_recording(&db, "B", "Y");
    let c = add_recording(&db, "C", "Z");
    for i in 0..3 {
        listen(&db, a, BASE + i * HOUR, LONG);
    }
    listen(&db, b, BASE, 200_000);
    listen(&db, b, BASE + HOUR, 200_000);
    listen(&db, c, BASE, LONG);
    listen(&db, c, BASE + HOUR, SHORT); // не считается
    listen(&db, c, BASE + 2 * HOUR, SHORT); // не считается
    let top = db.stats_top_tracks(0, i64::MAX, 10).unwrap();
    let order: Vec<(&str, u32)> = top.iter().map(|t| (t.title.as_str(), t.plays)).collect();
    assert_eq!(order, vec![("A", 3), ("B", 2), ("C", 1)]);
    assert_eq!(top[1].listened_ms, 400_000);
    assert_eq!(db.stats_top_tracks(0, i64::MAX, 2).unwrap().len(), 2, "лимит");
}

#[test]
fn top_artists_group_case_insensitively_and_skip_unknown() {
    let db = Db::open_in_memory().unwrap();
    let a = add_recording(&db, "A", "Oxxxy");
    let b = add_recording(&db, "B", "OXXXY");
    let u = add_recording(&db, "U", "Неизвестный исполнитель");
    listen(&db, a, BASE, LONG);
    listen(&db, b, BASE + HOUR, LONG);
    listen(&db, u, BASE + 2 * HOUR, LONG);
    listen(&db, u, BASE + 3 * HOUR, LONG);
    let top = db.stats_top_artists(0, i64::MAX, 10).unwrap();
    assert_eq!(top.len(), 1, "регистр не разделяет, неизвестный исполнитель пропущен");
    assert_eq!(top[0].plays, 2);
    assert_eq!(top[0].listened_ms, 2 * LONG);
}

#[test]
fn week_buckets_local_days_oldest_first() {
    let db = Db::open_in_memory().unwrap();
    let a = add_recording(&db, "A", "X");
    let now = BASE + 12 * HOUR; // сегодня, 12:00 UTC
    listen(&db, a, now - HOUR, LONG); // сегодня -> [6]
    listen(&db, a, now - 2 * HOUR, LONG); // сегодня -> [6]
    listen(&db, a, BASE - 6 * DAY + HOUR, 60_000); // 6 дней назад -> [0]
    listen(&db, a, BASE - 7 * DAY + HOUR, LONG); // 7 дней назад -> вне недели
    let week = db.stats_week(now, 0).unwrap();
    assert_eq!(week[6], 2 * LONG);
    assert_eq!(week[0], 60_000);
    assert_eq!(week[1..6], [0; 5]);
}

#[test]
fn week_uses_local_day_boundary() {
    let db = Db::open_in_memory().unwrap();
    let a = add_recording(&db, "A", "X");
    // Локально UTC+3: now = 23:00 UTC дня 20000 = 02:00 локально дня 20001 («сегодня»).
    let now = BASE + DAY - HOUR;
    let tz = 180;
    // 22:00 UTC (= 01:00 локально «сегодня»).
    listen(&db, a, now - HOUR, LONG);
    // 21:30 UTC (= 00:30 локально «сегодня»).
    listen(&db, a, now - HOUR - 30 * 60_000, 60_000);
    // 20:00 UTC (= 23:00 локально «вчера»): в UTC это тот же день, но локально — вчера.
    listen(&db, a, now - 3 * HOUR, 90_000);
    let week = db.stats_week(now, tz).unwrap();
    assert_eq!(week[6], LONG + 60_000, "сегодня по местному дню");
    assert_eq!(week[5], 90_000, "вчера по местному дню");
}

#[test]
fn hours_histogram_in_local_time() {
    let db = Db::open_in_memory().unwrap();
    let a = add_recording(&db, "A", "X");
    let tz = 180; // UTC+3
    // 10:30 UTC = 13:30 локально.
    listen(&db, a, BASE + 10 * HOUR + 30 * 60_000, LONG);
    // 23:10 UTC = 02:10 локально следующего дня.
    listen(&db, a, BASE + 23 * HOUR + 10 * 60_000, 60_000);
    let hours = db.stats_hours(0, i64::MAX, tz).unwrap();
    assert_eq!(hours[13], LONG);
    assert_eq!(hours[2], 60_000);
    assert_eq!(hours.iter().sum::<i64>(), LONG + 60_000);
}

#[test]
fn summary_combines_all_parts() {
    let db = Db::open_in_memory().unwrap();
    let a = add_recording(&db, "A", "X");
    listen(&db, a, BASE + 12 * HOUR, LONG);
    let s = db.stats_summary(BASE, BASE + DAY, BASE + 13 * HOUR, 0, 10).unwrap();
    assert_eq!(s.plays, 1);
    assert_eq!(s.listened_ms, LONG);
    assert_eq!(s.top_tracks.len(), 1);
    assert_eq!(s.top_artists.len(), 1);
    assert_eq!(s.week_ms[6], LONG);
    assert_eq!(s.hours_ms[12], LONG);
}
