//! Замер поиска FTS5 и списков фонотеки на синтетической БД (см. `gen_library`).
//!
//! Запуск: `cargo run --release -p storage --example bench_fts -- <db_path>`
//!
//! Поиск вызывается как в ядре: `Db::search(query, 200)` (лимит из `core/src/service.rs`).
//! Прогрев: отдельный набор запросов без записи. Затем 300 записанных запросов по классам.
//! Списки: `Db::list_tracks(0, 20000)` (то, что ядро шлёт UI при старте, PAGE_LIMIT_MAX)
//! и запрос списка альбомов. В ядре отдельного запроса альбомов нет: сетка альбомов
//! строится в презентере из страницы треков, поэтому здесь замер GROUP BY для сравнения.

#[path = "common/mod.rs"]
mod common;

use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result};
use common::{CJK, Rng, word};
use rusqlite::Connection;
use storage::Db;

/// Лимит поиска, как в `core/src/service.rs` (`self.db.search(query, 200)`).
const SEARCH_LIMIT: u32 = 200;
/// `PAGE_LIMIT_MAX` в `core/src/service.rs`: страница при старте.
const LIST_LIMIT: u32 = 20_000;

const TRACK_COLUMNS: &str = "r.id, c.id, r.title, r.artist_display, r.album_title, \
     r.duration_ms, r.cover_key, f.recording_id IS NOT NULL";
const TRACK_JOINS: &str = "JOIN audio_candidates c ON c.recording_id = r.id AND c.provider_id = 'local' \
     LEFT JOIN favorites f ON f.recording_id = r.id";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Class {
    Prefix12,
    Prefix3,
    Word,
    TwoWords,
    Artist,
    Cjk,
    NoHit,
}

impl Class {
    const ALL: [Class; 7] = [
        Class::Prefix12,
        Class::Prefix3,
        Class::Word,
        Class::TwoWords,
        Class::Artist,
        Class::Cjk,
        Class::NoHit,
    ];

    fn name(self) -> &'static str {
        match self {
            Class::Prefix12 => "префикс 1–2 симв.",
            Class::Prefix3 => "префикс 3 симв.",
            Class::Word => "полное слово",
            Class::TwoWords => "два слова",
            Class::Artist => "исполнитель",
            Class::Cjk => "CJK",
            Class::NoHit => "без совпадений",
        }
    }

    /// Доля запросов класса в наборе из 300 (сумма = 300).
    fn share(self) -> usize {
        match self {
            Class::Prefix12 => 50,
            Class::Prefix3 => 50,
            Class::Word => 70,
            Class::TwoWords => 50,
            Class::Artist => 40,
            Class::Cjk => 20,
            Class::NoHit => 20,
        }
    }
}

fn prefix(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn build_queries(seed: u64, scale: usize, artists: &[String]) -> Vec<(Class, String)> {
    let mut rng = Rng::new(seed);
    let mut out = Vec::new();
    for class in Class::ALL {
        for _ in 0..class.share() * scale / 300 {
            let q = match class {
                Class::Prefix12 => {
                    let w = word(&mut rng);
                    prefix(w, 1 + rng.below(2))
                }
                Class::Prefix3 => prefix(word(&mut rng), 3),
                Class::Word => word(&mut rng).to_owned(),
                Class::TwoWords => {
                    let a = word(&mut rng);
                    let b = word(&mut rng);
                    if rng.below(2) == 0 { format!("{a} {b}") } else { format!("{a} {}", prefix(b, 2)) }
                }
                Class::Artist => {
                    let a = rng.pick(artists).clone();
                    if rng.below(100) < 60 {
                        a
                    } else {
                        a.split_whitespace().next().unwrap_or("").to_owned()
                    }
                }
                Class::Cjk => {
                    let w = rng.pick(CJK);
                    if rng.below(2) == 0 { (*w).to_owned() } else { prefix(w, 1) }
                }
                Class::NoHit => {
                    const FIXED: [&str; 5] = ["xqzvkw", "щщфжъ", "漢字無", "qqjjzzvv", "wxyzpl"];
                    if rng.below(2) == 0 {
                        (*rng.pick(&FIXED)).to_owned()
                    } else {
                        let letters: String =
                            (0..6).map(|_| char::from(b'a' + rng.below(26) as u8)).collect();
                        format!("qz{letters}")
                    }
                }
            };
            out.push((class, q));
        }
    }
    // Перемешиваем, чтобы классы не шли блоками (прогрев кеша страниц не зависит от порядка).
    for i in (1..out.len()).rev() {
        let j = rng.below(i + 1);
        out.swap(i, j);
    }
    out
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

struct Stats {
    n: usize,
    min: f64,
    median: f64,
    p95: f64,
    p99: f64,
    max: f64,
    mean: f64,
}

fn stats(mut xs: Vec<f64>) -> Stats {
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mean = xs.iter().sum::<f64>() / xs.len().max(1) as f64;
    Stats {
        n: xs.len(),
        min: xs.first().copied().unwrap_or(f64::NAN),
        median: percentile(&xs, 50.0),
        p95: percentile(&xs, 95.0),
        p99: percentile(&xs, 99.0),
        max: xs.last().copied().unwrap_or(f64::NAN),
        mean,
    }
}

fn print_stats(label: &str, s: &Stats) {
    println!(
        "| {label} | {} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} |",
        s.n, s.min, s.median, s.p95, s.p99, s.max, s.mean
    );
}

fn explain(conn: &Connection, title: &str, sql: &str, params: &[&dyn rusqlite::ToSql]) -> Result<()> {
    println!("\nEXPLAIN QUERY PLAN: {title}");
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
    let rows = stmt.query_map(params, |r| r.get::<_, String>(3))?;
    for row in rows {
        println!("  {}", row?);
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let db_path = args.get(1).context("usage: bench_fts <db_path>")?;
    let path = Path::new(db_path);
    let db = Db::open(path)?;
    let conn = Connection::open(path)?;

    let tracks = db.count_tracks()?;
    println!("# bench_fts: {db_path}");
    println!("треков (локальных): {tracks}");

    let artists: Vec<String> = {
        let mut stmt = conn.prepare("SELECT DISTINCT artist_display FROM recordings")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    anyhow::ensure!(!artists.is_empty(), "в БД нет исполнителей");

    // Прогрев: отдельный набор запросов, без записи.
    let warm = build_queries(0xD15C_0001, 60, &artists);
    for (_, q) in &warm {
        let _ = db.search(q, SEARCH_LIMIT)?;
    }

    // Замер поиска.
    let queries = build_queries(0xB3C4_0002, 300, &artists);
    let mut by_class: Vec<(Class, Vec<f64>, usize, usize)> =
        Class::ALL.iter().map(|c| (*c, Vec::new(), 0, 0)).collect();
    let mut all = Vec::with_capacity(queries.len());
    let mut max_hits = 0usize;
    for (class, q) in &queries {
        let t = Instant::now();
        let rows = db.search(q, SEARCH_LIMIT)?;
        let ms = t.elapsed().as_secs_f64() * 1e3;
        let hits = rows.len();
        max_hits = max_hits.max(hits);
        all.push(ms);
        let slot = by_class.iter_mut().find(|(c, ..)| c == class).expect("класс");
        slot.1.push(ms);
        slot.2 += usize::from(hits == 0);
        slot.3 += hits;
    }

    println!("\n## Поиск FTS5, Db::search(q, {SEARCH_LIMIT}), мс (прогрев {} запр.)", warm.len());
    println!("| класс | n | min | median | p95 | p99 | max | mean |");
    println!("|---|---|---|---|---|---|---|---|");
    print_stats("ВСЕ", &stats(all.clone()));
    for (class, xs, _, _) in &by_class {
        print_stats(class.name(), &stats(xs.clone()));
    }
    println!("\nРезультатов на класс (доля без совпадений, среднее число строк):");
    for (class, xs, zero, hits) in &by_class {
        println!(
            "  {}: без совпадений {} из {}, среднее строк {:.1}",
            class.name(),
            zero,
            xs.len(),
            *hits as f64 / xs.len().max(1) as f64
        );
    }
    println!("  максимум строк за запрос: {max_hits} (лимит {SEARCH_LIMIT})");

    // Список фонотеки при старте.
    let _ = db.list_tracks(0, LIST_LIMIT)?;
    let mut list_ms = Vec::new();
    let mut list_rows = 0;
    for _ in 0..5 {
        let t = Instant::now();
        let rows = db.list_tracks(0, LIST_LIMIT)?;
        list_ms.push(t.elapsed().as_secs_f64() * 1e3);
        list_rows = rows.len();
    }
    // count_tracks кешируется в Db: первый вызов считает, дальше — из кеша.
    let mut count_ms = Vec::new();
    for _ in 0..5 {
        let t = Instant::now();
        let _ = db.count_tracks()?;
        count_ms.push(t.elapsed().as_secs_f64() * 1e3);
    }
    // Сам запрос подсчёта (без кеша), для сравнения с версией до правок.
    let count_sql = "SELECT COUNT(*) FROM audio_candidates WHERE provider_id = 'local'";
    let old_count_sql = "SELECT COUNT(DISTINCT r.id) FROM recordings r
        JOIN audio_candidates c ON c.recording_id = r.id AND c.provider_id = 'local'";
    let mut old_count_ms = Vec::new();
    for _ in 0..5 {
        let t = Instant::now();
        let _: i64 = conn.query_row(old_count_sql, [], |r| r.get(0))?;
        old_count_ms.push(t.elapsed().as_secs_f64() * 1e3);
    }
    let mut raw_count_ms = Vec::new();
    for _ in 0..5 {
        let t = Instant::now();
        let _: i64 = conn.query_row(count_sql, [], |r| r.get(0))?;
        raw_count_ms.push(t.elapsed().as_secs_f64() * 1e3);
    }

    // Список альбомов (эквивалент GROUP BY; отдельного запроса в ядре нет).
    let album_sql = format!(
        "SELECT r.album_title, r.artist_norm, COUNT(*) FROM recordings r {TRACK_JOINS}
         GROUP BY r.album_title, r.artist_norm ORDER BY r.artist_norm, r.album_title"
    );
    let album_run = |conn: &Connection| -> Result<usize> {
        let mut stmt = conn.prepare(&album_sql)?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?.len())
    };
    let _ = album_run(&conn)?;
    let mut album_ms = Vec::new();
    let mut album_rows = 0;
    for _ in 0..5 {
        let t = Instant::now();
        album_rows = album_run(&conn)?;
        album_ms.push(t.elapsed().as_secs_f64() * 1e3);
    }

    println!("\n## Списки, мс (5 прогонов после прогрева)");
    println!("| запрос | строк | min | median | max |");
    println!("|---|---|---|---|---|");
    for (label, xs, rows) in [
        ("list_tracks(0, 20000)", &list_ms, list_rows),
        ("альбомы (GROUP BY)", &album_ms, album_rows),
        ("count_tracks (Db, с кешем)", &count_ms, 1),
        ("COUNT(DISTINCT) JOIN (до правок)", &old_count_ms, 1),
        ("COUNT(*) по локальным кандидатам, без кеша", &raw_count_ms, 1),
    ] {
        let s = stats(xs.clone());
        println!("| {label} | {rows} | {:.3} | {:.3} | {:.3} |", s.min, s.median, s.max);
    }

    // План запросов.
    explain(&conn, "поиск", &format!(
        "SELECT {TRACK_COLUMNS} FROM recordings_fts
         JOIN recordings r ON r.id = recordings_fts.rowid {TRACK_JOINS}
         WHERE recordings_fts MATCH ?1
         ORDER BY bm25(recordings_fts, 10.0, 5.0, 2.0, 1.0)
         LIMIT ?2"),
        &[&"\"night\"*", &200i64])?;
    // Тот же текст, что в `Db::list_tracks` (CROSS JOIN фиксирует порядок соединения).
    explain(&conn, "list_tracks", &format!(
        "SELECT {TRACK_COLUMNS} FROM recordings r CROSS JOIN audio_candidates c ON c.recording_id = r.id AND c.provider_id = 'local'
         LEFT JOIN favorites f ON f.recording_id = r.id
         ORDER BY r.artist_norm, r.album_title, r.disc_no, r.track_no, r.title_norm, r.id
         LIMIT ?1 OFFSET ?2"),
        &[&20000i64, &0i64])?;
    explain(&conn, "альбомы", &album_sql, &[])?;

    Ok(())
}
