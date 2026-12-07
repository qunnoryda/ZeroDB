//! Генерирует синтетическую фонотеку через публичный API storage (тот же путь, что у сканера:
//! `add_root` + `upsert_local_tracks`).
//!
//! Запуск: `cargo run --release -p storage --example gen_library -- <db_path> <n_tracks>`
//! Существующая БД по пути перезаписывается. Файлов на диске нет, пути под `Z:\synthetic\`.
//! Ставит `metadata.online = 0`, чтобы фоновое обогащение не ходило в сеть.

#[path = "common/mod.rs"]
mod common;

use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result};
use storage::Db;

const ROOT: &str = r"Z:\synthetic";
const BATCH: usize = 1_000;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let (Some(db_path), Some(n)) = (args.get(1), args.get(2)) else {
        anyhow::bail!("usage: gen_library <db_path> <n_tracks>");
    };
    let n: usize = n.parse().context("n_tracks должно быть целым числом")?;
    let path = Path::new(db_path);
    for suffix in ["", "-wal", "-shm"] {
        let p = format!("{db_path}{suffix}");
        let _ = std::fs::remove_file(&p);
    }

    let started = Instant::now();
    let mut db = Db::open(path)?;
    db.add_root(ROOT)?;
    let mut written = 0usize;
    while written < n {
        let end = (written + BATCH).min(n);
        let batch: Vec<_> = (written..end).map(|i| common::make_track(i, n)).collect();
        db.upsert_local_tracks(ROOT, &batch)?;
        written = end;
    }
    db.set_setting("metadata.online", "0")?;
    let total = db.count_tracks()?;
    println!(
        "ok: {} треков (записано {}), альбомов ~{}, исполнителей ~{}, за {:.1} с, файл {}",
        total,
        written,
        common::album_count(n),
        common::artist_count(n),
        started.elapsed().as_secs_f64(),
        path.display()
    );
    Ok(())
}
