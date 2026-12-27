//! Устойчивость: кеш ответов не растёт без предела, поиск не падает на спецсимволах ввода.

use super::*;

fn track(path: &str, title: &str) -> ScannedTrack {
    ScannedTrack {
        path: path.to_string(),
        size_bytes: 1000,
        mtime_ms: 1_700_000_000_000,
        title: title.to_string(),
        artist: "Artist".to_string(),
        duration_ms: Some(180_000),
        ..Default::default()
    }
}

#[test]
fn metadata_cache_drops_only_expired_answers() {
    let db = Db::open_in_memory().unwrap();
    let now = 100 * 24 * 3600 * 1000_i64;
    // Много свежих ответов (негативный кеш большой фонотеки) — ни один не вытесняется.
    for i in 0..3000 {
        db.cache_put("deezer", &format!("q{i}"), "[]", now - 1000).unwrap();
    }
    db.cache_put("deezer", "old", "[]", now - METADATA_CACHE_TTL_MS - 1).unwrap();
    // Чистка идёт раз в METADATA_CACHE_PRUNE_EVERY записей: доводим счётчик до неё.
    for i in 0..METADATA_CACHE_PRUNE_EVERY {
        db.cache_put("musicbrainz", &format!("m{i}"), "[]", now).unwrap();
    }
    assert_eq!(db.cache_get("deezer", "old").unwrap(), None);
    assert!(db.cache_get("deezer", "q0").unwrap().is_some());
    assert!(db.cache_get("deezer", "q2999").unwrap().is_some());
}

#[test]
fn search_survives_fts_special_characters() {
    let mut db = Db::open_in_memory().unwrap();
    db.add_root("/music").unwrap();
    db.upsert_local_track("/music", &track("/music/a.flac", "Group Blood")).unwrap();
    for query in ["\"", "*", "-", "NEAR(", "a:b", "AND OR NOT", "\"unbalanced", "group\"blood", "(", "^x"] {
        db.search(query, 10).unwrap_or_else(|e| panic!("запрос {query:?} упал: {e}"));
    }
    // Кавычки и знаки внутри слова не ломают поиск по самому слову.
    assert_eq!(db.search("group\"blood", 10).unwrap().len(), 1);
    assert_eq!(db.search("NEAR(", 10).unwrap().len(), 0);
}
