//! Синхронизация коллекции: что отправить на сервер и как применить строки с сервера.
//!
//! Идентификаторы и метки — из миграции 8 (ADR 0002): `uid`, `updated_at`, `sync_tombstones`.
//! Правило конфликтов — побеждает более позднее `updated_at`. Применяя строку с сервера, время
//! пишется явно, поэтому триггеры не переставляют его на «сейчас» и строка не уходит обратно как новая.
//!
//! Записи (треки) сопоставляются как при восстановлении резервной копии (`resolve_track_ref`).
//! Если запись с сервера пришлось создать, она получает тот же `uid`; если нашлась своя запись
//! с другим `uid` — связь хранится в `sync_recording_alias`.

use core_model::{CandidateId, PlaylistKind, RecordingId};
use rusqlite::{OptionalExtension, params};

use crate::{Db, Result, TrackRef, now_ms};

/// Плейлист для отправки.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncPlaylist {
    pub uid: String,
    pub name: String,
    pub imported: bool,
    pub updated_at: i64,
}

/// Строка плейлиста для отправки.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncItem {
    pub uid: String,
    pub playlist_uid: String,
    pub recording_uid: String,
    pub recording_id: RecordingId,
    pub position: i64,
    pub added_at: i64,
    pub updated_at: i64,
}

/// Избранное для отправки.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncFavorite {
    pub uid: String,
    pub recording_uid: String,
    pub recording_id: RecordingId,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Прослушивание для отправки (не меняется после записи: время изменения = `played_at`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncHistory {
    pub uid: String,
    pub recording_uid: String,
    pub recording_id: RecordingId,
    pub played_at: i64,
    pub listened_ms: i64,
    pub completed: bool,
}

/// Запись (метаданные трека) для отправки. Путь файла не передаётся никогда.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncRecording {
    pub uid: String,
    pub id: RecordingId,
    pub track: TrackRef,
    pub rating: u8,
    pub updated_at: i64,
}

/// Метка удаления: таблица (`playlists`, `playlist_items`, `favorites`, `play_history`), uid, время.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncTombstone {
    pub table: String,
    pub uid: String,
    pub deleted_at: i64,
}

/// Итог применения строки с сервера.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// Локальная база изменилась.
    Changed,
    /// Своё не старше пришедшего или изменять нечего.
    Skipped,
    /// Нет плейлиста, на который ссылается строка: его нужно дозапросить.
    NeedPlaylist,
    /// Нет записи, на которую ссылается строка: её нужно дозапросить.
    NeedRecording,
}

impl Db {
    // ------------------------------------------------------------------ отправка

    pub fn sync_playlists_since(&self, mark: i64) -> Result<Vec<SyncPlaylist>> {
        let mut stmt = self.conn.prepare(
            "SELECT uid, name, source_kind, updated_at FROM playlists
             WHERE uid IS NOT NULL AND updated_at > ?1 ORDER BY updated_at",
        )?;
        let rows = stmt.query_map(params![mark], |r| {
            Ok(SyncPlaylist {
                uid: r.get(0)?,
                name: r.get(1)?,
                imported: r.get::<_, String>(2)? == PlaylistKind::Imported.as_db(),
                updated_at: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn sync_items_since(&self, mark: i64) -> Result<Vec<SyncItem>> {
        let mut stmt = self.conn.prepare(
            "SELECT pi.uid, p.uid, r.uid, pi.recording_id, pi.position, pi.added_at, pi.updated_at
             FROM playlist_items pi
             JOIN playlists p ON p.id = pi.playlist_id
             JOIN recordings r ON r.id = pi.recording_id
             WHERE pi.uid IS NOT NULL AND p.uid IS NOT NULL AND r.uid IS NOT NULL AND pi.updated_at > ?1
             ORDER BY pi.updated_at",
        )?;
        let rows = stmt.query_map(params![mark], |r| {
            Ok(SyncItem {
                uid: r.get(0)?,
                playlist_uid: r.get(1)?,
                recording_uid: r.get(2)?,
                recording_id: RecordingId(r.get(3)?),
                position: r.get(4)?,
                added_at: r.get(5)?,
                updated_at: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn sync_favorites_since(&self, mark: i64) -> Result<Vec<SyncFavorite>> {
        let mut stmt = self.conn.prepare(
            "SELECT f.uid, r.uid, f.recording_id, f.created_at, f.updated_at
             FROM favorites f JOIN recordings r ON r.id = f.recording_id
             WHERE f.uid IS NOT NULL AND r.uid IS NOT NULL AND f.updated_at > ?1
             ORDER BY f.updated_at",
        )?;
        let rows = stmt.query_map(params![mark], |r| {
            Ok(SyncFavorite {
                uid: r.get(0)?,
                recording_uid: r.get(1)?,
                recording_id: RecordingId(r.get(2)?),
                created_at: r.get(3)?,
                updated_at: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Прослушивания после `mark`, старые первыми, не больше `limit`.
    pub fn sync_history_since(&self, mark: i64, limit: usize) -> Result<Vec<SyncHistory>> {
        let mut stmt = self.conn.prepare(
            "SELECT h.uid, r.uid, h.recording_id, h.played_at, h.listened_ms, h.completed
             FROM play_history h JOIN recordings r ON r.id = h.recording_id
             WHERE h.uid IS NOT NULL AND r.uid IS NOT NULL AND h.played_at > ?1
             ORDER BY h.played_at LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![mark, i64::try_from(limit).unwrap_or(i64::MAX)], |r| {
            Ok(SyncHistory {
                uid: r.get(0)?,
                recording_uid: r.get(1)?,
                recording_id: RecordingId(r.get(2)?),
                played_at: r.get(3)?,
                listened_ms: r.get(4)?,
                completed: r.get::<_, i64>(5)? != 0,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn sync_tombstones_since(&self, mark: i64) -> Result<Vec<SyncTombstone>> {
        let mut stmt = self.conn.prepare(
            "SELECT table_name, uid, deleted_at FROM sync_tombstones WHERE deleted_at > ?1 ORDER BY deleted_at",
        )?;
        let rows = stmt.query_map(params![mark], |r| {
            Ok(SyncTombstone { table: r.get(0)?, uid: r.get(1)?, deleted_at: r.get(2)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Записи, изменённые после `mark`, на которые что-то ссылается (плейлисты, избранное, история).
    pub fn sync_recordings_changed_since(&self, mark: i64) -> Result<Vec<RecordingId>> {
        let mut stmt = self.conn.prepare(
            "SELECT r.id FROM recordings r
             WHERE r.uid IS NOT NULL AND r.updated_at > ?1
               AND (EXISTS (SELECT 1 FROM favorites f WHERE f.recording_id = r.id)
                 OR EXISTS (SELECT 1 FROM playlist_items pi WHERE pi.recording_id = r.id)
                 OR EXISTS (SELECT 1 FROM play_history h WHERE h.recording_id = r.id))
             ORDER BY r.updated_at",
        )?;
        let rows = stmt.query_map(params![mark], |r| Ok(RecordingId(r.get(0)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Запись для отправки: метаданные и первая сетевая копия, без пути файла.
    pub fn sync_recording(&self, id: RecordingId) -> Result<Option<SyncRecording>> {
        let head: Option<(String, i64, i64)> = self
            .conn
            .query_row(
                "SELECT uid, rating, updated_at FROM recordings WHERE id = ?1 AND uid IS NOT NULL",
                params![id.0],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((uid, rating, updated_at)) = head else { return Ok(None) };
        let Some(mut track) = self.track_ref(id)? else { return Ok(None) };
        track.path = None;
        Ok(Some(SyncRecording { uid, id, track, rating: rating.clamp(0, 5) as u8, updated_at }))
    }

    // ------------------------------------------------------------------ применение

    /// Своя запись для `uid` с сервера: та же запись или связанная через `sync_recording_alias`.
    pub fn sync_find_recording(&self, uid: &str) -> Result<Option<RecordingId>> {
        let id: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM recordings WHERE uid = ?1
                 UNION ALL
                 SELECT a.recording_id FROM sync_recording_alias a WHERE a.uid = ?1
                 LIMIT 1",
                params![uid],
                |r| r.get(0),
            )
            .optional()?;
        Ok(id.map(RecordingId))
    }

    /// Своя запись трека, который играет на другом устройстве: по `uid`, сетевой копии или ISRC. Ничего не создаёт.
    pub fn find_shared_recording(
        &self,
        uid: Option<&str>,
        copy: Option<(&str, &str)>,
        isrc: Option<&str>,
    ) -> Result<Option<RecordingId>> {
        if let Some(uid) = uid
            && let Some(id) = self.sync_find_recording(uid)?
        {
            return Ok(Some(id));
        }
        if let Some((provider, external)) = copy {
            let id: Option<i64> = self
                .conn
                .query_row(
                    "SELECT recording_id FROM audio_candidates WHERE provider_id = ?1 AND external_id = ?2",
                    params![provider, external],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(id) = id {
                return Ok(Some(RecordingId(id)));
            }
        }
        match isrc.filter(|s| !s.is_empty()) {
            Some(isrc) => Ok(self.recordings_by_isrc(isrc)?.first().map(|m| m.recording_id)),
            None => Ok(None),
        }
    }

    /// Записи со своим файлом (из папок фонотеки или открытым из Проводника) и тем же названием и исполнителем,
    /// самые близкие по длительности — первыми. Разница больше `slack_ms` — другая версия.
    pub fn recordings_with_file(&self, title: &str, artist: &str, duration_ms: Option<u64>, slack_ms: u64) -> Result<Vec<RecordingId>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT r.id, r.duration_ms FROM recordings r
             JOIN audio_candidates c ON c.recording_id = r.id
             JOIN local_files lf ON lf.candidate_id = c.id
             WHERE r.title_norm = ?1 AND r.artist_norm = ?2",
        )?;
        let rows = stmt.query_map(params![crate::normalize(title), crate::normalize(artist)], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?))
        })?;
        let mut found = Vec::new();
        for row in rows {
            let (id, own) = row?;
            let diff = match (duration_ms, own.and_then(|d| u64::try_from(d).ok())) {
                (Some(a), Some(b)) => a.abs_diff(b),
                _ => slack_ms,
            };
            if diff <= slack_ms {
                found.push((diff, id));
            }
        }
        found.sort_unstable();
        Ok(found.into_iter().map(|(_, id)| RecordingId(id)).collect())
    }

    /// Запись с сервера: найти свою (по uid, связи или описанию трека) или создать.
    /// Оценка переносится, если пришедшая версия новее своей.
    pub fn sync_apply_recording(&mut self, uid: &str, track: &TrackRef, rating: u8, updated_at: i64) -> Result<RecordingId> {
        let rating = i64::from(rating.min(5));
        if let Some(id) = self.sync_find_recording(uid)? {
            // По `id`, не по uid: запись может быть своей (найдена через алиас), у неё другой uid.
            self.conn.execute(
                "UPDATE recordings SET rating = ?2, updated_at = ?3
                 WHERE id = ?1 AND updated_at < ?3 AND rating <> ?2",
                params![id.0, rating, updated_at],
            )?;
            return Ok(id);
        }
        let max_before: i64 = self.conn.query_row("SELECT COALESCE(MAX(id), 0) FROM recordings", [], |r| r.get(0))?;
        let mut lookup = track.clone();
        lookup.path = None;
        let id = self.resolve_track_ref(&lookup)?;
        let uid_taken: bool =
            self.conn.query_row("SELECT EXISTS(SELECT 1 FROM recordings WHERE uid = ?1)", params![uid], |r| r.get(0))?;
        if id.0 > max_before && !uid_taken {
            // Создана сейчас: даём ей uid с сервера, чтобы на всех устройствах это была одна запись.
            self.conn.execute(
                "UPDATE recordings SET uid = ?2, rating = ?3, updated_at = ?4,
                     metadata_origin = CASE WHEN metadata_origin = 'import:backup' THEN 'import:sync' ELSE metadata_origin END
                 WHERE id = ?1",
                params![id.0, uid, rating, updated_at],
            )?;
        } else {
            self.conn.execute(
                "INSERT OR REPLACE INTO sync_recording_alias (uid, recording_id) VALUES (?1, ?2)",
                params![uid, id.0],
            )?;
            // Своя запись уже существовала: оценка переносится, если пришедшая версия новее.
            self.conn.execute(
                "UPDATE recordings SET rating = ?2, updated_at = ?3
                 WHERE id = ?1 AND updated_at < ?3 AND rating <> ?2",
                params![id.0, rating, updated_at],
            )?;
        }
        Ok(id)
    }

    /// Время своей метки удаления (если строку удалили здесь).
    fn tombstone_at(&self, table: &str, uid: &str) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT deleted_at FROM sync_tombstones WHERE table_name = ?1 AND uid = ?2",
                params![table, uid],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Удаление пришло с сервера: метка получает его время, чтобы не уйти обратно как новое удаление.
    fn settle_tombstone(&self, table: &str, uid: &str, at: i64) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO sync_tombstones (table_name, uid, deleted_at) VALUES (?1, ?2, ?3)",
            params![table, uid, at],
        )?;
        Ok(())
    }

    /// Удалили здесь позже, чем изменили там.
    fn deleted_here_later(&self, table: &str, uid: &str, updated_at: i64) -> Result<bool> {
        Ok(self.tombstone_at(table, uid)?.is_some_and(|at| at >= updated_at))
    }

    pub fn sync_apply_playlist(
        &mut self,
        uid: &str,
        name: &str,
        imported: bool,
        updated_at: i64,
        deleted: bool,
    ) -> Result<ApplyOutcome> {
        let local: Option<(i64, i64)> = self
            .conn
            .query_row("SELECT id, updated_at FROM playlists WHERE uid = ?1", params![uid], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        match local {
            // При равном времени удаление побеждает изменение (так же решает сервер).
            Some((_, at)) if at > updated_at || (at == updated_at && !deleted) => Ok(ApplyOutcome::Skipped),
            Some((id, _)) if deleted => {
                self.delete_playlist(core_model::PlaylistId(id))?;
                self.settle_tombstone("playlists", uid, updated_at)?;
                Ok(ApplyOutcome::Changed)
            }
            Some((id, _)) => {
                self.conn.execute(
                    "UPDATE playlists SET name = ?2, updated_at = ?3 WHERE id = ?1",
                    params![id, name, updated_at],
                )?;
                Ok(ApplyOutcome::Changed)
            }
            None if deleted || self.deleted_here_later("playlists", uid, updated_at)? => Ok(ApplyOutcome::Skipped),
            None => {
                let kind = if imported { PlaylistKind::Imported } else { PlaylistKind::Manual };
                self.conn.execute(
                    "INSERT INTO playlists (name, source_kind, import_format, created_at, updated_at, uid)
                     VALUES (?1, ?2, NULL, ?3, ?3, ?4)",
                    params![name, kind.as_db(), updated_at, uid],
                )?;
                Ok(ApplyOutcome::Changed)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn sync_apply_item(
        &mut self,
        uid: &str,
        playlist_uid: &str,
        recording: Option<RecordingId>,
        position: i64,
        added_at: i64,
        updated_at: i64,
        deleted: bool,
    ) -> Result<ApplyOutcome> {
        let local: Option<(i64, i64)> = self
            .conn
            .query_row("SELECT id, updated_at FROM playlist_items WHERE uid = ?1", params![uid], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        if local.is_some_and(|(_, at)| at > updated_at || (at == updated_at && !deleted)) {
            return Ok(ApplyOutcome::Skipped);
        }
        if deleted {
            let Some((id, _)) = local else { return Ok(ApplyOutcome::Skipped) };
            self.conn.execute("DELETE FROM playlist_items WHERE id = ?1", params![id])?;
            self.settle_tombstone("playlist_items", uid, updated_at)?;
            return Ok(ApplyOutcome::Changed);
        }
        let playlist: Option<i64> = self
            .conn
            .query_row("SELECT id FROM playlists WHERE uid = ?1", params![playlist_uid], |r| r.get(0))
            .optional()?;
        let Some(playlist) = playlist else { return Ok(ApplyOutcome::NeedPlaylist) };
        let Some(recording) = recording else { return Ok(ApplyOutcome::NeedRecording) };
        match local {
            Some((id, _)) => {
                self.conn.execute(
                    "UPDATE playlist_items SET playlist_id = ?2, position = ?3, recording_id = ?4, added_at = ?5,
                         updated_at = ?6
                     WHERE id = ?1",
                    params![id, playlist, position, recording.0, added_at, updated_at],
                )?;
            }
            None => {
                if self.deleted_here_later("playlist_items", uid, updated_at)? {
                    return Ok(ApplyOutcome::Skipped);
                }
                self.conn.execute(
                    "INSERT INTO playlist_items (playlist_id, position, recording_id, added_at, uid, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![playlist, position, recording.0, added_at, uid, updated_at],
                )?;
            }
        }
        Ok(ApplyOutcome::Changed)
    }

    /// Избранное с сервера. Если та же запись уже в избранном под другим uid (добавили на двух
    /// устройствах независимо), остаётся меньший uid, а лишний помечается удалённым — так оба
    /// устройства приходят к одной строке.
    pub fn sync_apply_favorite(
        &mut self,
        uid: &str,
        recording: Option<RecordingId>,
        created_at: i64,
        updated_at: i64,
        deleted: bool,
    ) -> Result<ApplyOutcome> {
        let local: Option<i64> = self
            .conn
            .query_row("SELECT updated_at FROM favorites WHERE uid = ?1", params![uid], |r| r.get(0))
            .optional()?;
        if local.is_some_and(|at| at > updated_at || (at == updated_at && !deleted)) {
            return Ok(ApplyOutcome::Skipped);
        }
        if deleted {
            if local.is_none() {
                return Ok(ApplyOutcome::Skipped);
            }
            self.conn.execute("DELETE FROM favorites WHERE uid = ?1", params![uid])?;
            self.settle_tombstone("favorites", uid, updated_at)?;
            return Ok(ApplyOutcome::Changed);
        }
        let Some(recording) = recording else { return Ok(ApplyOutcome::NeedRecording) };
        if local.is_some() {
            self.conn.execute(
                "UPDATE favorites SET created_at = ?2, updated_at = ?3 WHERE uid = ?1",
                params![uid, created_at, updated_at],
            )?;
            return Ok(ApplyOutcome::Changed);
        }
        let other: Option<String> = self
            .conn
            .query_row("SELECT uid FROM favorites WHERE recording_id = ?1", params![recording.0], |r| {
                r.get::<_, Option<String>>(0)
            })
            .optional()?
            .flatten();
        if let Some(other) = other {
            if uid >= other.as_str() {
                return Ok(ApplyOutcome::Skipped);
            }
            // Меньший uid мог быть удалён здесь позже: тогда он не возвращается в избранное.
            if self.deleted_here_later("favorites", uid, updated_at)? {
                return Ok(ApplyOutcome::Skipped);
            }
            self.conn.execute(
                "UPDATE favorites SET uid = ?2, updated_at = ?3 WHERE recording_id = ?1",
                params![recording.0, uid, updated_at],
            )?;
            self.settle_tombstone("favorites", &other, now_ms().max(updated_at))?;
            return Ok(ApplyOutcome::Changed);
        }
        if self.deleted_here_later("favorites", uid, updated_at)? {
            return Ok(ApplyOutcome::Skipped);
        }
        self.conn.execute(
            "INSERT OR IGNORE INTO favorites (recording_id, created_at, uid, updated_at) VALUES (?1, ?2, ?3, ?4)",
            params![recording.0, created_at, uid, updated_at],
        )?;
        Ok(ApplyOutcome::Changed)
    }

    pub fn sync_apply_history(
        &mut self,
        uid: &str,
        recording: Option<RecordingId>,
        played_at: i64,
        listened_ms: i64,
        completed: bool,
        deleted: bool,
    ) -> Result<ApplyOutcome> {
        if deleted {
            let n = self.conn.execute("DELETE FROM play_history WHERE uid = ?1", params![uid])?;
            if n == 0 {
                return Ok(ApplyOutcome::Skipped);
            }
            self.settle_tombstone("play_history", uid, played_at.max(now_ms()))?;
            return Ok(ApplyOutcome::Changed);
        }
        let known: bool =
            self.conn.query_row("SELECT EXISTS(SELECT 1 FROM play_history WHERE uid = ?1)", params![uid], |r| r.get(0))?;
        if known || self.tombstone_at("play_history", uid)?.is_some() {
            return Ok(ApplyOutcome::Skipped);
        }
        let Some(recording) = recording else { return Ok(ApplyOutcome::NeedRecording) };
        let same: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM play_history WHERE recording_id = ?1 AND played_at = ?2)",
            params![recording.0, played_at],
            |r| r.get(0),
        )?;
        if same {
            return Ok(ApplyOutcome::Skipped);
        }
        self.conn.execute(
            "INSERT INTO play_history (recording_id, played_at, listened_ms, completed, uid) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![recording.0, played_at, listened_ms, i64::from(completed), uid],
        )?;
        Ok(ApplyOutcome::Changed)
    }
}

/// Синхронизируемые настройки (то же перечисление — в триггерах миграции 15). Привязанные к
/// устройству (громкость, устройство вывода, папки, кеш, язык) сюда не входят.
pub const SYNCED_SETTINGS: &[&str] = &[
    "ui.theme",
    "ui.reduce_motion",
    "ui.discord",
    "ui.check_updates",
    "playback.eq",
    "playback.rg_mode",
    "playback.rg_preamp_db",
    "playback.speed",
    "playback.crossfade_ms",
    "metadata.online",
    "lyrics.transliterate",
    "wave.settings",
    "wave.forgiven",
    "wave.forgotten",
];

/// Семейства ключей общего состояния волны и миксов (ADR 0005): по строке на реакцию и части документов.
pub const SYNCED_PREFIXES: &[&str] = &["wave.r.", "wave.next.", "mix.set.", "mix.part."];

/// Общее состояние волны и миксов: это не настройки экрана, перечитывать ради него весь интерфейс не нужно.
pub fn is_shared_state(key: &str) -> bool {
    key.starts_with("wave.") || key.starts_with("mix.")
}

pub fn is_synced_setting(key: &str) -> bool {
    SYNCED_SETTINGS.contains(&key) || SYNCED_PREFIXES.iter().any(|p| key.starts_with(p))
}

/// Настройка для отправки.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncSetting {
    pub key: String,
    pub value: String,
    pub updated_at: i64,
}

/// Сохранённый альбом (строка `sync_saved_releases`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncSavedRelease {
    pub uid: String,
    /// JSON сохранённого релиза (формат — ядра).
    pub data: String,
    pub deleted: bool,
    pub updated_at: i64,
}

impl Db {
    pub fn sync_settings_since(&self, mark: i64) -> Result<Vec<SyncSetting>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.key, k.value, s.updated_at FROM sync_settings_state s
             JOIN kv_settings k ON k.key = s.key
             WHERE s.updated_at > ?1 ORDER BY s.updated_at",
        )?;
        let rows = stmt.query_map(params![mark], |r| {
            Ok(SyncSetting { key: r.get(0)?, value: r.get(1)?, updated_at: r.get(2)? })
        })?;
        Ok(rows
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|s| is_synced_setting(&s.key))
            .collect())
    }

    /// Настройка с сервера: только из списка синхронизируемых и только если новее своей.
    pub fn sync_apply_setting(&mut self, key: &str, value: &str, updated_at: i64) -> Result<ApplyOutcome> {
        if !is_synced_setting(key) {
            return Ok(ApplyOutcome::Skipped);
        }
        let local: Option<i64> = self
            .conn
            .query_row("SELECT updated_at FROM sync_settings_state WHERE key = ?1", params![key], |r| r.get(0))
            .optional()?;
        if local.is_some_and(|at| at >= updated_at) {
            return Ok(ApplyOutcome::Skipped);
        }
        let same = self.get_setting(key)?.as_deref() == Some(value);
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO kv_settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        // Время — пришедшее, а не «сейчас» из триггера: иначе настройка ушла бы обратно как новая.
        tx.execute(
            "INSERT OR REPLACE INTO sync_settings_state (key, updated_at) VALUES (?1, ?2)",
            params![key, updated_at],
        )?;
        tx.commit()?;
        Ok(if same { ApplyOutcome::Skipped } else { ApplyOutcome::Changed })
    }

    /// Все строки сохранённых альбомов (и удалённые).
    pub fn sync_saved_releases(&self) -> Result<Vec<SyncSavedRelease>> {
        self.saved_query("SELECT uid, data, deleted, updated_at FROM sync_saved_releases ORDER BY updated_at", 0)
    }

    pub fn sync_saved_releases_since(&self, mark: i64) -> Result<Vec<SyncSavedRelease>> {
        self.saved_query(
            "SELECT uid, data, deleted, updated_at FROM sync_saved_releases WHERE updated_at > ?1 ORDER BY updated_at",
            mark,
        )
    }

    fn saved_query(&self, sql: &str, mark: i64) -> Result<Vec<SyncSavedRelease>> {
        let mut stmt = self.conn.prepare(sql)?;
        let map = |r: &rusqlite::Row<'_>| {
            Ok(SyncSavedRelease { uid: r.get(0)?, data: r.get(1)?, deleted: r.get::<_, i64>(2)? != 0, updated_at: r.get(3)? })
        };
        let rows = if sql.contains("?1") { stmt.query_map(params![mark], map)? } else { stmt.query_map([], map)? };
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Своё изменение сохранённого альбома (добавлен или убран здесь).
    pub fn sync_record_saved_release(&self, uid: &str, data: &str, deleted: bool, updated_at: i64) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO sync_saved_releases (uid, data, deleted, updated_at) VALUES (?1, ?2, ?3, ?4)",
            params![uid, data, i64::from(deleted), updated_at],
        )?;
        Ok(())
    }

    /// Сохранённый альбом с сервера: если новее своего. При равном времени удаление побеждает.
    pub fn sync_apply_saved_release(&self, uid: &str, data: &str, deleted: bool, updated_at: i64) -> Result<ApplyOutcome> {
        let local: Option<(i64, bool)> = self
            .conn
            .query_row("SELECT updated_at, deleted FROM sync_saved_releases WHERE uid = ?1", params![uid], |r| {
                Ok((r.get(0)?, r.get::<_, i64>(1)? != 0))
            })
            .optional()?;
        if let Some((at, was_deleted)) = local
            && (at > updated_at || (at == updated_at && (was_deleted || !deleted)))
        {
            return Ok(ApplyOutcome::Skipped);
        }
        if local.is_none() && deleted {
            return Ok(ApplyOutcome::Skipped);
        }
        self.sync_record_saved_release(uid, data, deleted, updated_at)?;
        Ok(ApplyOutcome::Changed)
    }

    /// Записи без единой копии, для которых ищется копия в сетевых источниках: пришедшие синхронизацией
    /// и те, что стоят в избранном или добавлены в плейлист, а их файл на этом компьютере уже удалён
    /// (такую запись добавляют и с телефона). Строки импорта из файла не берём: у них свой отчёт.
    /// Не чаще раза в `retry_ms` на запись. Источник записи после обогащения имеет вид `tags=…;cover=…`.
    pub fn sync_recordings_needing_copy(&self, now_ms: i64, retry_ms: i64, limit: usize) -> Result<Vec<RecordingId>> {
        let mut stmt = self.conn.prepare(
            "SELECT r.id FROM recordings r
             WHERE (r.metadata_origin = 'import:sync' OR r.metadata_origin LIKE 'tags=import:sync%'
                    OR EXISTS (SELECT 1 FROM playlist_items p WHERE p.recording_id = r.id AND p.source_key IS NULL)
                    OR (r.metadata_origin NOT LIKE 'import:%' AND r.metadata_origin NOT LIKE 'tags=import:%'
                        AND EXISTS (SELECT 1 FROM favorites f WHERE f.recording_id = r.id)))
               AND NOT EXISTS (SELECT 1 FROM audio_candidates c WHERE c.recording_id = r.id)
               AND NOT EXISTS (SELECT 1 FROM sync_copy_attempts a WHERE a.recording_id = r.id AND a.tried_at > ?1)
             ORDER BY EXISTS (SELECT 1 FROM favorites f WHERE f.recording_id = r.id) DESC, r.id
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![now_ms - retry_ms, i64::try_from(limit).unwrap_or(i64::MAX)], |r| {
            Ok(RecordingId(r.get(0)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Найденная копия уже принадлежит другой записи (тот же трек сохранён раньше): строки плейлистов,
    /// оставшиеся без копии, переходят на неё. Возвращает число изменённых строк.
    pub fn relink_playlist_items(&mut self, from: RecordingId, to: RecordingId, candidate: CandidateId) -> Result<usize> {
        let ids: Vec<i64> = {
            let mut stmt = self.conn.prepare("SELECT id FROM playlist_items WHERE recording_id = ?1 AND source_key IS NULL")?;
            let rows = stmt.query_map(params![from.0], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        for id in &ids {
            self.set_playlist_item_recording(core_model::PlaylistItemId(*id), to, Some(candidate))?;
        }
        Ok(ids.len())
    }

    pub fn sync_mark_copy_tried(&self, id: RecordingId, at: i64) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO sync_copy_attempts (recording_id, tried_at) VALUES (?1, ?2)",
            params![id.0, at],
        )?;
        Ok(())
    }
}
