//! Умные плейлисты: SQL по правилам, порядок, лимит и защита от подстановки (storage/src/smart.rs).

use super::*;
use crate::stats::MIN_COUNTED_LISTEN_MS;
use crate::playlists::NewPlaylistItem;
use core_model::{PlaylistKind, RecordingId, SmartPlaylist, SmartRule, SmartSort};
use rusqlite::params;

const DAY: i64 = 86_400_000;
/// «Сейчас» для всех тестов.
const NOW: i64 = 20_000 * DAY;
const LONG: i64 = MIN_COUNTED_LISTEN_MS + 90_000;
const SHORT: i64 = 10_000;
const OLD: i64 = NOW - 400 * DAY;

struct Spec<'a> {
    title: &'a str,
    artist: &'a str,
    genre: &'a str,
    year: Option<i64>,
    rating: i64,
    created: i64,
}

fn spec<'a>(title: &'a str, artist: &'a str, genre: &'a str, year: Option<i64>, rating: i64) -> Spec<'a> {
    Spec { title, artist, genre, year, rating, created: OLD }
}

/// Запись с локальным файлом: без кандидата `provider_id = 'local'` трек в фонотеку не попадает.
fn add(db: &Db, s: Spec<'_>) -> i64 {
    // Нормы пишет Rust (`normalize`), как в продуктивном коде: lower() в SQLite не знает кириллицу.
    db.conn
        .execute(
            "INSERT INTO recordings (title, title_norm, artist_display, artist_norm, genre, year, rating,
                                     metadata_origin, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'LocalFileTags', ?8, ?8)",
            params![
                s.title,
                normalize(s.title),
                s.artist,
                normalize(s.artist),
                s.genre,
                s.year,
                s.rating,
                s.created
            ],
        )
        .unwrap();
    let id = db.conn.last_insert_rowid();
    db.conn
        .execute(
            "INSERT INTO audio_candidates (recording_id, provider_id, provider_display_name, external_id, metadata_origin)
             VALUES (?1, 'local', 'Локально', ?2, 'LocalFileTags')",
            params![id, format!("/music/{}.mp3", s.title)],
        )
        .unwrap();
    id
}

fn listen(db: &Db, recording: i64, played_at: i64, listened_ms: i64) {
    db.conn
        .execute(
            "INSERT INTO play_history (recording_id, played_at, listened_ms, completed) VALUES (?1, ?2, ?3, 0)",
            params![recording, played_at, listened_ms],
        )
        .unwrap();
}

fn playlist(rules: Vec<SmartRule>) -> SmartPlaylist {
    SmartPlaylist { uid: "t".into(), name: "t".into(), rules, match_all: true, sort: SmartSort::Title, limit: None }
}

fn titles(db: &Db, pl: &SmartPlaylist) -> Vec<String> {
    db.smart_tracks(pl, NOW).unwrap().into_iter().map(|t| t.title).collect()
}

/// Пять треков с разными жанрами, годами и оценками.
fn library() -> (Db, [i64; 5]) {
    let db = Db::open_in_memory().unwrap();
    let alpha = add(&db, Spec { created: NOW - 5 * DAY, ..spec("Alpha", "Queen", "Rock", Some(2005), 5) });
    let bravo = add(&db, spec("Bravo", "Miles", "jazz", Some(2005), 3));
    let charlie = add(&db, spec("Charlie", "Queen", "rock", Some(1990), 0));
    let delta = add(&db, spec("Delta", "Ленинград", "Рок", Some(2010), 4));
    let echo = add(&db, spec("Echo", "Ляпис", "rock", None, 0));
    (db, [alpha, bravo, charlie, delta, echo])
}

#[test]
fn empty_rules_return_whole_library_in_sort_order() {
    let (db, _) = library();
    assert_eq!(titles(&db, &playlist(vec![])), ["Alpha", "Bravo", "Charlie", "Delta", "Echo"]);
}

#[test]
fn genre_and_year_range_all_rules() {
    let (db, _) = library();
    let pl = playlist(vec![
        SmartRule::Genre { contains: "rock".into() },
        SmartRule::YearRange { from: Some(2000), to: None },
    ]);
    // Echo — рок, но без года: диапазон его не пропускает.
    assert_eq!(titles(&db, &pl), ["Alpha"]);
}

#[test]
fn genre_match_ignores_ascii_case_and_keeps_cyrillic_as_typed() {
    let (db, _) = library();
    let rock = playlist(vec![SmartRule::Genre { contains: "ROCK".into() }]);
    assert_eq!(titles(&db, &rock), ["Alpha", "Charlie", "Echo"]);
    let cyr = playlist(vec![SmartRule::Genre { contains: "Рок".into() }]);
    assert_eq!(titles(&db, &cyr), ["Delta"]);
}

#[test]
fn any_rule_mode_is_union() {
    let (db, _) = library();
    let pl = SmartPlaylist {
        match_all: false,
        ..playlist(vec![SmartRule::Genre { contains: "jazz".into() }, SmartRule::MinRating(5)])
    };
    assert_eq!(titles(&db, &pl), ["Alpha", "Bravo"]);
}

#[test]
fn open_year_range_takes_only_years_up_to_bound() {
    let (db, _) = library();
    let pl = playlist(vec![SmartRule::YearRange { from: None, to: Some(2000) }]);
    assert_eq!(titles(&db, &pl), ["Charlie"]);
}

#[test]
fn empty_text_rules_do_not_restrict() {
    let (db, _) = library();
    let pl = playlist(vec![SmartRule::Genre { contains: "  ".into() }, SmartRule::Artist { contains: String::new() }]);
    assert_eq!(titles(&db, &pl).len(), 5);
}

#[test]
fn rating_sort_and_limit_apply_after_filter() {
    let (db, _) = library();
    let pl = SmartPlaylist {
        sort: SmartSort::Rating,
        limit: Some(1),
        ..playlist(vec![SmartRule::MinRating(4)])
    };
    assert_eq!(titles(&db, &pl), ["Alpha"]);
    let pl = SmartPlaylist { limit: Some(10), ..pl };
    assert_eq!(titles(&db, &pl), ["Alpha", "Delta"]);
}

#[test]
fn not_played_counts_never_played_and_ignores_short_listens() {
    let (db, [alpha, bravo, charlie, _, _]) = library();
    listen(&db, alpha, NOW - 2 * DAY, LONG);
    listen(&db, bravo, NOW - DAY, SHORT); // короткое прослушивание не считается
    listen(&db, charlie, NOW - 100 * DAY, LONG); // давно
    let pl = playlist(vec![SmartRule::NotPlayedForDays(60)]);
    assert_eq!(titles(&db, &pl), ["Bravo", "Charlie", "Delta", "Echo"]);
}

#[test]
fn played_at_least_counts_only_long_listens() {
    let (db, [alpha, bravo, charlie, _, _]) = library();
    for _ in 0..3 {
        listen(&db, alpha, NOW - DAY, LONG);
    }
    for _ in 0..2 {
        listen(&db, alpha, NOW - DAY, SHORT);
    }
    for _ in 0..2 {
        listen(&db, bravo, NOW - DAY, LONG);
    }
    for _ in 0..5 {
        listen(&db, bravo, NOW - DAY, SHORT);
    }
    listen(&db, charlie, NOW - DAY, LONG);
    let pl = playlist(vec![SmartRule::PlayedAtLeast(3)]);
    assert_eq!(titles(&db, &pl), ["Alpha"]);
}

#[test]
fn added_within_days_uses_creation_time() {
    let db = Db::open_in_memory().unwrap();
    add(&db, Spec { created: NOW - 5 * DAY, ..spec("Fresh", "A", "", None, 0) });
    add(&db, Spec { created: NOW - 40 * DAY, ..spec("Older", "A", "", None, 0) });
    let pl = playlist(vec![SmartRule::AddedWithinDays(30)]);
    assert_eq!(titles(&db, &pl), ["Fresh"]);
}

#[test]
fn artist_contains_is_case_insensitive_for_cyrillic() {
    let (db, _) = library();
    let pl = playlist(vec![SmartRule::Artist { contains: "ЛЕНИН".into() }]);
    assert_eq!(titles(&db, &pl), ["Delta"]);
}

#[test]
fn user_text_is_bound_not_spliced_into_sql() {
    let (db, _) = library();
    let evil = "x' OR 1=1 --";
    let pl = playlist(vec![SmartRule::Genre { contains: evil.into() }, SmartRule::Artist { contains: evil.into() }]);
    assert!(titles(&db, &pl).is_empty());
    let (sql, _) = smart::smart_query(&pl, NOW);
    assert!(!sql.contains("x'"), "значение пользователя попало в SQL: {sql}");
    // Таблица цела и без правил всё ещё читается.
    assert_eq!(titles(&db, &playlist(vec![])).len(), 5);
}

#[test]
fn random_sort_keeps_every_matching_track() {
    let (db, _) = library();
    let pl = SmartPlaylist { sort: SmartSort::Random, ..playlist(vec![SmartRule::Genre { contains: "rock".into() }]) };
    let mut got = titles(&db, &pl);
    got.sort();
    assert_eq!(got, ["Alpha", "Charlie", "Echo"]);
}

/// Сетевая запись с кандидатом Jamendo (без жанра и года, как у онлайн-трека).
fn online(db: &mut Db, title: &str, artist: &str, external: &str) -> i64 {
    let rec = crate::remote::NewRemoteRecording {
        title: title.into(),
        artist: artist.into(),
        album: String::new(),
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
    db.promote_remote(None, Some(&rec), &[cand]).unwrap().recording_id.0
}

#[test]
fn smart_rules_take_online_tracks_only_from_collection() {
    let (mut db, _) = library();
    // В избранном: попадает под правило по исполнителю.
    let fav = online(&mut db, "Online Hit", "Queen", "h1");
    db.set_favorite(RecordingId(fav), true).unwrap();
    // В плейлисте: тоже попадает.
    let pl_id = db.create_playlist("Mix", PlaylistKind::Manual, None).unwrap();
    let in_list = online(&mut db, "Online B-side", "Queen", "h2");
    db.add_playlist_items(
        pl_id,
        &[NewPlaylistItem { recording_id: RecordingId(in_list), preferred_candidate_id: None, source_key: None, raw_import_ref: None }],
    )
    .unwrap();
    // Только закеширована/сыграна: не попадает.
    let stranger = online(&mut db, "Stranger", "Queen", "h3");
    db.append_history_full(RecordingId(stranger), None, 1_000, LONG, true).unwrap();

    let by_artist = playlist(vec![SmartRule::Artist { contains: "queen".into() }]);
    // Сортировка по названию: Alpha, Charlie (локальные) и два сетевых из коллекции.
    assert_eq!(titles(&db, &by_artist), ["Alpha", "Charlie", "Online B-side", "Online Hit"]);
    // Жанр у сетевых записей пустой: правило по жанру их не пропускает.
    let rock = playlist(vec![SmartRule::Genre { contains: "rock".into() }]);
    assert!(!titles(&db, &rock).iter().any(|t| t.starts_with("Online")));
    // Источник сетевого трека виден в строке (как у избранного).
    let rows = db.smart_tracks(&by_artist, NOW).unwrap();
    assert_eq!(rows[2].source.as_deref(), Some("Jamendo"));
    assert_eq!(rows[0].source, None);
}

#[test]
fn plays_sort_orders_by_all_history_rows() {
    let (db, [alpha, bravo, _, _, _]) = library();
    listen(&db, bravo, NOW - DAY, SHORT);
    listen(&db, bravo, NOW - DAY, SHORT);
    listen(&db, alpha, NOW - DAY, LONG);
    let pl = SmartPlaylist { sort: SmartSort::Plays, ..playlist(vec![]) };
    assert_eq!(titles(&db, &pl)[..2], ["Bravo", "Alpha"]);
}
