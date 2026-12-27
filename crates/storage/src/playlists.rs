//! Плейлисты и сопоставление импорта: `playlists`, `playlist_items`, `track_mappings`.
//! Позиции строк плейлиста всегда 0..n-1 без пропусков. Изменения строк обновляют `playlists.updated_at`.

use std::collections::HashMap;

use core_model::{
    AvailabilityBadge, CandidateId, CoverKey, MatchMethod, MatchStatus, PlaylistId, PlaylistImportFormat,
    PlaylistItemId, PlaylistKind, PlaylistRow, PlaylistTrackRow, RecordingId,
};
use rusqlite::{Connection, OptionalExtension, named_params, params};

use crate::{Db, Result, StorageError, normalize, now_ms};

/// Порог уверенности, с которого совпадение считается автоматическим.
const AUTO_CONFIDENCE: f32 = 0.85;

/// Статус сопоставления по порогам уверенности. Единственное место, где правило записано в Rust;
/// SQL-вариант `STATUS_SQL` обязан совпадать с ним.
pub fn match_status(method: MatchMethod, confidence: f32, verified: bool) -> MatchStatus {
    if method == MatchMethod::None {
        MatchStatus::NotFound
    } else if verified {
        MatchStatus::Confirmed
    } else if matches!(method, MatchMethod::LocalPath | MatchMethod::Isrc) || confidence >= AUTO_CONFIDENCE {
        MatchStatus::Auto
    } else {
        MatchStatus::Doubtful
    }
}

/// SQL-вариант `match_status` по выровненной строке `track_mappings tm` (NULL — нет сопоставления).
const STATUS_SQL: &str = "CASE
        WHEN tm.source_key IS NULL THEN NULL
        WHEN tm.match_method = 'none' THEN 'not_found'
        WHEN tm.verified_by_user = 1 THEN 'confirmed'
        WHEN tm.match_method IN ('path', 'isrc') OR tm.confidence >= 0.85 THEN 'auto'
        ELSE 'doubtful'
    END";

/// Новая строка плейлиста.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPlaylistItem {
    pub recording_id: RecordingId,
    pub preferred_candidate_id: Option<CandidateId>,
    /// Ключ строки импорта (`track_mappings.source_key`); `None` — добавлено вручную.
    pub source_key: Option<String>,
    /// Непрозрачная строка (JSON пишет ядро).
    pub raw_import_ref: Option<String>,
}

/// Строка плейлиста без присоединённых данных записи.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistItemRecord {
    pub item_id: PlaylistItemId,
    pub playlist_id: PlaylistId,
    pub position: u32,
    pub recording_id: RecordingId,
    pub preferred_candidate_id: Option<CandidateId>,
    pub source_key: Option<String>,
    pub raw_import_ref: Option<String>,
}

/// Сопоставление строки импорта с записью фонотеки (`track_mappings`).
#[derive(Debug, Clone, PartialEq)]
pub struct TrackMapping {
    pub source_key: String,
    pub recording_id: RecordingId,
    pub confidence: f32,
    pub method: MatchMethod,
    pub verified_by_user: bool,
}

/// Запись с локальной копией для сопоставления импорта.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchPoolEntry {
    pub recording_id: RecordingId,
    pub candidate_id: CandidateId,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: Option<u32>,
    pub isrc: Option<String>,
}

/// Колонки строки плейлиста: `id, name, source_kind, import_format, updated_at, track_count,
/// duration_ms, doubtful, not_found, cover_key, preview`. Просмотр — плейлист без `uid` (его не
/// трогает синхронизация). Агрегаты считаются одним GROUP BY по плейлистам.
fn playlist_row_sql() -> String {
    format!(
        "SELECT p.id, p.name, p.source_kind, p.import_format, p.updated_at,
                COALESCE(agg.track_count, 0), COALESCE(agg.duration_ms, 0),
                COALESCE(agg.doubtful, 0), COALESCE(agg.not_found, 0),
                (SELECT r.cover_key FROM playlist_items pi JOIN recordings r ON r.id = pi.recording_id
                 WHERE pi.playlist_id = p.id AND r.cover_key IS NOT NULL
                 ORDER BY pi.position LIMIT 1),
                p.uid IS NULL
         FROM playlists p
         LEFT JOIN (
             SELECT pi.playlist_id AS pid,
                    COUNT(*) AS track_count,
                    SUM(r.duration_ms) AS duration_ms,
                    SUM(CASE WHEN {STATUS_SQL} = 'doubtful' THEN 1 ELSE 0 END) AS doubtful,
                    SUM(CASE WHEN {STATUS_SQL} = 'not_found' THEN 1 ELSE 0 END) AS not_found
             FROM playlist_items pi
             JOIN recordings r ON r.id = pi.recording_id
             LEFT JOIN track_mappings tm ON tm.source_key = pi.source_key
             GROUP BY pi.playlist_id
         ) agg ON agg.pid = p.id"
    )
}

/// Строки плейлиста в порядке `position`. Кандидат: предпочтительный (если ещё есть), иначе
/// локальный, иначе наименьший id.
fn playlist_track_sql() -> String {
    format!(
        "SELECT pi.id, pi.recording_id, sel.id, r.title, r.artist_display, r.album_title, r.duration_ms,
                r.cover_key,
                EXISTS(SELECT 1 FROM favorites f WHERE f.recording_id = r.id),
                sel.provider_id, sel.provider_display_name, {STATUS_SQL}
         FROM playlist_items pi
         JOIN recordings r ON r.id = pi.recording_id
         LEFT JOIN audio_candidates sel ON sel.id = COALESCE(
             (SELECT c.id FROM audio_candidates c WHERE c.id = pi.preferred_candidate_id),
             (SELECT c.id FROM audio_candidates c WHERE c.recording_id = r.id AND c.provider_id = 'local'
              ORDER BY c.id LIMIT 1),
             (SELECT MIN(c.id) FROM audio_candidates c WHERE c.recording_id = r.id))
         LEFT JOIN track_mappings tm ON tm.source_key = pi.source_key
         WHERE pi.playlist_id = ?1
         ORDER BY pi.position, pi.id"
    )
}

fn bad_column(idx: usize, name: &str) -> rusqlite::Error {
    rusqlite::Error::InvalidColumnType(idx, name.to_string(), rusqlite::types::Type::Text)
}

fn missing(what: &str) -> StorageError {
    StorageError::Invalid(format!("{what} не найден"))
}

fn status_from_db(value: &str) -> Option<MatchStatus> {
    match value {
        "auto" => Some(MatchStatus::Auto),
        "doubtful" => Some(MatchStatus::Doubtful),
        "not_found" => Some(MatchStatus::NotFound),
        "confirmed" => Some(MatchStatus::Confirmed),
        _ => None,
    }
}

fn row_to_playlist(r: &rusqlite::Row<'_>) -> rusqlite::Result<PlaylistRow> {
    let kind: String = r.get(2)?;
    let format: Option<String> = r.get(3)?;
    let duration: i64 = r.get(6)?;
    let cover: Option<String> = r.get(9)?;
    Ok(PlaylistRow {
        id: PlaylistId(r.get(0)?),
        name: r.get(1)?,
        kind: PlaylistKind::from_db(&kind).ok_or_else(|| bad_column(2, "source_kind"))?,
        import_format: match format {
            Some(f) => Some(PlaylistImportFormat::from_db(&f).ok_or_else(|| bad_column(3, "import_format"))?),
            None => None,
        },
        updated_at_ms: r.get(4)?,
        track_count: u32::try_from(r.get::<_, i64>(5)?).unwrap_or(u32::MAX),
        duration_ms: u64::try_from(duration).unwrap_or(0),
        doubtful_count: u32::try_from(r.get::<_, i64>(7)?).unwrap_or(u32::MAX),
        not_found_count: u32::try_from(r.get::<_, i64>(8)?).unwrap_or(u32::MAX),
        cover_key: cover.map(CoverKey),
        preview: r.get(10)?,
    })
}

fn row_to_track_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PlaylistTrackRow> {
    let candidate: Option<i64> = r.get(2)?;
    let duration: Option<i64> = r.get(6)?;
    let cover: Option<String> = r.get(7)?;
    let provider: Option<String> = r.get(9)?;
    let provider_name: Option<String> = r.get(10)?;
    let status: Option<String> = r.get(11)?;
    let badge = match (candidate, provider.as_deref()) {
        (None, _) => AvailabilityBadge::MetadataOnly,
        // Файл, открытый из Проводника (`opened`), лежит на диске и не сетевой.
        (Some(_), Some("local" | "opened")) => AvailabilityBadge::LocalReady,
        (Some(_), _) => AvailabilityBadge::Downloadable,
    };
    let source = match provider.as_deref() {
        Some("local") | Some("opened") | None => None,
        Some(_) => provider_name,
    };
    Ok(PlaylistTrackRow {
        item_id: PlaylistItemId(r.get(0)?),
        recording_id: RecordingId(r.get(1)?),
        candidate_id: candidate.map(CandidateId),
        title: r.get(3)?,
        artist: r.get(4)?,
        album: r.get(5)?,
        duration_ms: duration.and_then(|d| u32::try_from(d).ok()),
        cover_key: cover.map(CoverKey),
        is_favorite: r.get(8)?,
        source,
        badge,
        match_status: match status {
            Some(s) => Some(status_from_db(&s).ok_or_else(|| bad_column(11, "match_status"))?),
            None => None,
        },
    })
}

fn row_to_item(r: &rusqlite::Row<'_>) -> rusqlite::Result<PlaylistItemRecord> {
    let position: i64 = r.get(2)?;
    let candidate: Option<i64> = r.get(4)?;
    Ok(PlaylistItemRecord {
        item_id: PlaylistItemId(r.get(0)?),
        playlist_id: PlaylistId(r.get(1)?),
        position: u32::try_from(position).unwrap_or(u32::MAX),
        recording_id: RecordingId(r.get(3)?),
        preferred_candidate_id: candidate.map(CandidateId),
        source_key: r.get(5)?,
        raw_import_ref: r.get(6)?,
    })
}

fn row_to_mapping(r: &rusqlite::Row<'_>) -> rusqlite::Result<TrackMapping> {
    let method: String = r.get(3)?;
    Ok(TrackMapping {
        source_key: r.get(0)?,
        recording_id: RecordingId(r.get(1)?),
        confidence: r.get::<_, f64>(2)? as f32,
        method: MatchMethod::from_db(&method).ok_or_else(|| bad_column(3, "match_method"))?,
        verified_by_user: r.get::<_, i64>(4)? != 0,
    })
}

fn row_to_pool(r: &rusqlite::Row<'_>) -> rusqlite::Result<MatchPoolEntry> {
    let duration: Option<i64> = r.get(5)?;
    Ok(MatchPoolEntry {
        recording_id: RecordingId(r.get(0)?),
        candidate_id: CandidateId(r.get(1)?),
        title: r.get(2)?,
        artist: r.get(3)?,
        album: r.get(4)?,
        duration_ms: duration.and_then(|d| u32::try_from(d).ok()),
        isrc: r.get(6)?,
    })
}

/// Обновляет `playlists.updated_at`.
fn touch(conn: &Connection, playlist_id: PlaylistId, now: i64) -> Result<()> {
    conn.execute("UPDATE playlists SET updated_at = ?2 WHERE id = ?1", params![playlist_id.0, now])?;
    Ok(())
}

/// Идентификаторы строк плейлиста в порядке позиций.
fn ordered_item_ids(conn: &Connection, playlist_id: PlaylistId) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id FROM playlist_items WHERE playlist_id = ?1 ORDER BY position, id",
    )?;
    let ids = stmt
        .query_map(params![playlist_id.0], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids)
}

/// Записывает позиции 0..n-1 в заданном порядке.
fn write_positions(conn: &Connection, ids: &[i64]) -> Result<()> {
    let mut stmt = conn.prepare_cached("UPDATE playlist_items SET position = ?1 WHERE id = ?2")?;
    for (idx, id) in ids.iter().enumerate() {
        stmt.execute(params![idx as i64, id])?;
    }
    Ok(())
}

/// Делает позиции плейлиста непрерывными, сохраняя текущий порядок.
fn renumber(conn: &Connection, playlist_id: PlaylistId) -> Result<()> {
    let ids = ordered_item_ids(conn, playlist_id)?;
    write_positions(conn, &ids)
}

impl Db {
    // ------------------------------------------------------------------
    // Плейлисты
    // ------------------------------------------------------------------

    /// Создаёт плейлист. `format` — для импортированных (`PlaylistKind::Imported`).
    pub fn create_playlist(
        &self,
        name: &str,
        kind: PlaylistKind,
        format: Option<PlaylistImportFormat>,
    ) -> Result<PlaylistId> {
        let now = now_ms();
        self.conn.execute(
            "INSERT INTO playlists (name, source_kind, import_format, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)",
            params![name, kind.as_db(), format.map(|f| f.as_db()), now],
        )?;
        Ok(PlaylistId(self.conn.last_insert_rowid()))
    }

    /// Плейлист-просмотр: как обычный, но без `uid` — его нет в `list_playlists` и в синхронизации.
    pub fn create_preview_playlist(
        &self,
        name: &str,
        kind: PlaylistKind,
        format: Option<PlaylistImportFormat>,
    ) -> Result<PlaylistId> {
        let id = self.create_playlist(name, kind, format)?;
        self.conn.execute("UPDATE playlists SET uid = NULL WHERE id = ?1", params![id.0])?;
        Ok(id)
    }

    /// «Добавить в фонотеку»: просмотр становится обычным плейлистом (получает `uid`; строки
    /// помечаются изменёнными, чтобы синхронизация отправила их вместе с ним). `false` — это не просмотр.
    pub fn keep_preview_playlist(&mut self, id: PlaylistId) -> Result<bool> {
        let now = now_ms();
        let tx = self.conn.transaction()?;
        let n = tx.execute(
            "UPDATE playlists SET uid = lower(hex(randomblob(16))), updated_at = ?2 WHERE id = ?1 AND uid IS NULL",
            params![id.0, now],
        )?;
        if n > 0 {
            tx.execute("UPDATE playlist_items SET updated_at = ?2 WHERE playlist_id = ?1", params![id.0, now])?;
        }
        tx.commit()?;
        Ok(n > 0)
    }

    /// Удаляет просмотр (без меток удаления для синхронизации). `false` — это не просмотр.
    pub fn delete_preview_playlist(&mut self, id: PlaylistId) -> Result<bool> {
        let is_preview: bool = self
            .conn
            .query_row("SELECT uid IS NULL FROM playlists WHERE id = ?1", params![id.0], |r| r.get(0))
            .optional()?
            .unwrap_or(false);
        if !is_preview {
            return Ok(false);
        }
        self.conn.execute("UPDATE playlist_items SET uid = NULL WHERE playlist_id = ?1", params![id.0])?;
        self.delete_playlist(id)?;
        Ok(true)
    }

    /// Все просмотры, оставшиеся с прошлого запуска.
    pub fn preview_playlist_ids(&self) -> Result<Vec<PlaylistId>> {
        let mut stmt = self.conn.prepare("SELECT id FROM playlists WHERE uid IS NULL")?;
        let ids = stmt.query_map([], |r| r.get::<_, i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(ids.into_iter().map(PlaylistId).collect())
    }

    pub fn rename_playlist(&self, id: PlaylistId, name: &str) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE playlists SET name = ?2, updated_at = ?3 WHERE id = ?1",
            params![id.0, name, now_ms()],
        )?;
        if n == 0 {
            return Err(missing("плейлист"));
        }
        Ok(())
    }

    /// Удаляет плейлист и его строки. Записи-заглушки («только метаданные», `metadata_origin`
    /// `import:…`), которые больше никем не используются, удаляются тоже.
    pub fn delete_playlist(&mut self, id: PlaylistId) -> Result<()> {
        let tx = self.conn.transaction()?;
        let recordings: Vec<i64> = {
            let mut stmt = tx.prepare(
                "SELECT DISTINCT recording_id FROM playlist_items WHERE playlist_id = ?1",
            )?;
            let rows = stmt.query_map(params![id.0], |r| r.get::<_, i64>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        tx.execute("DELETE FROM playlists WHERE id = ?1", params![id.0])?;
        {
            let mut stmt = tx.prepare_cached(
                "DELETE FROM recordings
                 WHERE id = ?1
                   AND metadata_origin LIKE 'import:%'
                   AND NOT EXISTS (SELECT 1 FROM audio_candidates c WHERE c.recording_id = recordings.id)
                   AND NOT EXISTS (SELECT 1 FROM playlist_items pi WHERE pi.recording_id = recordings.id)
                   AND NOT EXISTS (SELECT 1 FROM favorites f WHERE f.recording_id = recordings.id)
                   AND NOT EXISTS (SELECT 1 FROM play_queue q WHERE q.recording_id = recordings.id)
                   AND NOT EXISTS (SELECT 1 FROM play_history h WHERE h.recording_id = recordings.id)",
            )?;
            for rid in recordings {
                stmt.execute(params![rid])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Все плейлисты фонотеки (без просмотров), сначала недавно изменённые.
    pub fn list_playlists(&self) -> Result<Vec<PlaylistRow>> {
        let sql = format!("{} WHERE p.uid IS NOT NULL ORDER BY p.updated_at DESC, p.id DESC", playlist_row_sql());
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_playlist)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn playlist_row(&self, id: PlaylistId) -> Result<Option<PlaylistRow>> {
        let sql = format!("{} WHERE p.id = ?1", playlist_row_sql());
        let row = self.conn.query_row(&sql, params![id.0], row_to_playlist).optional()?;
        Ok(row)
    }

    /// Строки плейлиста в порядке позиций.
    pub fn playlist_tracks(&self, id: PlaylistId) -> Result<Vec<PlaylistTrackRow>> {
        let mut stmt = self.conn.prepare(&playlist_track_sql())?;
        let rows = stmt.query_map(params![id.0], row_to_track_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    // ------------------------------------------------------------------
    // Записи-заглушки
    // ------------------------------------------------------------------

    /// Запись «только метаданные» из строки импорта: без кандидатов, поэтому не попадает в фонотеку.
    pub fn insert_placeholder_recording(
        &self,
        title: &str,
        artist: &str,
        album: &str,
        duration_ms: Option<u32>,
        isrc: Option<&str>,
        format: PlaylistImportFormat,
    ) -> Result<RecordingId> {
        let now = now_ms();
        let origin = format!("import:{}", format.as_db());
        self.conn.execute(
            "INSERT INTO recordings (title, title_norm, artist_display, artist_norm, album_title,
                 duration_ms, isrc, metadata_origin, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
            params![
                title,
                normalize(title),
                artist,
                normalize(artist),
                album,
                duration_ms.map(i64::from),
                isrc,
                origin,
                now,
            ],
        )?;
        Ok(RecordingId(self.conn.last_insert_rowid()))
    }

    // ------------------------------------------------------------------
    // Строки плейлиста
    // ------------------------------------------------------------------

    /// Добавляет строки в конец одной транзакцией. Возвращает их идентификаторы по порядку.
    pub fn add_playlist_items(&mut self, id: PlaylistId, items: &[NewPlaylistItem]) -> Result<Vec<PlaylistItemId>> {
        self.insert_playlist_items(id, items, false)
    }

    /// Добавляет строки в начало (порядок `items` сохраняется), прежние сдвигаются вниз.
    pub fn add_playlist_items_front(&mut self, id: PlaylistId, items: &[NewPlaylistItem]) -> Result<Vec<PlaylistItemId>> {
        self.insert_playlist_items(id, items, true)
    }

    fn insert_playlist_items(&mut self, id: PlaylistId, items: &[NewPlaylistItem], front: bool) -> Result<Vec<PlaylistItemId>> {
        let now = now_ms();
        let tx = self.conn.transaction()?;
        let mut position: i64 = if front {
            if !items.is_empty() {
                renumber(&tx, id)?;
                tx.execute(
                    "UPDATE playlist_items SET position = position + ?2 WHERE playlist_id = ?1",
                    params![id.0, items.len() as i64],
                )?;
            }
            0
        } else {
            tx.query_row(
                "SELECT COALESCE(MAX(position) + 1, 0) FROM playlist_items WHERE playlist_id = ?1",
                params![id.0],
                |r| r.get(0),
            )?
        };
        let mut out = Vec::with_capacity(items.len());
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO playlist_items (playlist_id, position, recording_id, preferred_candidate_id,
                     source_key, raw_import_ref, added_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for item in items {
                stmt.execute(params![
                    id.0,
                    position,
                    item.recording_id.0,
                    item.preferred_candidate_id.map(|c| c.0),
                    &item.source_key,
                    &item.raw_import_ref,
                    now,
                ])?;
                out.push(PlaylistItemId(tx.last_insert_rowid()));
                position += 1;
            }
        }
        if !items.is_empty() {
            touch(&tx, id, now)?;
        }
        tx.commit()?;
        Ok(out)
    }

    /// Удаляет строки и перенумеровывает позиции.
    pub fn remove_playlist_items(&mut self, id: PlaylistId, item_ids: &[PlaylistItemId]) -> Result<()> {
        let now = now_ms();
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached("DELETE FROM playlist_items WHERE playlist_id = ?1 AND id = ?2")?;
            for item in item_ids {
                stmt.execute(params![id.0, item.0])?;
            }
        }
        renumber(&tx, id)?;
        touch(&tx, id, now)?;
        tx.commit()?;
        Ok(())
    }

    /// Переносит строку на позицию `new_index` (с ограничением по длине плейлиста).
    pub fn move_playlist_item(&mut self, id: PlaylistId, item_id: PlaylistItemId, new_index: usize) -> Result<()> {
        let now = now_ms();
        let tx = self.conn.transaction()?;
        let mut ids = ordered_item_ids(&tx, id)?;
        let from = ids
            .iter()
            .position(|&x| x == item_id.0)
            .ok_or_else(|| missing("строка плейлиста"))?;
        let moved = ids.remove(from);
        ids.insert(new_index.min(ids.len()), moved);
        write_positions(&tx, &ids)?;
        touch(&tx, id, now)?;
        tx.commit()?;
        Ok(())
    }

    /// Меняет запись и предпочтительную копию строки (например, при «Другая копия»).
    pub fn set_playlist_item_recording(
        &self,
        item_id: PlaylistItemId,
        recording_id: RecordingId,
        candidate_id: Option<CandidateId>,
    ) -> Result<()> {
        let now = now_ms();
        let tx = self.conn.unchecked_transaction()?;
        let n = tx.execute(
            "UPDATE playlist_items SET recording_id = ?2, preferred_candidate_id = ?3 WHERE id = ?1",
            params![item_id.0, recording_id.0, candidate_id.map(|c| c.0)],
        )?;
        if n == 0 {
            return Err(missing("строка плейлиста"));
        }
        tx.execute(
            "UPDATE playlists SET updated_at = ?2
             WHERE id = (SELECT playlist_id FROM playlist_items WHERE id = ?1)",
            params![item_id.0, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn playlist_item(&self, item_id: PlaylistItemId) -> Result<Option<PlaylistItemRecord>> {
        let row = self
            .conn
            .query_row(
                "SELECT id, playlist_id, position, recording_id, preferred_candidate_id, source_key,
                        raw_import_ref
                 FROM playlist_items WHERE id = ?1",
                params![item_id.0],
                row_to_item,
            )
            .optional()?;
        Ok(row)
    }

    /// Строки плейлиста без данных записи, в порядке позиций.
    pub fn playlist_item_records(&self, id: PlaylistId) -> Result<Vec<PlaylistItemRecord>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, playlist_id, position, recording_id, preferred_candidate_id, source_key,
                    raw_import_ref
             FROM playlist_items WHERE playlist_id = ?1 ORDER BY position, id",
        )?;
        let rows = stmt.query_map(params![id.0], row_to_item)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    // ------------------------------------------------------------------
    // Сопоставления импорта
    // ------------------------------------------------------------------

    pub fn track_mapping(&self, key: &str) -> Result<Option<TrackMapping>> {
        let row = self
            .conn
            .query_row(
                "SELECT source_key, recording_id, confidence, match_method, verified_by_user
                 FROM track_mappings WHERE source_key = ?1",
                params![key],
                row_to_mapping,
            )
            .optional()?;
        Ok(row)
    }

    /// Сопоставления для набора ключей (пачками, чтобы не превысить лимит параметров SQLite).
    pub fn track_mappings_for(&self, keys: &[String]) -> Result<HashMap<String, TrackMapping>> {
        const CHUNK: usize = 500;
        let mut out = HashMap::with_capacity(keys.len());
        for chunk in keys.chunks(CHUNK) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT source_key, recording_id, confidence, match_method, verified_by_user
                 FROM track_mappings WHERE source_key IN ({placeholders})"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), row_to_mapping)?;
            for row in rows {
                let m = row?;
                out.insert(m.source_key.clone(), m);
            }
        }
        Ok(out)
    }

    /// Записывает сопоставление. Строку с `verified_by_user = 1` не трогает, если `force` = false:
    /// решения пользователя не пересчитываются молча. Возвращает false, если запись не сохранена.
    pub fn upsert_track_mapping(&self, m: &TrackMapping, force: bool) -> Result<bool> {
        let changed = self.conn.execute(
            "INSERT INTO track_mappings (source_key, recording_id, confidence, match_method, verified_by_user,
                 updated_at)
             VALUES (:key, :rec, :conf, :method, :verified, :now)
             ON CONFLICT(source_key) DO UPDATE SET
                 recording_id = excluded.recording_id,
                 confidence = excluded.confidence,
                 match_method = excluded.match_method,
                 verified_by_user = excluded.verified_by_user,
                 updated_at = excluded.updated_at
             WHERE :force = 1 OR track_mappings.verified_by_user = 0",
            named_params! {
                ":key": m.source_key,
                ":rec": m.recording_id.0,
                ":conf": f64::from(m.confidence),
                ":method": m.method.as_db(),
                ":verified": i64::from(m.verified_by_user),
                ":now": now_ms(),
                ":force": i64::from(force),
            },
        )?;
        Ok(changed > 0)
    }

    // ------------------------------------------------------------------
    // Поиск копий для сопоставления
    // ------------------------------------------------------------------

    /// Локальная копия по пути файла. Регистр и разделители `/`/`\` не важны; регистр
    /// сравнивается средствами SQLite, то есть только для ASCII.
    pub fn local_candidate_by_path(&self, path: &str) -> Result<Option<(RecordingId, CandidateId)>> {
        let key = path.replace('\\', "/");
        let row = self
            .conn
            .query_row(
                r#"SELECT ac.recording_id, ac.id
                   FROM local_files lf
                   JOIN audio_candidates ac ON ac.id = lf.candidate_id
                   WHERE lower(replace(lf.abs_path, '\', '/')) = lower(?1)
                   LIMIT 1"#,
                params![key],
                |r| Ok((RecordingId(r.get(0)?), CandidateId(r.get(1)?))),
            )
            .optional()?;
        Ok(row)
    }

    /// Все локальные файлы: (путь, запись, кандидат) — для сопоставления пачки строк M3U по пути
    /// в памяти (по одной строке `local_candidate_by_path` делает полный проход таблицы).
    pub fn local_path_index(&self) -> Result<Vec<(String, RecordingId, CandidateId)>> {
        let mut stmt = self.conn.prepare(
            "SELECT lf.abs_path, ac.recording_id, ac.id
             FROM local_files lf JOIN audio_candidates ac ON ac.id = lf.candidate_id",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, RecordingId(r.get(1)?), CandidateId(r.get(2)?))))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Записи с локальной копией и данным ISRC (регистр не важен).
    pub fn recordings_by_isrc(&self, isrc: &str) -> Result<Vec<MatchPoolEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT r.id, ac.id, r.title, r.artist_display, r.album_title, r.duration_ms, r.isrc
             FROM recordings r
             JOIN audio_candidates ac ON ac.recording_id = r.id AND ac.provider_id = 'local'
             WHERE r.isrc COLLATE NOCASE = ?1
             ORDER BY r.id",
        )?;
        let rows = stmt.query_map(params![isrc], row_to_pool)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Все записи с локальной копией (один запрос, для сопоставления пачки строк в памяти).
    pub fn local_match_pool(&self) -> Result<Vec<MatchPoolEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT r.id, ac.id, r.title, r.artist_display, r.album_title, r.duration_ms, r.isrc
             FROM recordings r
             JOIN audio_candidates ac ON ac.recording_id = r.id AND ac.provider_id = 'local'
             ORDER BY r.id",
        )?;
        let rows = stmt.query_map([], row_to_pool)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}
