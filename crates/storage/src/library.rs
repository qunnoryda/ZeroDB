//! Фонотека 1.4: оценки, открытые снаружи файлы, проверка дубликатов,
//! данные для резервной копии.

use core_model::{CandidateId, RecordingId, ScannedTrack};
use rusqlite::{OptionalExtension, params};

use crate::{Db, Result, normalize, now_ms};

/// Скрытый корень для файлов, открытых снаружи (Проводник, перетаскивание): не сканируется
/// и не показывается в списке папок.
pub const OPENED_ROOT: &str = "::opened";
/// Провайдер кандидатов открытых файлов: такие записи не входят в фонотеку (`provider_id = 'local'`).
pub const PROVIDER_OPENED: &str = "opened";

/// Строка для поиска дубликатов: локальный файл записи.
#[derive(Clone, Debug)]
pub struct LocalFileInfo {
    pub recording_id: RecordingId,
    pub title: String,
    pub title_norm: String,
    pub artist: String,
    pub artist_norm: String,
    pub album: String,
    pub duration_ms: Option<u32>,
    pub path: String,
    pub size_bytes: u64,
    pub codec: Option<String>,
    pub bitrate_kbps: Option<u32>,
}

/// Переносимое описание трека для резервной копии: по нему запись находится на другой базе.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackRef {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: Option<u32>,
    pub isrc: Option<String>,
    /// Путь локального файла, если есть.
    pub path: Option<String>,
    /// Сетевая копия: провайдер и его идентификатор.
    pub provider: Option<String>,
    pub external_id: Option<String>,
}

/// Строка истории для резервной копии.
#[derive(Clone, Debug)]
pub struct HistoryDump {
    pub recording_id: RecordingId,
    pub played_at_ms: i64,
    pub listened_ms: i64,
    pub completed: bool,
}

impl Db {
    /// Запоминает место остановки в записи (миграция 12). Временные записи (id ≤ 0) не сохраняются.
    pub fn set_resume_position(&self, id: RecordingId, position_ms: u64) -> Result<()> {
        if id.0 <= 0 {
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO resume_positions (recording_id, position_ms, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(recording_id) DO UPDATE SET position_ms = excluded.position_ms, updated_at = excluded.updated_at",
            params![id.0, i64::try_from(position_ms).unwrap_or(i64::MAX), now_ms()],
        )?;
        Ok(())
    }

    /// Место остановки в записи, если запомнено.
    pub fn resume_position(&self, id: RecordingId) -> Result<Option<u64>> {
        let pos: Option<i64> = self
            .conn
            .query_row("SELECT position_ms FROM resume_positions WHERE recording_id = ?1", params![id.0], |r| r.get(0))
            .optional()?;
        Ok(pos.map(|p| p.max(0) as u64))
    }

    /// Забывает место остановки (трек дослушан или начат почти с начала).
    pub fn clear_resume_position(&self, id: RecordingId) -> Result<()> {
        self.conn.execute("DELETE FROM resume_positions WHERE recording_id = ?1", params![id.0])?;
        Ok(())
    }

    /// Оценка записи 0–5 (больше 5 — обрезается).
    pub fn set_rating(&self, id: RecordingId, rating: u8) -> Result<()> {
        self.conn.execute(
            "UPDATE recordings SET rating = ?2 WHERE id = ?1",
            params![id.0, i64::from(rating.min(5))],
        )?;
        Ok(())
    }

    /// Все ненулевые оценки.
    pub fn all_ratings(&self) -> Result<Vec<(RecordingId, u8)>> {
        let mut stmt = self.conn.prepare("SELECT id, rating FROM recordings WHERE rating > 0")?;
        let rows = stmt.query_map([], |r| {
            Ok((RecordingId(r.get(0)?), u8::try_from(r.get::<_, i64>(1)?.clamp(0, 5)).unwrap_or(0)))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Добавляет файл, открытый снаружи. Файл из фонотеки возвращается как есть.
    pub fn upsert_opened_file(&mut self, track: &ScannedTrack) -> Result<(RecordingId, CandidateId)> {
        if let Some(found) = self.local_candidate_by_path(&track.path)? {
            return Ok(found);
        }
        self.conn.execute(
            "INSERT OR IGNORE INTO local_library_roots (root_path, enabled) VALUES (?1, 0)",
            params![OPENED_ROOT],
        )?;
        self.upsert_local_track(OPENED_ROOT, track)
    }

    /// Локальные файлы, у которых есть хотя бы ещё одна запись с тем же названием и исполнителем.
    /// Отсортированы так, что одинаковые песни идут подряд (по длительности внутри группы).
    pub fn duplicate_candidates(&self) -> Result<Vec<LocalFileInfo>> {
        let mut stmt = self.conn.prepare(
            "WITH lib AS (
                 SELECT r.id, r.title, r.title_norm, r.artist_display, r.artist_norm, r.album_title,
                        r.duration_ms, lf.abs_path, lf.file_size, c.codec, c.bitrate_kbps
                 FROM recordings r
                 JOIN audio_candidates c ON c.recording_id = r.id AND c.provider_id = 'local'
                 JOIN local_files lf ON lf.candidate_id = c.id
             ),
             dup AS (SELECT title_norm, artist_norm FROM lib GROUP BY 1, 2 HAVING COUNT(*) > 1)
             SELECT lib.* FROM lib JOIN dup USING (title_norm, artist_norm)
             ORDER BY lib.artist_norm, lib.title_norm, lib.duration_ms, lib.abs_path",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(LocalFileInfo {
                recording_id: RecordingId(r.get(0)?),
                title: r.get(1)?,
                title_norm: r.get(2)?,
                artist: r.get(3)?,
                artist_norm: r.get(4)?,
                album: r.get(5)?,
                duration_ms: r.get::<_, Option<i64>>(6)?.and_then(|d| u32::try_from(d).ok()),
                path: r.get(7)?,
                size_bytes: u64::try_from(r.get::<_, i64>(8)?).unwrap_or(0),
                codec: r.get(9)?,
                bitrate_kbps: r.get::<_, Option<i64>>(10)?.and_then(|b| u32::try_from(b).ok()),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Пути локальных файлов фонотеки без длительности (вероятно, повреждены).
    pub fn local_files_without_duration(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT lf.abs_path FROM local_files lf
             JOIN audio_candidates c ON c.id = lf.candidate_id AND c.provider_id = 'local'
             JOIN recordings r ON r.id = c.recording_id
             WHERE r.duration_ms IS NULL OR r.duration_ms <= 0
             ORDER BY lf.abs_path",
        )?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Убирает локальный файл из базы (после удаления самого файла). Запись без копий удаляется.
    pub fn forget_local_file(&mut self, path: &str) -> Result<bool> {
        self.track_count.set(None);
        let Some((recording, candidate)) = self.local_candidate_by_path(path)? else { return Ok(false) };
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM audio_candidates WHERE id = ?1", params![candidate.0])?;
        // Запись остаётся, если на неё ссылаются плейлисты, избранное или история: там она станет
        // «только метаданные», как строка импорта без копии.
        tx.execute(
            "DELETE FROM recordings WHERE id = ?1
             AND NOT EXISTS (SELECT 1 FROM audio_candidates WHERE recording_id = ?1)
             AND NOT EXISTS (SELECT 1 FROM playlist_items WHERE recording_id = ?1)
             AND NOT EXISTS (SELECT 1 FROM favorites WHERE recording_id = ?1)
             AND NOT EXISTS (SELECT 1 FROM play_history WHERE recording_id = ?1)",
            params![recording.0],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Пути локальных файлов записей (для редактора тегов).
    pub fn local_paths_for_recordings(&self, ids: &[RecordingId]) -> Result<Vec<(RecordingId, String)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT lf.abs_path FROM audio_candidates c JOIN local_files lf ON lf.candidate_id = c.id
             WHERE c.recording_id = ?1 ORDER BY c.provider_id = 'local' DESC, c.id LIMIT 1",
        )?;
        let mut out = Vec::new();
        for id in ids {
            if let Some(path) = stmt.query_row(params![id.0], |r| r.get::<_, String>(0)).optional()? {
                out.push((*id, path));
            }
        }
        Ok(out)
    }

    /// Корень фонотеки, которому принадлежит файл (для повторного чтения после записи тегов).
    pub fn root_of_file(&self, path: &str) -> Result<Option<String>> {
        let root = self
            .conn
            .query_row(
                "SELECT r.root_path FROM local_files lf JOIN local_library_roots r ON r.id = lf.root_id
                 WHERE lf.abs_path = ?1",
                params![path],
                |r| r.get(0),
            )
            .optional()?;
        Ok(root)
    }

    // ------------------------------------------------------------------ резервная копия

    /// Переносимое описание записи: локальный путь (если есть) и первая сетевая копия.
    pub fn track_ref(&self, id: RecordingId) -> Result<Option<TrackRef>> {
        let base = self
            .conn
            .query_row(
                "SELECT title, artist_display, album_title, duration_ms, isrc FROM recordings WHERE id = ?1",
                params![id.0],
                |r| {
                    Ok(TrackRef {
                        title: r.get(0)?,
                        artist: r.get(1)?,
                        album: r.get(2)?,
                        duration_ms: r.get::<_, Option<i64>>(3)?.and_then(|d| u32::try_from(d).ok()),
                        isrc: r.get(4)?,
                        ..TrackRef::default()
                    })
                },
            )
            .optional()?;
        let Some(mut t) = base else { return Ok(None) };
        t.path = self
            .conn
            .query_row(
                "SELECT lf.abs_path FROM audio_candidates c JOIN local_files lf ON lf.candidate_id = c.id
                 WHERE c.recording_id = ?1 LIMIT 1",
                params![id.0],
                |r| r.get(0),
            )
            .optional()?;
        if let Some((provider, external)) = self
            .conn
            .query_row(
                "SELECT provider_id, external_id FROM audio_candidates
                 WHERE recording_id = ?1 AND provider_id NOT IN ('local', 'opened')
                 ORDER BY id LIMIT 1",
                params![id.0],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
        {
            t.provider = Some(provider);
            t.external_id = Some(external);
        }
        Ok(Some(t))
    }

    /// Находит или создаёт запись по описанию из резервной копии: локальный путь → сетевая копия →
    /// ISRC → название и исполнитель в фонотеке → новая сетевая запись → запись «только метаданные».
    pub fn resolve_track_ref(&mut self, t: &TrackRef) -> Result<RecordingId> {
        if let Some(path) = &t.path
            && let Some((rec, _)) = self.local_candidate_by_path(path)?
        {
            return Ok(rec);
        }
        if let (Some(provider), Some(external)) = (&t.provider, &t.external_id) {
            let found: Option<i64> = self
                .conn
                .query_row(
                    "SELECT recording_id FROM audio_candidates WHERE provider_id = ?1 AND external_id = ?2",
                    params![provider, external],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(rec) = found {
                return Ok(RecordingId(rec));
            }
        }
        if let Some(isrc) = t.isrc.as_deref().filter(|s| !s.is_empty())
            && let Some(hit) = self.recordings_by_isrc(isrc)?.first()
        {
            return Ok(hit.recording_id);
        }
        let by_name: Option<i64> = self
            .conn
            .query_row(
                "SELECT r.id FROM recordings r
                 JOIN audio_candidates c ON c.recording_id = r.id AND c.provider_id = 'local'
                 WHERE r.title_norm = ?1 AND r.artist_norm = ?2
                 ORDER BY abs(COALESCE(r.duration_ms, 0) - ?3) LIMIT 1",
                params![normalize(&t.title), normalize(&t.artist), i64::from(t.duration_ms.unwrap_or(0))],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(rec) = by_name {
            return Ok(RecordingId(rec));
        }
        if let (Some(provider), Some(external)) = (&t.provider, &t.external_id) {
            let (rec, _) = self.insert_remote_candidate(
                &t.title,
                &t.artist,
                t.duration_ms.map(u64::from),
                provider,
                external,
            )?;
            return Ok(rec);
        }
        let now = now_ms();
        self.conn.execute(
            "INSERT INTO recordings (title, title_norm, artist_display, artist_norm, album_title,
                 duration_ms, isrc, metadata_origin, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'import:backup', ?8, ?8)",
            params![
                t.title,
                normalize(&t.title),
                t.artist,
                normalize(&t.artist),
                t.album,
                t.duration_ms.map(i64::from),
                t.isrc,
                now,
            ],
        )?;
        Ok(RecordingId(self.conn.last_insert_rowid()))
    }

    /// Избранное: запись и момент добавления.
    pub fn favorites_dump(&self) -> Result<Vec<(RecordingId, i64)>> {
        let mut stmt = self.conn.prepare("SELECT recording_id, created_at FROM favorites ORDER BY created_at")?;
        let rows = stmt.query_map([], |r| Ok((RecordingId(r.get(0)?), r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Добавляет в избранное с исходным временем (без перезаписи существующих).
    pub fn restore_favorite(&self, id: RecordingId, created_at: i64) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO favorites (recording_id, created_at) VALUES (?1, ?2)",
            params![id.0, created_at],
        )?;
        Ok(())
    }

    /// Вся история прослушиваний (старые первыми).
    pub fn history_dump(&self) -> Result<Vec<HistoryDump>> {
        let mut stmt = self.conn.prepare(
            "SELECT recording_id, played_at, listened_ms, completed FROM play_history ORDER BY played_at",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(HistoryDump {
                recording_id: RecordingId(r.get(0)?),
                played_at_ms: r.get(1)?,
                listened_ms: r.get(2)?,
                completed: r.get::<_, i64>(3)? != 0,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Добавляет прослушивание, если такого (та же запись, то же время) ещё нет. true — добавлено.
    pub fn restore_history(&self, h: &HistoryDump) -> Result<bool> {
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM play_history WHERE recording_id = ?1 AND played_at = ?2)",
            params![h.recording_id.0, h.played_at_ms],
            |r| r.get(0),
        )?;
        if exists {
            return Ok(false);
        }
        self.append_history_full(h.recording_id, None, h.played_at_ms, h.listened_ms, h.completed)?;
        Ok(true)
    }

    /// Все настройки (ключ → значение).
    pub fn settings_dump(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare("SELECT key, value FROM kv_settings ORDER BY key")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}
