//! Аудиокеш: строки `cached_assets`.
//!
//! Схема миграций не меняется: таблица `cached_assets` уже содержит всё нужное (candidate_id, относительный
//! путь, размер, blake3, tier, status, времена доступа). Файлы живут в `cache/audio/`, в БД хранится
//! путь относительно этой папки.
//!
//! Порядок удаления двухфазный: `cached_asset_set_status(.., PendingDelete)` → удаление файла →
//! `cached_asset_delete`. Сбой между шагами оставляет строку, которую сверка при старте доведёт до конца.

use std::collections::HashSet;

use core_model::CandidateId;
use rusqlite::{OptionalExtension, params};

use super::{Db, Result, StorageError, now_ms};

/// Уровень хранения файла. `Ephemeral` вытесняется по LRU, `Pinned` не вытесняется никогда.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheTier {
    Ephemeral,
    Pinned,
}

impl CacheTier {
    pub fn as_str(self) -> &'static str {
        match self {
            CacheTier::Ephemeral => "ephemeral",
            CacheTier::Pinned => "pinned",
        }
    }

    fn from_db(s: &str) -> Result<Self> {
        match s {
            "ephemeral" => Ok(CacheTier::Ephemeral),
            "pinned" => Ok(CacheTier::Pinned),
            other => Err(StorageError::Invalid(format!("неизвестный tier кеша: {other}"))),
        }
    }
}

/// Состояние строки кеша. `PendingDelete` — файл помечен к удалению и может уже не существовать.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheStatus {
    Ready,
    PendingDelete,
}

impl CacheStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            CacheStatus::Ready => "ready",
            CacheStatus::PendingDelete => "pending_delete",
        }
    }

    fn from_db(s: &str) -> Result<Self> {
        match s {
            "ready" => Ok(CacheStatus::Ready),
            "pending_delete" => Ok(CacheStatus::PendingDelete),
            other => Err(StorageError::Invalid(format!("неизвестный status кеша: {other}"))),
        }
    }
}

/// Строка `cached_assets`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedAsset {
    pub candidate_id: CandidateId,
    /// Путь относительно папки аудиокеша, например `objects/3f/17.mp3`.
    pub rel_path: String,
    pub tier: CacheTier,
    pub status: CacheStatus,
    pub byte_size: u64,
    pub codec: String,
    pub duration_ms: Option<u64>,
    pub blake3_hash: String,
    pub created_at_ms: i64,
    pub last_accessed_at_ms: i64,
    pub pinned_at_ms: Option<i64>,
}

/// Данные для публикации готового файла. Времена создания и доступа проставляет `cached_asset_publish`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCachedAsset {
    pub candidate_id: CandidateId,
    pub rel_path: String,
    pub tier: CacheTier,
    pub byte_size: u64,
    pub codec: String,
    pub duration_ms: Option<u64>,
    pub blake3_hash: String,
    /// Частота дискретизации из проверки файла. Сохраняется в `audio_candidates.sample_rate_hz`.
    pub sample_rate_hz: Option<u32>,
}

/// Суммы по кешу. Строки в `pending_delete` учитываются: файл ещё занимает место, пока не удалён.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheTotals {
    pub ephemeral_bytes: u64,
    pub ephemeral_count: u32,
    pub pinned_bytes: u64,
    pub pinned_count: u32,
}

const ASSET_COLUMNS: &str = "candidate_id, rel_path, tier, status, byte_size, codec, duration_ms, \
     blake3_hash, created_at, last_accessed_at, pinned_at";

/// Преобразует строку `ASSET_COLUMNS`. Неизвестные значения tier/status — ошибка конвертации столбца.
fn row_to_asset(r: &rusqlite::Row<'_>) -> rusqlite::Result<CachedAsset> {
    let tier: String = r.get(2)?;
    let status: String = r.get(3)?;
    let byte_size: i64 = r.get(4)?;
    let duration: Option<i64> = r.get(6)?;
    Ok(CachedAsset {
        candidate_id: CandidateId(r.get(0)?),
        rel_path: r.get(1)?,
        tier: CacheTier::from_db(&tier).map_err(|e| column_error(2, e))?,
        status: CacheStatus::from_db(&status).map_err(|e| column_error(3, e))?,
        byte_size: u64::try_from(byte_size).unwrap_or(0),
        codec: r.get(5)?,
        duration_ms: duration.and_then(|d| u64::try_from(d).ok()),
        blake3_hash: r.get(7)?,
        created_at_ms: r.get(8)?,
        last_accessed_at_ms: r.get(9)?,
        pinned_at_ms: r.get(10)?,
    })
}

impl Db {
    /// Публикует готовый файл одной транзакцией: строка появляется сразу в статусе `ready`.
    /// Повторная публикация того же кандидата заменяет строку (например, после удаления и повторной загрузки).
    /// Кандидат должен существовать (внешний ключ), иначе транзакция откатывается.
    pub fn cached_asset_publish(&mut self, asset: &NewCachedAsset) -> Result<()> {
        let now = now_ms();
        let pinned_at = (asset.tier == CacheTier::Pinned).then_some(now);
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO cached_assets (candidate_id, rel_path, tier, status, byte_size, codec, duration_ms,
                 blake3_hash, created_at, last_accessed_at, pinned_at)
             VALUES (?1, ?2, ?3, 'ready', ?4, ?5, ?6, ?7, ?8, ?8, ?9)
             ON CONFLICT(candidate_id) DO UPDATE SET
                 rel_path = excluded.rel_path,
                 tier = excluded.tier,
                 status = 'ready',
                 byte_size = excluded.byte_size,
                 codec = excluded.codec,
                 duration_ms = excluded.duration_ms,
                 blake3_hash = excluded.blake3_hash,
                 created_at = excluded.created_at,
                 last_accessed_at = excluded.last_accessed_at,
                 pinned_at = excluded.pinned_at",
            params![
                asset.candidate_id.0,
                asset.rel_path,
                asset.tier.as_str(),
                i64::try_from(asset.byte_size).unwrap_or(i64::MAX),
                asset.codec,
                asset.duration_ms.map(|d| i64::try_from(d).unwrap_or(i64::MAX)),
                asset.blake3_hash,
                now,
                pinned_at,
            ],
        )?;
        // Частота дискретизации живёт в строке кандидата: пишем её в той же транзакции.
        if let Some(hz) = asset.sample_rate_hz {
            tx.execute(
                "UPDATE audio_candidates SET sample_rate_hz = ?1 WHERE id = ?2",
                params![i64::from(hz), asset.candidate_id.0],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Строка кеша для кандидата, если есть.
    pub fn cached_asset_get(&self, candidate: CandidateId) -> Result<Option<CachedAsset>> {
        let sql = format!("SELECT {ASSET_COLUMNS} FROM cached_assets WHERE candidate_id = ?1");
        let mut stmt = self.conn.prepare_cached(&sql)?;
        Ok(stmt.query_row(params![candidate.0], row_to_asset).optional()?)
    }

    /// Все строки кеша (для сверки при старте).
    pub fn cached_asset_list(&self) -> Result<Vec<CachedAsset>> {
        let sql = format!("SELECT {ASSET_COLUMNS} FROM cached_assets ORDER BY candidate_id");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_asset)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Обновляет время последнего доступа. False, если строки нет.
    pub fn cached_asset_touch(&self, candidate: CandidateId, at_ms: i64) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE cached_assets SET last_accessed_at = ?2 WHERE candidate_id = ?1",
            params![candidate.0, at_ms],
        )?;
        Ok(n > 0)
    }

    /// Меняет уровень (закрепить/открепить) без перемещения файла. False, если строки нет.
    pub fn cached_asset_set_tier(&self, candidate: CandidateId, tier: CacheTier, at_ms: i64) -> Result<bool> {
        let pinned_at = (tier == CacheTier::Pinned).then_some(at_ms);
        let n = self.conn.execute(
            "UPDATE cached_assets SET tier = ?2, pinned_at = ?3 WHERE candidate_id = ?1",
            params![candidate.0, tier.as_str(), pinned_at],
        )?;
        Ok(n > 0)
    }

    /// Меняет статус строки (`ready` ↔ `pending_delete`). False, если строки нет.
    pub fn cached_asset_set_status(&self, candidate: CandidateId, status: CacheStatus) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE cached_assets SET status = ?2 WHERE candidate_id = ?1",
            params![candidate.0, status.as_str()],
        )?;
        Ok(n > 0)
    }

    /// Удаляет строку кеша. False, если строки не было.
    pub fn cached_asset_delete(&self, candidate: CandidateId) -> Result<bool> {
        let n = self
            .conn
            .execute("DELETE FROM cached_assets WHERE candidate_id = ?1", params![candidate.0])?;
        Ok(n > 0)
    }

    /// Суммы байтов и количество по уровням.
    pub fn cached_asset_totals(&self) -> Result<CacheTotals> {
        let mut stmt = self
            .conn
            .prepare("SELECT tier, COALESCE(SUM(byte_size), 0), COUNT(*) FROM cached_assets GROUP BY tier")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
        })?;
        let mut totals = CacheTotals::default();
        for row in rows {
            let (tier, bytes, count) = row?;
            let bytes = u64::try_from(bytes).unwrap_or(0);
            let count = u32::try_from(count).unwrap_or(u32::MAX);
            match CacheTier::from_db(&tier)? {
                CacheTier::Ephemeral => {
                    totals.ephemeral_bytes = bytes;
                    totals.ephemeral_count = count;
                }
                CacheTier::Pinned => {
                    totals.pinned_bytes = bytes;
                    totals.pinned_count = count;
                }
            }
        }
        Ok(totals)
    }

    /// Кандидаты на вытеснение: эфемерные готовые строки, от самой давно использованной.
    /// Закреплённые и строки из `exclude` (защищённые, активные, предзагружаемые) не возвращаются.
    pub fn cached_asset_eviction_candidates(&self, exclude: &HashSet<CandidateId>) -> Result<Vec<CachedAsset>> {
        let sql = format!(
            "SELECT {ASSET_COLUMNS} FROM cached_assets
             WHERE tier = 'ephemeral' AND status = 'ready'
             ORDER BY last_accessed_at ASC, candidate_id ASC"
        );
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map([], row_to_asset)?;
        let mut out = Vec::new();
        for asset in rows {
            let asset = asset?;
            if !exclude.contains(&asset.candidate_id) {
                out.push(asset);
            }
        }
        Ok(out)
    }
}

fn column_error(idx: usize, e: StorageError) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        idx,
        rusqlite::types::Type::Text,
        Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())),
    )
}
