//! Слой хранения фонотеки: SQLite (rusqlite, bundled) + FTS5.
//! PRAGMA и схема, миграции через `PRAGMA user_version`.
//! Синхронный API: вызывается из потока-актора ядра, поэтому записи принимают `&mut self`.

mod cache;
mod library;
mod playlists;
mod radio;
mod remote;
mod schema;
mod smart;
mod stats;
mod profile;
mod sync;
mod home;
mod mixes;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_smart;
#[cfg(test)]
mod tests_stats;
#[cfg(test)]
mod tests_profile;
#[cfg(test)]
mod tests_playlists;
#[cfg(test)]
mod tests_cache;
#[cfg(test)]
mod tests_identity;
#[cfg(test)]
mod tests_sync;
#[cfg(test)]
mod tests_sync_apply;
#[cfg(test)]
mod tests_stability;

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use core_model::{
    AlbumRow, ArtistRow, CandidateId, CoverKey, LibraryTrackRow, QueueEntryId, RecordingId, ScannedTrack,
};
use rusqlite::{Connection, OptionalExtension, named_params, params};

pub use mixes::{MixListen, MixTrackRow};
pub use library::{HistoryDump, LocalFileInfo, TrackRef, OPENED_ROOT, PROVIDER_OPENED};
pub use cache::{CacheStatus, CacheTier, CacheTotals, CachedAsset, NewCachedAsset};
pub use playlists::{
    MatchPoolEntry, NewPlaylistItem, PlaylistItemRecord, TrackMapping, match_status,
};
pub use remote::{CandidateRow, NewRemoteCandidate, NewRemoteRecording, PromotedRecording};
pub use schema::SCHEMA_VERSION;
pub use sync::{
    ApplyOutcome, SYNCED_PREFIXES, SYNCED_SETTINGS, SyncFavorite, SyncHistory, SyncItem, SyncPlaylist, SyncRecording,
    SyncSavedRelease, SyncSetting, SyncTombstone, is_shared_state, is_synced_setting,
};

/// ReplayGain-теги записи из `recordings`. Gain в дБ, peak линейный (как в тегах).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ReplayGainTags {
    pub track_gain_db: Option<f64>,
    pub track_peak: Option<f64>,
    pub album_gain_db: Option<f64>,
    pub album_peak: Option<f64>,
}

/// Элемент очереди: (entry_id, recording_id, выбранный кандидат).
pub type QueueItem = (QueueEntryId, RecordingId, Option<CandidateId>);

/// Поля записи, нужные обогащению (название, исполнитель, длительность, ISRC, MBID, обложка).
#[derive(Debug, Clone, PartialEq)]
pub struct RecordingMeta {
    pub recording_id: RecordingId,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: Option<u64>,
    pub isrc: Option<String>,
    pub mb_recording_id: Option<String>,
    pub cover_key: Option<String>,
    /// Обложка — миниатюра из выдачи поиска: обогащение ищет настоящую и заменяет её.
    pub cover_provisional: bool,
}

/// Текст песни из таблицы `lyrics`. Все поля пустые — негативный результат («текста нет»).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricsRow {
    pub plain: Option<String>,
    /// Сырой LRC; разбирается в ядре.
    pub synced: Option<String>,
    pub instrumental: bool,
    pub source: String,
    pub fetched_at_ms: i64,
}

/// Запись кеша ответа сервиса.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheEntry {
    /// Сериализованный JSON результата.
    pub body: String,
    pub fetched_at_ms: i64,
}

/// Строка истории: трек фонотеки, момент начала прослушивания (UTC, мс) и сколько прослушано (мс).
#[derive(Debug, Clone)]
pub struct HistoryRow {
    pub track: LibraryTrackRow,
    pub played_at_ms: i64,
    pub listened_ms: i64,
    pub completed: bool,
}

/// Страница исполнителя: альбомы и треки (см. `Db::artist_detail`).
#[derive(Debug, Clone, Default)]
pub struct ArtistPage {
    pub albums: Vec<AlbumRow>,
    pub tracks: Vec<LibraryTrackRow>,
}

/// Ошибки слоя хранения.
#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("ошибка SQLite: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("{0}")]
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, StorageError>;

/// PRAGMA соединения. Применяются при каждом открытии соединения.
const PRAGMAS: &str = "
    PRAGMA journal_mode = WAL;
    PRAGMA synchronous = NORMAL;
    PRAGMA foreign_keys = ON;
    PRAGMA temp_store = MEMORY;
    PRAGMA cache_size = -8000;
    PRAGMA mmap_size = 0;
    PRAGMA busy_timeout = 3000;
";

/// Ответы старше этого срока в `metadata_cache` больше не читаются (`phono_core::enrich::CACHE_TTL_MS`,
/// 30 дней) — их можно удалять. Предел по числу строк не годится: негативный кеш большой фонотеки
/// (обложка не найдена) вытеснялся бы раньше срока, и сервисы опрашивались бы заново.
const METADATA_CACHE_TTL_MS: i64 = 30 * 24 * 3600 * 1000;
/// Устаревшие ответы удаляются раз в столько записей в кеш (не сканировать таблицу на каждой).
const METADATA_CACHE_PRUNE_EVERY: u32 = 500;

const PROVIDER_LOCAL: &str = "local";
const PROVIDER_LOCAL_NAME: &str = "Локально";
const METADATA_ORIGIN_LOCAL: &str = "LocalFileTags";
/// В схеме `local_files.mtime_ns`, а в API миллисекунды: переводим на границе.
const NS_PER_MS: i64 = 1_000_000;
/// Схема не содержит колонки «активный элемент очереди», поэтому храним в `kv_settings`.
const KV_ACTIVE_QUEUE_ENTRY: &str = "play_queue.active_entry_id";
/// Группа исполнителя: `album_artist`, если задан, иначе `artist_display` (см. `Db::list_artists`).
const ARTIST_KEY: &str = "COALESCE(NULLIF(r.album_artist, ''), r.artist_display)";
/// Имя, которое сканер пишет для файлов без тега исполнителя (`providers::local::UNKNOWN_ARTIST`).
const UNKNOWN_ARTIST: &str = "Неизвестный исполнитель";

/// Источник обложки «миниатюра из выдачи поиска» (поле `cover` в `metadata_origin`). Такая обложка
/// временная: обложка из сети (обогащение) её заменяет, см. [`Db::set_recording_cover`].
pub const SEARCH_COVER_SOURCE: &str = "search";

/// Обложка записи взята из выдачи поиска (её можно заменить найденной в сети).
fn is_search_cover(origin: &str) -> bool {
    origin_pairs(origin).iter().any(|(k, v)| k == "cover" && v == SEARCH_COVER_SOURCE)
}

fn is_unknown_artist(name: &str) -> bool {
    name == UNKNOWN_ARTIST
}

/// Колонки строки фонотеки; порядок должен совпадать с `row_to_track`.
const TRACK_COLUMNS: &str = "r.id, c.id, r.title, r.artist_display, r.album_title, \
     r.duration_ms, r.cover_key, f.recording_id IS NOT NULL, r.rating, r.year, r.disc_no, r.track_no, r.created_at, \
     (SELECT COUNT(*) FROM play_history ph WHERE ph.recording_id = r.id) AS plays";
/// В фонотеку попадают записи с локальным кандидатом; избранное подтягивается LEFT JOIN.
const TRACK_JOINS: &str = "JOIN audio_candidates c ON c.recording_id = r.id AND c.provider_id = 'local' \
     LEFT JOIN favorites f ON f.recording_id = r.id";
/// Коллекция — фонотека плюс сетевые записи из избранного и плейлистов. Кандидат тот же, что в
/// `list_favorites`: локальный, иначе первый сохранённый. Используется с [`COLLECTION_FILTER`].
const COLLECTION_JOINS: &str = "JOIN audio_candidates c ON c.id = COALESCE(
     (SELECT c2.id FROM audio_candidates c2 WHERE c2.recording_id = r.id AND c2.provider_id = 'local'
      ORDER BY c2.id LIMIT 1),
     (SELECT MIN(c3.id) FROM audio_candidates c3 WHERE c3.recording_id = r.id))
     LEFT JOIN favorites f ON f.recording_id = r.id";
/// Трек в коллекции: локальный файл, или запись в избранном, или в каком-либо плейлисте. Просто
/// закешированные или прослушанные онлайн-треки (без избранного и плейлистов) сюда не попадают.
const COLLECTION_FILTER: &str = "(c.provider_id = 'local'
     OR r.id IN (SELECT recording_id FROM favorites)
     OR r.id IN (SELECT recording_id FROM playlist_items))";

pub struct Db {
    conn: Connection,
    /// Кеш `count_tracks`. Сбрасывается во всех методах, которые меняют локальные файлы
    /// (`upsert_local_tracks`, `remove_local_files_not_in`, `remove_root`).
    track_count: Cell<Option<u32>>,
    /// Записей в `metadata_cache` с последней чистки устаревших ответов (см. `cache_put`).
    cache_puts: Cell<u32>,
}

impl Db {
    /// Открывает (или создаёт) файл БД, применяет PRAGMA и миграции.
    pub fn open(path: &Path) -> Result<Self> {
        Self::init(Connection::open(path)?)
    }

    /// БД в памяти — для тестов.
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    /// Сколько строк изменено через это соединение с его открытия: число то же — ничего не писали.
    pub fn change_count(&self) -> u64 {
        self.conn.total_changes()
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(PRAGMAS)?;
        let mut db = Self { conn, track_count: Cell::new(None), cache_puts: Cell::new(0) };
        db.migrate()?;
        Ok(db)
    }

    /// Применяет недостающие миграции; каждая — в своей транзакции вместе с обновлением `user_version`.
    fn migrate(&mut self) -> Result<()> {
        let current: i64 = self
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))?;
        if current > SCHEMA_VERSION {
            return Err(StorageError::Invalid(format!(
                "версия БД {current} новее поддерживаемой {SCHEMA_VERSION}"
            )));
        }
        for (idx, sql) in schema::MIGRATIONS.iter().enumerate() {
            let version = idx as i64 + 1;
            if version <= current {
                continue;
            }
            let tx = self.conn.transaction()?;
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", version)?;
            tx.commit()?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Корни локальной библиотеки
    // ------------------------------------------------------------------

    /// Добавляет корень. Повторный вызов с тем же путём — no-op.
    pub fn add_root(&self, path: &str) -> Result<()> {
        // Та же папка под другой записью (регистр, `/` вместо `\`, хвостовой слеш) — уже в списке.
        if find_root_id(&self.conn, path)?.is_some() {
            return Ok(());
        }
        self.conn.execute(
            "INSERT OR IGNORE INTO local_library_roots (root_path) VALUES (?1)",
            params![path],
        )?;
        Ok(())
    }

    /// Удаляет корень вместе с его локальными файлами. Записи, оставшиеся без источников, тоже удаляются.
    pub fn remove_root(&mut self, path: &str) -> Result<()> {
        self.track_count.set(None);
        let tx = self.conn.transaction()?;
        if let Some(root_id) = find_root_id(&tx, path)? {
            delete_local_files(&tx, root_id, &HashSet::new())?;
            tx.execute(
                "DELETE FROM local_library_roots WHERE id = ?1",
                params![root_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_roots(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT root_path FROM local_library_roots WHERE enabled = 1 ORDER BY root_path")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let roots = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(roots)
    }

    // ------------------------------------------------------------------
    // Локальные файлы
    // ------------------------------------------------------------------

    /// Файлы корня для инкрементального сканирования: путь → (размер, mtime в мс).
    pub fn known_local_files(&self, root: &str) -> Result<HashMap<String, (u64, i64)>> {
        let Some(root_id) = find_root_id(&self.conn, root)? else {
            return Ok(HashMap::new());
        };
        let mut stmt = self.conn.prepare_cached(
            "SELECT lf.abs_path, lf.file_size, lf.mtime_ns
             FROM local_files lf
             WHERE lf.root_id = ?1",
        )?;
        let rows = stmt.query_map(params![root_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let (path, size, mtime_ns) = row?;
            map.insert(path, (size as u64, mtime_ns / NS_PER_MS));
        }
        Ok(map)
    }

    /// Создаёт или обновляет один файл (в собственной транзакции).
    pub fn upsert_local_track(
        &mut self,
        root: &str,
        track: &ScannedTrack,
    ) -> Result<(RecordingId, CandidateId)> {
        let mut out = self.upsert_local_tracks(root, std::slice::from_ref(track))?;
        Ok(out.remove(0))
    }

    /// Запись, которой принадлежит кандидат.
    pub fn recording_for_candidate(&self, candidate: CandidateId) -> Result<Option<RecordingId>> {
        let id = self
            .conn
            .query_row(
                "SELECT recording_id FROM audio_candidates WHERE id = ?1",
                params![candidate.0],
                |r| r.get(0),
            )
            .optional()?;
        Ok(id.map(RecordingId))
    }

    /// Создаёт запись и один кандидат удалённого источника (без локального файла). Нужен для очереди и
    /// кеша: `cached_assets` ссылается на кандидата. Единый поиск создаёт записи своим путём.
    pub fn insert_remote_candidate(
        &mut self,
        title: &str,
        artist: &str,
        duration_ms: Option<u64>,
        provider_id: &str,
        external_id: &str,
    ) -> Result<(RecordingId, CandidateId)> {
        let now = now_ms();
        let (name, downloadable) = remote::provider_defaults(provider_id);
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO recordings (title, title_norm, artist_display, artist_norm, duration_ms,
                 metadata_origin, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'ExternalAdapter', ?6, ?6)",
            params![
                title,
                normalize(title),
                artist,
                normalize(artist),
                duration_ms.map(|d| i64::try_from(d).unwrap_or(i64::MAX)),
                now,
            ],
        )?;
        let recording_id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO audio_candidates (recording_id, provider_id, provider_display_name, external_id,
                 metadata_origin, download_allowed, stream_allowed, external_url, last_checked_at)
             VALUES (?1, ?2, ?3, ?4, 'ExternalAdapter', ?5, 1, ?6, ?7)",
            params![
                recording_id,
                provider_id,
                name,
                external_id,
                i64::from(downloadable),
                remote::track_page(provider_id, external_id),
                now
            ],
        )?;
        let candidate_id = tx.last_insert_rowid();
        tx.commit()?;
        Ok((RecordingId(recording_id), CandidateId(candidate_id)))
    }

    /// Пакетное создание/обновление файлов одной транзакцией (для сканирования библиотеки).
    /// Ключ — путь файла: повторный вызов с тем же путём обновляет строки, а не дублирует их.
    pub fn upsert_local_tracks(
        &mut self,
        root: &str,
        tracks: &[ScannedTrack],
    ) -> Result<Vec<(RecordingId, CandidateId)>> {
        self.track_count.set(None);
        let tx = self.conn.transaction()?;
        let root_id = find_root_id(&tx, root)?.ok_or_else(|| {
            StorageError::Invalid(format!("корень не зарегистрирован: {root}"))
        })?;
        let now = now_ms();
        let mut out = Vec::with_capacity(tracks.len());
        // Файл, открытый снаружи (скрытый корень), не входит в фонотеку: у кандидата свой провайдер.
        // Если позже его папку добавили в фонотеку, кандидат снова становится локальным.
        let provider = if root == library::OPENED_ROOT { library::PROVIDER_OPENED } else { PROVIDER_LOCAL };
        for track in tracks {
            let ids = upsert_one(&tx, root_id, track, now)?;
            tx.prepare_cached(
                "UPDATE audio_candidates SET provider_id = ?2
                 WHERE id = ?1 AND provider_id IN ('local', 'opened') AND provider_id <> ?2",
            )?
            .execute(params![ids.1.0, provider])?;
            out.push(ids);
        }
        tx.commit()?;
        Ok(out)
    }

    /// Удаляет файлы корня, которых нет в `seen_paths`. Возвращает число удалённых файлов.
    pub fn remove_local_files_not_in(
        &mut self,
        root: &str,
        seen_paths: &HashSet<String>,
    ) -> Result<u32> {
        self.track_count.set(None);
        let tx = self.conn.transaction()?;
        let removed = match find_root_id(&tx, root)? {
            Some(root_id) => delete_local_files(&tx, root_id, seen_paths)?,
            None => 0,
        };
        tx.commit()?;
        Ok(removed)
    }

    /// Абсолютный путь локального файла для кандидата (None, если кандидат не локальный).
    pub fn local_path_for_candidate(&self, candidate: CandidateId) -> Result<Option<String>> {
        let path = self
            .conn
            .query_row(
                "SELECT abs_path FROM local_files WHERE candidate_id = ?1",
                params![candidate.0],
                |r| r.get(0),
            )
            .optional()?;
        Ok(path)
    }

    // ------------------------------------------------------------------
    // Просмотр и поиск
    // ------------------------------------------------------------------

    /// Число треков фонотеки.
    pub fn count_tracks(&self) -> Result<u32> {
        if let Some(n) = self.track_count.get() {
            return Ok(n);
        }
        // Каждый локальный файл создаёт свою запись и свой локальный кандидат (`upsert_one`), поэтому
        // число локальных кандидатов равно числу записей фонотеки. Считаем по индексу провайдера:
        // запрос по записям с EXISTS или JOIN + DISTINCT на 50k строк заметно медленнее.
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM audio_candidates WHERE provider_id = 'local'",
            [],
            |r| r.get(0),
        )?;
        let n = u32::try_from(n).unwrap_or(u32::MAX);
        self.track_count.set(Some(n));
        Ok(n)
    }

    /// Страница фонотеки, отсортированная по исполнителю, альбому, диску, номеру трека и названию.
    pub fn list_tracks(&self, offset: u32, limit: u32) -> Result<Vec<LibraryTrackRow>> {
        // CROSS JOIN фиксирует порядок соединения: записи идут по индексу idx_recordings_browse,
        // и сортировка не нужна. Без него планировщик начинает с кандидатов и сортирует временной таблицей.
        let sql = format!(
            "SELECT {TRACK_COLUMNS} FROM recordings r CROSS JOIN audio_candidates c ON c.recording_id = r.id AND c.provider_id = 'local'
             LEFT JOIN favorites f ON f.recording_id = r.id
             ORDER BY r.artist_norm, r.album_title, r.disc_no, r.track_no, r.title_norm, r.id
             LIMIT ?1 OFFSET ?2"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![i64::from(limit), i64::from(offset)], row_to_track)?;
        let tracks = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(tracks)
    }

    /// Значения ReplayGain записи (`recordings.rg_*`). None, если записи нет.
    /// Отсутствующие значения приходят как None.
    pub fn replaygain_for_recording(&self, id: RecordingId) -> Result<Option<ReplayGainTags>> {
        let tags = self
            .conn
            .query_row(
                "SELECT rg_track_gain, rg_track_peak, rg_album_gain, rg_album_peak
                 FROM recordings WHERE id = ?1",
                params![id.0],
                |r| {
                    Ok(ReplayGainTags {
                        track_gain_db: r.get(0)?,
                        track_peak: r.get(1)?,
                        album_gain_db: r.get(2)?,
                        album_peak: r.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(tags)
    }

    /// Строка фонотеки для одной записи (None, если записи нет или у неё нет локального файла).
    pub fn track_for_recording(&self, id: RecordingId) -> Result<Option<LibraryTrackRow>> {
        let sql = format!("SELECT {TRACK_COLUMNS} FROM recordings r {TRACK_JOINS} WHERE r.id = ?1");
        let row = self
            .conn
            .query_row(&sql, params![id.0], row_to_track)
            .optional()?;
        Ok(row)
    }

    /// Пакетный вариант [`Db::track_for_recording`]: строки фонотеки для набора записей. Записи без
    /// локального файла в результат не попадают (как у одиночного запроса). Запросы — чанками по
    /// [`ID_CHUNK`], чтобы не упереться в лимит параметров SQLite.
    pub fn tracks_for_recordings(&self, ids: &[RecordingId]) -> Result<HashMap<RecordingId, LibraryTrackRow>> {
        let mut out = HashMap::with_capacity(ids.len());
        for chunk in ids.chunks(ID_CHUNK) {
            let sql = format!(
                "SELECT {TRACK_COLUMNS} FROM recordings r {TRACK_JOINS}
                 WHERE r.id IN ({}) ORDER BY r.id, c.id",
                id_list(chunk)
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map([], row_to_track)?;
            for row in rows {
                let track = row?;
                out.entry(track.recording_id).or_insert(track);
            }
        }
        Ok(out)
    }

    /// Полнотекстовый поиск (FTS5, префиксный, bm25). Пустой запрос даёт пустой результат.
    pub fn search(&self, query: &str, limit: u32) -> Result<Vec<LibraryTrackRow>> {
        let Some(match_expr) = fts_match_expr(query) else {
            return Ok(Vec::new());
        };
        let sql = format!(
            "SELECT {TRACK_COLUMNS} FROM recordings_fts
             JOIN recordings r ON r.id = recordings_fts.rowid {TRACK_JOINS}
             WHERE recordings_fts MATCH ?1
             ORDER BY bm25(recordings_fts, 10.0, 5.0, 2.0, 1.0)
             LIMIT ?2"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![match_expr, i64::from(limit)], row_to_track)?;
        let tracks = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(tracks)
    }

    // ------------------------------------------------------------------
    // Исполнители
    // ------------------------------------------------------------------

    /// Список исполнителей коллекции: фонотека и сетевые записи из избранного или плейлистов.
    /// Просто закешированные или прослушанные онлайн-треки в список не входят.
    ///
    /// Правило группировки: исполнитель = `album_artist`, если он задан, иначе `artist_display`
    /// (значения сравниваются точно, регистр не сворачивается). Треки без тега исполнителя
    /// сканер записывает как «Неизвестный исполнитель»: эта группа идёт последней.
    /// Сортировка — по названию без учёта регистра. Обложка — из самой свежей записи с обложкой.
    pub fn list_artists(&self) -> Result<Vec<ArtistRow>> {
        let sql = format!(
            "SELECT {ARTIST_KEY}, r.album_title, r.cover_key FROM recordings r {COLLECTION_JOINS}
             WHERE {COLLECTION_FILTER}
             ORDER BY r.updated_at DESC, r.id DESC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?))
        })?;

        // Порядок строк — от свежих к старым, поэтому первая встреченная обложка и есть самая свежая.
        let mut groups: HashMap<String, (u32, HashSet<String>, Option<CoverKey>)> = HashMap::new();
        for row in rows {
            let (name, album, cover) = row?;
            let group = groups.entry(name).or_insert_with(|| (0, HashSet::new(), None));
            group.0 += 1;
            if !album.is_empty() {
                group.1.insert(album);
            }
            if group.2.is_none() {
                group.2 = cover.map(CoverKey);
            }
        }
        // Счётчики — только коллекция, а не каталог Deezer: каталог под тем же именем бывает чужим
        // или склеенным из нескольких артистов, и «90 треков» при одном скачанном вводят в заблуждение.
        let mut artists: Vec<ArtistRow> = groups
            .into_iter()
            .map(|(name, (track_count, albums, cover_key))| ArtistRow {
                album_count: u32::try_from(albums.len()).unwrap_or(u32::MAX),
                track_count,
                name,
                cover_key,
            })
            .collect();
        artists.sort_by(|a, b| {
            is_unknown_artist(&a.name)
                .cmp(&is_unknown_artist(&b.name))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(artists)
    }

    /// Страница исполнителя: треки коллекции группы `name` (порядок как у списка «Треки», без дублей
    /// записей; сетевые — из избранного или плейлистов) и альбомы, собранные из этих треков в порядке
    /// их первого появления.
    pub fn artist_detail(&self, name: &str) -> Result<ArtistPage> {
        let sql = format!(
            "SELECT {TRACK_COLUMNS}, c.provider_id, c.provider_display_name
             FROM recordings r {COLLECTION_JOINS}
             WHERE {ARTIST_KEY} = ?1 AND {COLLECTION_FILTER}
             ORDER BY r.album_title, r.disc_no, r.track_no, r.title_norm, r.id"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![name], row_to_collection_track)?;
        let mut seen = HashSet::new();
        let mut tracks = Vec::new();
        for row in rows {
            let track = row?;
            if seen.insert(track.recording_id.0) {
                tracks.push(track);
            }
        }

        let mut albums: Vec<AlbumRow> = Vec::new();
        let mut album_index: HashMap<String, usize> = HashMap::new();
        for t in &tracks {
            let i = *album_index.entry(t.album.clone()).or_insert_with(|| {
                albums.push(AlbumRow { title: t.album.clone(), track_count: 0, duration_ms: 0, cover_key: None });
                albums.len() - 1
            });
            let a = &mut albums[i];
            a.track_count += 1;
            a.duration_ms += u64::from(t.duration_ms.unwrap_or(0));
            if a.cover_key.is_none() {
                a.cover_key = t.cover_key.clone();
            }
        }
        Ok(ArtistPage { albums, tracks })
    }

    // ------------------------------------------------------------------
    // Избранное, история, настройки
    // ------------------------------------------------------------------

    pub fn set_favorite(&self, id: RecordingId, favorite: bool) -> Result<()> {
        if favorite {
            self.conn.execute(
                "INSERT OR IGNORE INTO favorites (recording_id, created_at) VALUES (?1, ?2)",
                params![id.0, now_ms()],
            )?;
        } else {
            self.conn.execute(
                "DELETE FROM favorites WHERE recording_id = ?1",
                params![id.0],
            )?;
        }
        Ok(())
    }

    /// Добавить несколько записей в «Избранное» одной транзакцией. Первая запись в списке
    /// получает самое позднее время (в «Избранном» она окажется выше остальных). Уже избранные
    /// не трогаются. Возвращает число добавленных.
    pub fn add_favorites(&mut self, ids: &[RecordingId]) -> Result<u32> {
        let base = now_ms();
        let n = ids.len() as i64;
        let tx = self.conn.transaction()?;
        let mut added = 0u32;
        {
            let mut stmt =
                tx.prepare_cached("INSERT OR IGNORE INTO favorites (recording_id, created_at) VALUES (?1, ?2)")?;
            for (i, id) in ids.iter().enumerate() {
                added += stmt.execute(params![id.0, base + (n - i as i64)])? as u32;
            }
        }
        tx.commit()?;
        Ok(added)
    }

    /// Переставить избранное: запись `id` встаёт на позицию `new_index` в списке «Избранного»
    /// (порядок задаёт created_at по убыванию). Времена раздаются заново по новому порядку и
    /// остаются строго убывающими; UPDATE только у строк, чьё время изменилось.
    pub fn move_favorite(&mut self, id: RecordingId, new_index: usize) -> Result<()> {
        let tx = self.conn.transaction()?;
        let rows: Vec<(i64, i64)> = {
            let mut stmt = tx.prepare(
                "SELECT recording_id, created_at FROM favorites ORDER BY created_at DESC, recording_id DESC",
            )?;
            let mapped = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            mapped.collect::<std::result::Result<Vec<_>, _>>()?
        };
        // Времена по позициям, как они были (по убыванию).
        let times: Vec<i64> = rows.iter().map(|&(_, t)| t).collect();
        let from = rows
            .iter()
            .position(|&(rid, _)| rid == id.0)
            .ok_or_else(|| StorageError::Invalid("избранное не найдено".into()))?;
        let mut pairs = rows;
        let moved = pairs.remove(from);
        pairs.insert(new_index.min(pairs.len()), moved);
        // Новые времена по позициям: исходное, если оно строго больше предыдущего, иначе предыдущее - 1.
        let mut assigned: Vec<i64> = Vec::with_capacity(times.len());
        for &t in &times {
            let v = match assigned.last() {
                Some(&prev) if t >= prev => prev - 1,
                _ => t,
            };
            assigned.push(v);
        }
        for (k, &(rid, old)) in pairs.iter().enumerate() {
            if assigned[k] != old {
                tx.execute(
                    "UPDATE favorites SET created_at = ?2 WHERE recording_id = ?1",
                    params![rid, assigned[k]],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn is_favorite(&self, id: RecordingId) -> Result<bool> {
        let yes: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM favorites WHERE recording_id = ?1)",
            params![id.0],
            |r| r.get(0),
        )?;
        Ok(yes)
    }

    /// Избранные записи (из фонотеки и из сети): сначала добавленные позже.
    pub fn list_favorites(&self) -> Result<Vec<LibraryTrackRow>> {
        // Избранными бывают и сетевые записи: кандидат — локальный, иначе первый сохранённый.
        let sql = "SELECT r.id, sel.id, r.title, r.artist_display, r.album_title, r.duration_ms, r.cover_key, 1,
                    sel.provider_id, sel.provider_display_name,
                    r.rating, r.year, r.disc_no, r.track_no, r.created_at,
                    (SELECT COUNT(*) FROM play_history ph WHERE ph.recording_id = r.id) AS plays
             FROM favorites fav
             JOIN recordings r ON r.id = fav.recording_id
             LEFT JOIN audio_candidates sel ON sel.id = COALESCE(
                 (SELECT c.id FROM audio_candidates c WHERE c.recording_id = r.id AND c.provider_id = 'local'
                  ORDER BY c.id LIMIT 1),
                 (SELECT MIN(c.id) FROM audio_candidates c WHERE c.recording_id = r.id))
             WHERE sel.id IS NOT NULL
             ORDER BY fav.created_at DESC, fav.recording_id DESC";
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| {
            let mut track = row_to_track(r)?;
            let provider: Option<String> = r.get(8)?;
            track.source = provider.filter(|p| p != "local" && p != PROVIDER_OPENED).and(r.get::<_, Option<String>>(9)?);
            Ok(track)
        })?;
        let tracks = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(tracks)
    }

    /// Последние `limit` прослушиваний, сначала новые: из фонотеки и из сети (YouTube, Deezer,
    /// Jamendo…). Копия для строки — та, что играла (`candidate_id` истории), иначе локальная,
    /// иначе первая сохранённая; записи без единой копии пропускаются.
    pub fn list_history(&self, limit: u32) -> Result<Vec<HistoryRow>> {
        let sql = "SELECT r.id, sel.id, r.title, r.artist_display, r.album_title, r.duration_ms, r.cover_key,
                    f.recording_id IS NOT NULL,
                    h.played_at, h.listened_ms, h.completed,
                    sel.provider_id, sel.provider_display_name
             FROM play_history h
             JOIN recordings r ON r.id = h.recording_id
             LEFT JOIN audio_candidates sel ON sel.id = COALESCE(
                 (SELECT c.id FROM audio_candidates c WHERE c.id = h.candidate_id AND c.recording_id = r.id),
                 (SELECT c.id FROM audio_candidates c WHERE c.recording_id = r.id AND c.provider_id = 'local'
                  ORDER BY c.id LIMIT 1),
                 (SELECT MIN(c.id) FROM audio_candidates c WHERE c.recording_id = r.id))
             LEFT JOIN favorites f ON f.recording_id = r.id
             WHERE sel.id IS NOT NULL
             ORDER BY h.played_at DESC, h.id DESC
             LIMIT ?1";
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![i64::from(limit)], |r| {
            let mut track = row_to_track(r)?;
            let provider: Option<String> = r.get(11)?;
            track.source = provider.filter(|p| p != "local" && p != PROVIDER_OPENED).and(r.get::<_, Option<String>>(12)?);
            Ok(HistoryRow {
                track,
                played_at_ms: r.get(8)?,
                listened_ms: r.get(9)?,
                completed: r.get::<_, i64>(10)? != 0,
            })
        })?;
        let history = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(history)
    }

    /// Удаляет всю историю прослушиваний (избранное не трогает).
    pub fn clear_history(&self) -> Result<()> {
        self.conn.execute("DELETE FROM play_history", [])?;
        Ok(())
    }

    /// Запись в историю прослушивания. `listened_ms` — сколько реально прослушано.
    pub fn append_history(
        &self,
        id: RecordingId,
        played_at_ms: i64,
        played_ms: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO play_history (recording_id, played_at, listened_ms, completed)
             VALUES (?1, ?2, ?3, 0)",
            params![id.0, played_at_ms, played_ms],
        )?;
        Ok(())
    }

    /// Запись в историю с играющей копией и признаком «дослушан до конца».
    pub fn append_history_full(
        &self,
        id: RecordingId,
        candidate: Option<CandidateId>,
        played_at_ms: i64,
        listened_ms: i64,
        completed: bool,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO play_history (recording_id, candidate_id, played_at, listened_ms, completed)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id.0, candidate.map(|c| c.0), played_at_ms, listened_ms, i64::from(completed)],
        )?;
        Ok(())
    }

    /// Убирает одну запись истории (по моменту начала прослушивания и записи).
    pub fn remove_history_entry(&self, id: RecordingId, played_at_ms: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM play_history WHERE recording_id = ?1 AND played_at = ?2",
            params![id.0, played_at_ms],
        )?;
        Ok(())
    }

    /// Сохраняет онлайн-счётчики исполнителя. `tracks = None` (Deezer не отдал число) оставляет прежнее
    /// значение. `true` — если сохранённые счётчики изменились.
    pub fn store_artist_online_counts(&self, name: &str, albums: u32, tracks: Option<u32>) -> Result<bool> {
        let prev: Option<(u32, Option<u32>)> = self
            .conn
            .query_row(
                "SELECT albums, tracks FROM artist_online_counts WHERE name = ?1",
                params![name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        self.conn.execute(
            "INSERT INTO artist_online_counts (name, albums, tracks, updated_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(name) DO UPDATE SET albums = excluded.albums,
                 tracks = COALESCE(excluded.tracks, artist_online_counts.tracks), updated_at = excluded.updated_at",
            params![name, albums, tracks, now_ms()],
        )?;
        let now_tracks = tracks.or(prev.and_then(|p| p.1));
        Ok(prev != Some((albums, now_tracks)))
    }

    /// Онлайн-счётчики исполнителей из кеша: ключ — имя в нижнем регистре, значение — (альбомы, треки).
    pub fn artist_online_counts(&self) -> Result<HashMap<String, (u32, u32)>> {
        let mut stmt = self.conn.prepare("SELECT name, albums, tracks FROM artist_online_counts")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, (r.get::<_, u32>(1)?, r.get::<_, Option<u32>>(2)?.unwrap_or(0))))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (name, counts) = row?;
            out.insert(name.to_lowercase(), counts);
        }
        Ok(out)
    }

    pub fn get_setting(&self, key: &str) -> Result<Option<String>> {
        let value = self
            .conn
            .query_row(
                "SELECT value FROM kv_settings WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(value)
    }

    /// Настройки, чей ключ начинается с `prefix`, по порядку ключей.
    pub fn settings_with_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare("SELECT key, value FROM kv_settings WHERE key >= ?1 AND key < ?2 ORDER BY key")?;
        let rows = stmt.query_map(params![prefix, format!("{prefix}\u{10FFFF}")], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Несколько настроек одной записью на диск.
    pub fn set_settings(&mut self, rows: &[(String, String)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        for (key, value) in rows {
            kv_set(&tx, key, value)?;
        }
        Ok(tx.commit()?)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        kv_set(&self.conn, key, value)
    }

    // ------------------------------------------------------------------
    // Метаданные из сети: кеш ответов, тексты, обложки
    // ------------------------------------------------------------------

    /// Ответ сервиса из кеша (без проверки срока — её делает ядро).
    pub fn cache_get(&self, service: &str, query_key: &str) -> Result<Option<CacheEntry>> {
        let entry = self
            .conn
            .query_row(
                "SELECT response, fetched_at FROM metadata_cache WHERE service = ?1 AND query_key = ?2",
                params![service, query_key],
                |r| Ok(CacheEntry { body: r.get(0)?, fetched_at_ms: r.get(1)? }),
            )
            .optional()?;
        Ok(entry)
    }

    /// Сохраняет ответ сервиса (перезаписывает прежний). Первая запись после открытия и затем каждая
    /// [`METADATA_CACHE_PRUNE_EVERY`]-я удаляют ответы старше [`METADATA_CACHE_TTL_MS`]: иначе таблица
    /// растёт без предела (каждый новый поисковый запрос — новая строка).
    pub fn cache_put(&self, service: &str, query_key: &str, body: &str, fetched_at_ms: i64) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO metadata_cache (service, query_key, response, fetched_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![service, query_key, body, fetched_at_ms],
        )?;
        let puts = self.cache_puts.get();
        self.cache_puts.set(if puts + 1 >= METADATA_CACHE_PRUNE_EVERY { 0 } else { puts + 1 });
        if puts == 0 {
            self.conn.execute(
                "DELETE FROM metadata_cache WHERE fetched_at < ?1",
                params![fetched_at_ms.saturating_sub(METADATA_CACHE_TTL_MS)],
            )?;
        }
        Ok(())
    }

    /// Текст песни записи, если он уже запрашивался (включая негативный результат).
    pub fn lyrics_get(&self, id: RecordingId) -> Result<Option<LyricsRow>> {
        let row = self
            .conn
            .query_row(
                "SELECT plain, synced, instrumental, source, fetched_at FROM lyrics WHERE recording_id = ?1",
                params![id.0],
                |r| {
                    Ok(LyricsRow {
                        plain: r.get(0)?,
                        synced: r.get(1)?,
                        instrumental: r.get::<_, i64>(2)? != 0,
                        source: r.get(3)?,
                        fetched_at_ms: r.get(4)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn lyrics_put(&self, id: RecordingId, row: &LyricsRow) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO lyrics (recording_id, plain, synced, instrumental, source, fetched_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id.0, row.plain, row.synced, i64::from(row.instrumental), row.source, row.fetched_at_ms],
        )?;
        Ok(())
    }

    /// Помечает все тексты устаревшими, кроме текстов источника `keep`: показываются как прежде, но при
    /// следующем проигрывании запрашиваются заново.
    pub fn lyrics_expire(&self, keep: &str) -> Result<()> {
        self.conn.execute("UPDATE lyrics SET fetched_at = 0 WHERE source <> ?1", params![keep])?;
        Ok(())
    }

    /// Данные записи для запросов обогащения. None, если записи нет.
    pub fn recording_meta(&self, id: RecordingId) -> Result<Option<RecordingMeta>> {
        let meta = self
            .conn
            .query_row(
                "SELECT id, title, artist_display, album_title, duration_ms, isrc, mb_recording_id, cover_key,
                        metadata_origin
                 FROM recordings WHERE id = ?1",
                params![id.0],
                row_to_meta,
            )
            .optional()?;
        Ok(meta)
    }

    /// Пакетный вариант [`Db::recording_meta`]: поля записей из набора (чанками по [`ID_CHUNK`]).
    pub fn recording_metas(&self, ids: &[RecordingId]) -> Result<HashMap<RecordingId, RecordingMeta>> {
        let mut out = HashMap::with_capacity(ids.len());
        for chunk in ids.chunks(ID_CHUNK) {
            let sql = format!(
                "SELECT id, title, artist_display, album_title, duration_ms, isrc, mb_recording_id, cover_key,
                        metadata_origin
                 FROM recordings WHERE id IN ({})",
                id_list(chunk)
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map([], row_to_meta)?;
            for row in rows {
                let meta = row?;
                out.insert(meta.recording_id, meta);
            }
        }
        Ok(out)
    }

    /// Страница записи на SoundCloud или YouTube (ссылка сетевого кандидата), если есть.
    pub fn recording_page_url(&self, id: RecordingId) -> Result<Option<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT external_url FROM audio_candidates
             WHERE recording_id = ?1 AND external_url IS NOT NULL AND external_url <> ''
             ORDER BY id",
        )?;
        let urls = stmt.query_map(params![id.0], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(urls.into_iter().find(|u| {
            let u = u.to_ascii_lowercase();
            u.contains("soundcloud.com/") || u.contains("youtube.com/") || u.contains("youtu.be/")
        }))
    }

    /// Первая локальная запись с id > `after` без обложки (для фонового прохода по библиотеке).
    pub fn next_recording_without_cover(&self, after: i64) -> Result<Option<RecordingId>> {
        let id = self
            .conn
            .query_row(
                "SELECT r.id FROM recordings r
                 WHERE r.id > ?1 AND (r.cover_key IS NULL OR r.cover_key = '')
                   AND EXISTS (SELECT 1 FROM audio_candidates c WHERE c.recording_id = r.id AND c.provider_id = 'local')
                 ORDER BY r.id LIMIT 1",
                params![after],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        Ok(id.map(RecordingId))
    }

    /// Значение `metadata_origin` записи (например, `tags=LocalFileTags;cover=CoverArtArchive`).
    pub fn metadata_origin(&self, id: RecordingId) -> Result<Option<String>> {
        let origin = self
            .conn
            .query_row(
                "SELECT metadata_origin FROM recordings WHERE id = ?1",
                params![id.0],
                |r| r.get(0),
            )
            .optional()?;
        Ok(origin)
    }

    /// Записывает обложку, найденную в сети. Не перезаписывает существующую (встроенную или скачанную):
    /// возвращает `false`, если у записи уже есть `cover_key` или её нет. Исключение — временная
    /// обложка из выдачи поиска ([`SEARCH_COVER_SOURCE`]): её заменяет обложка из любого другого источника.
    /// `source` — имя источника для `metadata_origin` (поле `cover`).
    pub fn set_recording_cover(
        &mut self,
        id: RecordingId,
        cover_key: &str,
        accent_rgb: u32,
        source: &str,
    ) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let current: Option<(Option<String>, String)> = tx
            .query_row(
                "SELECT cover_key, metadata_origin FROM recordings WHERE id = ?1",
                params![id.0],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((existing_key, origin)) = current else {
            return Ok(false);
        };
        let replace = existing_key.as_deref().is_some_and(|k| !k.is_empty());
        if replace && (source == SEARCH_COVER_SOURCE || !is_search_cover(&origin)) {
            return Ok(false);
        }
        let now = now_ms();
        tx.execute(
            "INSERT OR IGNORE INTO cover_assets (cover_key, accent_rgb, algo_version, total_bytes, last_accessed_at)
             VALUES (?1, ?2, 1, 0, ?3)",
            params![cover_key, i64::from(accent_rgb), now],
        )?;
        let merged = merge_origin(&origin, "cover", source);
        let changed = tx.execute(
            "UPDATE recordings SET cover_key = ?2, accent_rgb = ?3, metadata_origin = ?4, updated_at = ?5
             WHERE id = ?1 AND (?6 OR cover_key IS NULL OR cover_key = '')",
            params![id.0, cover_key, i64::from(accent_rgb), merged, now, replace],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    /// Первая локальная запись с id > `after`, которой нужен фоновый поиск: нет обложки или
    /// исполнитель неизвестен (тогда ищем, кто это, даже если обложка уже есть).
    pub fn next_recording_to_enrich(&self, after: i64) -> Result<Option<RecordingId>> {
        let id = self
            .conn
            .query_row(
                "SELECT r.id FROM recordings r
                 WHERE r.id > ?1
                   AND ((r.cover_key IS NULL OR r.cover_key = '') OR r.artist_display = ?2)
                   AND EXISTS (SELECT 1 FROM audio_candidates c WHERE c.recording_id = r.id AND c.provider_id = 'local')
                 ORDER BY r.id LIMIT 1",
                params![after, UNKNOWN_ARTIST],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        Ok(id.map(RecordingId))
    }

    /// Записывает название и исполнителя, найденные в сети, если исполнитель записи неизвестен.
    /// Теги и уже известный исполнитель не меняются. `source` попадает в `metadata_origin`
    /// (поля `title` и `artist`). FTS обновляется триггером `recordings_au`. Возвращает true, если записано.
    pub fn set_recording_identity(
        &mut self,
        id: RecordingId,
        title: &str,
        artist: &str,
        source: &str,
    ) -> Result<bool> {
        let (title, artist) = (title.trim(), artist.trim());
        if title.is_empty() || artist.is_empty() {
            return Ok(false);
        }
        let tx = self.conn.transaction()?;
        let current: Option<(String, String)> = tx
            .query_row(
                "SELECT artist_display, metadata_origin FROM recordings WHERE id = ?1",
                params![id.0],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((artist_now, origin)) = current else {
            return Ok(false);
        };
        if !is_unknown_artist(&artist_now) {
            return Ok(false);
        }
        let origin = merge_origin(&merge_origin(&origin, "title", source), "artist", source);
        let changed = tx.execute(
            "UPDATE recordings SET title = :title, title_norm = :title_norm,
                artist_display = :artist, artist_norm = :artist_norm,
                metadata_origin = :origin, updated_at = :now
             WHERE id = :id AND artist_display = :unknown",
            named_params! {
                ":title": title,
                ":title_norm": normalize(title),
                ":artist": artist,
                ":artist_norm": normalize(artist),
                ":origin": origin,
                ":now": now_ms(),
                ":id": id.0,
                ":unknown": UNKNOWN_ARTIST,
            },
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    /// Дописывает MBID записи MusicBrainz и ISRC, если их ещё нет (уже известные значения не меняются).
    pub fn set_matched_ids(&self, id: RecordingId, mb_recording_id: Option<&str>, isrc: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE recordings SET mb_recording_id = COALESCE(mb_recording_id, ?2), isrc = COALESCE(isrc, ?3)
             WHERE id = ?1",
            params![id.0, mb_recording_id, isrc],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // Очередь воспроизведения
    // ------------------------------------------------------------------

    /// Полностью заменяет очередь (одна транзакция). `entry_id` сохраняются как есть.
    /// `active` пишется в `kv_settings`; None удаляет его.
    pub fn save_queue(&mut self, entries: &[QueueItem], active: Option<QueueEntryId>) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM play_queue", [])?;
        let now = now_ms();
        {
            let mut insert = tx.prepare_cached(
                "INSERT INTO play_queue (entry_id, position, recording_id, selected_candidate_id, added_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for (pos, &(entry, recording, candidate)) in entries.iter().enumerate() {
                let entry_id = i64::try_from(entry.0)
                    .map_err(|_| StorageError::Invalid(format!("entry_id вне диапазона: {}", entry.0)))?;
                if recording.0 <= 0 {
                    return Err(StorageError::Invalid(format!(
                        "в очередь нельзя сохранить временную запись {}",
                        recording.0
                    )));
                }
                if candidate.is_some_and(|c| c.0 <= 0) {
                    return Err(StorageError::Invalid(
                        "в очередь нельзя сохранить временного кандидата".into(),
                    ));
                }
                insert.execute(params![
                    entry_id,
                    pos as i64,
                    recording.0,
                    candidate.map(|c| c.0),
                    now
                ])?;
            }
        }
        match active {
            Some(entry) => kv_set(&tx, KV_ACTIVE_QUEUE_ENTRY, &entry.0.to_string())?,
            None => {
                tx.execute(
                    "DELETE FROM kv_settings WHERE key = ?1",
                    params![KV_ACTIVE_QUEUE_ENTRY],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Загружает очередь в порядке `position` и активный `entry_id` (если он есть в очереди).
    pub fn load_queue(&self) -> Result<(Vec<QueueItem>, Option<QueueEntryId>)> {
        let mut stmt = self.conn.prepare(
            "SELECT entry_id, recording_id, selected_candidate_id
             FROM play_queue ORDER BY position, entry_id",
        )?;
        let rows = stmt.query_map([], |r| {
            let entry: i64 = r.get(0)?;
            let recording: i64 = r.get(1)?;
            let candidate: Option<i64> = r.get(2)?;
            Ok((
                QueueEntryId(entry as u64),
                RecordingId(recording),
                candidate.map(CandidateId),
            ))
        })?;
        let entries = rows.collect::<rusqlite::Result<Vec<_>>>()?;

        let active = self
            .get_setting(KV_ACTIVE_QUEUE_ENTRY)?
            .and_then(|s| s.parse::<u64>().ok())
            .map(QueueEntryId)
            .filter(|id| entries.iter().any(|(e, _, _)| e == id));
        Ok((entries, active))
    }
}

// ----------------------------------------------------------------------
// Внутренние помощники
// ----------------------------------------------------------------------

/// Ключ сравнения пути папки. В Windows регистр и разделители `\`/`/` не значат, хвостовой слеш лишний.
/// Путь в БД хранится и показывается как был введён; ключ нужен только для поиска и сравнения.
fn root_key(path: &str) -> String {
    let mut key = path.replace('/', "\\").to_lowercase();
    while key.len() > 3 && key.ends_with('\\') {
        key.pop();
    }
    key
}

/// Корень по пути. Точное совпадение важнее совпадения по ключу (на случай старых дублей).
fn find_root_id(conn: &Connection, root: &str) -> rusqlite::Result<Option<i64>> {
    let key = root_key(root);
    let mut stmt = conn.prepare_cached("SELECT id, root_path FROM local_library_roots ORDER BY id")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    let mut by_key = None;
    for row in rows {
        let (id, path) = row?;
        if path == root {
            return Ok(Some(id));
        }
        if by_key.is_none() && root_key(&path) == key {
            by_key = Some(id);
        }
    }
    Ok(by_key)
}

fn kv_set(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO kv_settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Создаёт или обновляет один файл внутри открытой транзакции.
fn upsert_one(
    conn: &Connection,
    root_id: i64,
    t: &ScannedTrack,
    now: i64,
) -> Result<(RecordingId, CandidateId)> {
    let existing: Option<(i64, i64)> = conn
        .prepare_cached(
            "SELECT lf.candidate_id, ac.recording_id
             FROM local_files lf
             JOIN audio_candidates ac ON ac.id = lf.candidate_id
             WHERE lf.abs_path = ?1",
        )?
        .query_row(params![t.path], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;

    // cover_key — внешний ключ: строка cover_assets должна существовать до записи recordings.
    let cover_key: Option<&str> = t.cover_key.as_ref().map(|k| k.0.as_str());
    if let Some(key) = cover_key {
        conn.prepare_cached(
            "INSERT OR IGNORE INTO cover_assets
                (cover_key, accent_rgb, algo_version, total_bytes, last_accessed_at)
             VALUES (?1, ?2, 1, 0, ?3)",
        )?
        .execute(params![key, i64::from(t.accent_rgb.unwrap_or(0)), now])?;
    }

    let title = if t.title.trim().is_empty() {
        file_stem(&t.path)
    } else {
        t.title.clone()
    };
    let title_norm = normalize(&title);
    let artist_norm = normalize(&t.artist);
    let duration_ms = t.duration_ms.map(i64::from);
    let track_no = t.track_no.map(i64::from);
    let disc_no = t.disc_no.map(i64::from);
    let year = t.year.map(i64::from);
    let accent_rgb = t.accent_rgb.map(i64::from);
    let size = t.size_bytes as i64;
    let mtime_ns = t.mtime_ms.saturating_mul(NS_PER_MS);
    let codec = t.codec.as_deref();
    let bitrate = t.bitrate_kbps.map(i64::from);
    let sample_rate = t.sample_rate_hz.map(i64::from);

    let (recording_id, candidate_id) = match existing {
        Some((candidate_id, recording_id)) => {
            let (old_title, old_artist, old_origin): (String, String, String) = conn
                .prepare_cached("SELECT title, artist_display, metadata_origin FROM recordings WHERE id = ?1")?
                .query_row(params![recording_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            // Название и исполнитель, определённые по сети (origin `title=`/`artist=`), сохраняются при
            // пересканировании, пока у файла нет собственных тегов этого поля. Теги побеждают и сбрасывают origin.
            let keep_title = title_untagged(t) && origin_has_network_value(&old_origin, "title");
            let keep_artist = artist_untagged(t) && origin_has_network_value(&old_origin, "artist");
            let (title, title_norm) = if keep_title {
                (old_title.clone(), normalize(&old_title))
            } else {
                (title, title_norm)
            };
            let (artist_display, artist_norm) = if keep_artist {
                (old_artist.clone(), normalize(&old_artist))
            } else {
                (t.artist.clone(), artist_norm)
            };
            let mut origin = old_origin;
            if !keep_title {
                origin = origin_without(&origin, "title");
            }
            if !keep_artist {
                origin = origin_without(&origin, "artist");
            }
            // Встроенная обложка файла заменяет прежнюю (в т.ч. из поиска): её маркер `cover=` уходит,
            // иначе фоновое обогащение сочтёт обложку поисковой и перетрёт её сетевой.
            if cover_key.is_some() {
                origin = origin_without(&origin, "cover");
            }

            conn.prepare_cached(
                "UPDATE recordings SET
                    title = :title, title_norm = :title_norm,
                    artist_display = :artist_display, artist_norm = :artist_norm,
                    metadata_origin = :origin,
                    album_title = :album_title, album_artist = :album_artist,
                    track_no = :track_no, disc_no = :disc_no, year = :year, genre = :genre,
                    duration_ms = :duration_ms, isrc = COALESCE(:isrc, isrc),
                    mb_recording_id = COALESCE(:mb_recording_id, mb_recording_id),
                    cover_key = CASE
                        WHEN :cover_key IS NOT NULL THEN :cover_key
                        WHEN metadata_origin LIKE '%cover=%' THEN cover_key
                        ELSE NULL END,
                    accent_rgb = CASE
                        WHEN :cover_key IS NOT NULL THEN :accent_rgb
                        WHEN metadata_origin LIKE '%cover=%' THEN accent_rgb
                        ELSE NULL END,
                    rg_track_gain = :rg_track_gain, rg_track_peak = :rg_track_peak,
                    rg_album_gain = :rg_album_gain, rg_album_peak = :rg_album_peak,
                    updated_at = :now
                 WHERE id = :id",
            )?
            .execute(named_params! {
                ":title": title,
                ":title_norm": title_norm,
                ":artist_display": artist_display,
                ":artist_norm": artist_norm,
                ":origin": origin,
                ":album_title": t.album,
                ":album_artist": t.album_artist,
                ":track_no": track_no,
                ":disc_no": disc_no,
                ":year": year,
                ":genre": t.genre,
                ":duration_ms": duration_ms,
                ":isrc": t.isrc,
                ":mb_recording_id": t.mb_recording_id,
                ":cover_key": cover_key,
                ":accent_rgb": accent_rgb,
                ":rg_track_gain": t.replaygain_track_gain_db,
                ":rg_track_peak": t.replaygain_track_peak,
                ":rg_album_gain": t.replaygain_album_gain_db,
                ":rg_album_peak": t.replaygain_album_peak,
                ":now": now,
                ":id": recording_id,
            })?;

            conn.prepare_cached(
                "UPDATE audio_candidates SET codec = :codec, bitrate_kbps = :bitrate,
                    sample_rate_hz = :sample_rate, last_checked_at = :now
                 WHERE id = :id",
            )?
            .execute(named_params! {
                ":codec": codec,
                ":bitrate": bitrate,
                ":sample_rate": sample_rate,
                ":now": now,
                ":id": candidate_id,
            })?;

            conn.prepare_cached(
                "UPDATE local_files SET root_id = :root, file_size = :size, mtime_ns = :mtime_ns,
                    verified_at = :now, missing_since = NULL
                 WHERE candidate_id = :candidate",
            )?
            .execute(named_params! {
                ":root": root_id,
                ":size": size,
                ":mtime_ns": mtime_ns,
                ":now": now,
                ":candidate": candidate_id,
            })?;

            (recording_id, candidate_id)
        }
        None => {
            conn.prepare_cached(
                "INSERT INTO recordings (
                    title, title_norm, artist_display, artist_norm, album_title, album_artist,
                    track_no, disc_no, year, genre, duration_ms, isrc, mb_recording_id,
                    cover_key, accent_rgb, rg_track_gain, rg_track_peak, rg_album_gain, rg_album_peak,
                    metadata_origin, created_at, updated_at
                 ) VALUES (
                    :title, :title_norm, :artist_display, :artist_norm, :album_title, :album_artist,
                    :track_no, :disc_no, :year, :genre, :duration_ms, :isrc, :mb_recording_id,
                    :cover_key, :accent_rgb, :rg_track_gain, :rg_track_peak, :rg_album_gain, :rg_album_peak,
                    :origin, :now, :now
                 )",
            )?
            .execute(named_params! {
                ":title": title,
                ":title_norm": title_norm,
                ":artist_display": t.artist,
                ":artist_norm": artist_norm,
                ":album_title": t.album,
                ":album_artist": t.album_artist,
                ":track_no": track_no,
                ":disc_no": disc_no,
                ":year": year,
                ":genre": t.genre,
                ":duration_ms": duration_ms,
                ":isrc": t.isrc,
                ":mb_recording_id": t.mb_recording_id,
                ":cover_key": cover_key,
                ":accent_rgb": accent_rgb,
                ":rg_track_gain": t.replaygain_track_gain_db,
                ":rg_track_peak": t.replaygain_track_peak,
                ":rg_album_gain": t.replaygain_album_gain_db,
                ":rg_album_peak": t.replaygain_album_peak,
                ":origin": METADATA_ORIGIN_LOCAL,
                ":now": now,
            })?;
            let recording_id = conn.last_insert_rowid();

            conn.prepare_cached(
                "INSERT INTO audio_candidates (
                    recording_id, provider_id, provider_display_name, external_id, metadata_origin,
                    codec, bitrate_kbps, sample_rate_hz, download_allowed, last_checked_at
                 ) VALUES (:recording, :provider, :provider_name, :path, :origin,
                    :codec, :bitrate, :sample_rate, 0, :now)",
            )?
            .execute(named_params! {
                ":recording": recording_id,
                ":provider": PROVIDER_LOCAL,
                ":provider_name": PROVIDER_LOCAL_NAME,
                ":path": t.path,
                ":origin": METADATA_ORIGIN_LOCAL,
                ":codec": codec,
                ":bitrate": bitrate,
                ":sample_rate": sample_rate,
                ":now": now,
            })?;
            let candidate_id = conn.last_insert_rowid();

            conn.prepare_cached(
                "INSERT INTO local_files (root_id, candidate_id, abs_path, file_size, mtime_ns, verified_at)
                 VALUES (:root, :candidate, :path, :size, :mtime_ns, :now)",
            )?
            .execute(named_params! {
                ":root": root_id,
                ":candidate": candidate_id,
                ":path": t.path,
                ":size": size,
                ":mtime_ns": mtime_ns,
                ":now": now,
            })?;

            (recording_id, candidate_id)
        }
    };

    Ok((RecordingId(recording_id), CandidateId(candidate_id)))
}

/// Удаляет локальные файлы корня, которых нет в `keep`. Кандидат удаляется каскадом вместе с `local_files`;
/// запись удаляется, если у неё не осталось кандидатов. Возвращает число удалённых файлов.
fn delete_local_files(conn: &Connection, root_id: i64, keep: &HashSet<String>) -> Result<u32> {
    let doomed: Vec<(i64, i64)> = {
        let mut stmt = conn.prepare(
            "SELECT lf.candidate_id, ac.recording_id, lf.abs_path
             FROM local_files lf
             JOIN audio_candidates ac ON ac.id = lf.candidate_id
             WHERE lf.root_id = ?1",
        )?;
        let rows = stmt.query_map(params![root_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        let mut doomed = Vec::new();
        for row in rows {
            let (candidate, recording, path) = row?;
            if !keep.contains(&path) {
                doomed.push((candidate, recording));
            }
        }
        doomed
    };

    let mut del_candidate = conn.prepare_cached("DELETE FROM audio_candidates WHERE id = ?1")?;
    let mut del_recording = conn.prepare_cached(
        // Запись, на которую ссылаются плейлисты, избранное или история, остаётся «только
        // метаданные»: иначе каскад удалил бы её отовсюду, а синхронизация — и с других устройств.
        "DELETE FROM recordings WHERE id = ?1
         AND NOT EXISTS (SELECT 1 FROM audio_candidates c WHERE c.recording_id = ?1)
         AND NOT EXISTS (SELECT 1 FROM playlist_items pi WHERE pi.recording_id = ?1)
         AND NOT EXISTS (SELECT 1 FROM favorites f WHERE f.recording_id = ?1)
         AND NOT EXISTS (SELECT 1 FROM play_history h WHERE h.recording_id = ?1)",
    )?;
    for (candidate, recording) in &doomed {
        del_candidate.execute(params![candidate])?;
        del_recording.execute(params![recording])?;
    }
    Ok(u32::try_from(doomed.len()).unwrap_or(u32::MAX))
}

/// Размер пачки id в запросах `IN (...)`.
const ID_CHUNK: usize = 500;

/// Список id через запятую для `IN (...)`. Только целые числа, поэтому подстановка безопасна.
fn id_list(ids: &[RecordingId]) -> String {
    ids.iter().map(|id| id.0.to_string()).collect::<Vec<_>>().join(",")
}

/// Строка `recordings` для обогащения; порядок колонок — как в `recording_meta`.
fn row_to_meta(r: &rusqlite::Row<'_>) -> rusqlite::Result<RecordingMeta> {
    let duration: Option<i64> = r.get(4)?;
    Ok(RecordingMeta {
        recording_id: RecordingId(r.get(0)?),
        title: r.get(1)?,
        artist: r.get(2)?,
        album: r.get(3)?,
        duration_ms: duration.and_then(|d| u64::try_from(d).ok()),
        isrc: r.get(5)?,
        mb_recording_id: r.get(6)?,
        cover_key: r.get::<_, Option<String>>(7)?.filter(|k| !k.is_empty()),
        cover_provisional: is_search_cover(&r.get::<_, String>(8)?),
    })
}

fn row_to_track(r: &rusqlite::Row<'_>) -> rusqlite::Result<LibraryTrackRow> {
    let duration: Option<i64> = r.get(5)?;
    let cover: Option<String> = r.get(6)?;
    Ok(LibraryTrackRow {
        recording_id: RecordingId(r.get(0)?),
        candidate_id: CandidateId(r.get(1)?),
        title: r.get(2)?,
        artist: r.get(3)?,
        album: r.get(4)?,
        duration_ms: duration.and_then(|d| u32::try_from(d).ok()),
        cover_key: cover.map(CoverKey),
        is_favorite: r.get(7)?,
        source: None,
        rating: 0,
        year: None,
        disc_no: None,
        track_no: None,
        added_at_ms: 0,
        plays: 0,
    })
    .and_then(|mut t| {
        // Колонки 1.4 (оценка, год, номер, дата, прослушивания) есть не во всех запросах:
        // они идут подряд, начиная с колонки `rating`.
        if let Ok(i) = r.as_ref().column_index("rating") {
            t.rating = u8::try_from(r.get::<_, i64>(i)?.clamp(0, 5)).unwrap_or(0);
            t.year = r.get::<_, Option<i64>>(i + 1)?.and_then(|v| i32::try_from(v).ok());
            t.disc_no = r.get::<_, Option<i64>>(i + 2)?.and_then(|v| u32::try_from(v).ok());
            t.track_no = r.get::<_, Option<i64>>(i + 3)?.and_then(|v| u32::try_from(v).ok());
            t.added_at_ms = r.get(i + 4)?;
            t.plays = u32::try_from(r.get::<_, i64>(i + 5)?).unwrap_or(0);
        }
        Ok(t)
    })
}

/// Строка коллекции: как `row_to_track`, плюс `source` для сетевых записей. Ожидает запрос с
/// `TRACK_COLUMNS` (14 колонок), за ними `c.provider_id, c.provider_display_name`.
fn row_to_collection_track(r: &rusqlite::Row<'_>) -> rusqlite::Result<LibraryTrackRow> {
    let mut track = row_to_track(r)?;
    let provider: Option<String> = r.get(14)?;
    track.source = provider.filter(|p| p != "local" && p != PROVIDER_OPENED).and(r.get::<_, Option<String>>(15)?);
    Ok(track)
}

/// Превращает пользовательский ввод в выражение FTS5: каждый токен в кавычках,
/// последний дополняется `*` для префиксного поиска. Кавычки во вводе отбрасываются.
/// Возвращает None, если токенов с буквами или цифрами не осталось.
fn fts_match_expr(input: &str) -> Option<String> {
    let tokens: Vec<&str> = input
        .split(|c: char| c.is_whitespace() || c == '"')
        .filter(|t| t.chars().any(char::is_alphanumeric))
        .collect();
    let last = tokens.len().checked_sub(1)?;
    let parts: Vec<String> = tokens
        .iter()
        .enumerate()
        .map(|(i, t)| {
            if i == last {
                format!("\"{t}\"*")
            } else {
                format!("\"{t}\"")
            }
        })
        .collect();
    Some(parts.join(" "))
}

/// Обновляет `metadata_origin` полем `field=source` (формат `field=source;field=source`).
/// Старое значение без `=` (например, `LocalFileTags`) трактуется как происхождение полей тегов.
pub fn merge_origin(existing: &str, field: &str, source: &str) -> String {
    let mut pairs = origin_pairs(existing);
    match pairs.iter_mut().find(|(k, _)| k == field) {
        Some(pair) => pair.1 = source.to_owned(),
        None => pairs.push((field.to_owned(), source.to_owned())),
    }
    format_origin(&pairs)
}

/// Разбор `metadata_origin` на пары (поле, источник). Старое значение без `=` — это `tags=<значение>`.
fn origin_pairs(existing: &str) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    let existing = existing.trim();
    if !existing.is_empty() {
        if existing.contains('=') {
            for part in existing.split(';') {
                if let Some((k, v)) = part.split_once('=') {
                    pairs.push((k.trim().to_owned(), v.trim().to_owned()));
                }
            }
        } else {
            pairs.push(("tags".to_owned(), existing.to_owned()));
        }
    }
    pairs
}

fn format_origin(pairs: &[(String, String)]) -> String {
    pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(";")
}

/// Поле определено сетевым источником (не тегами файла).
fn origin_has_network_value(origin: &str, field: &str) -> bool {
    origin_pairs(origin).iter().any(|(k, v)| k == field && !v.is_empty() && v != METADATA_ORIGIN_LOCAL)
}

/// Убирает поле из `metadata_origin`; строка без этого поля возвращается как есть.
fn origin_without(origin: &str, field: &str) -> String {
    let pairs = origin_pairs(origin);
    if !pairs.iter().any(|(k, _)| k == field) {
        return origin.to_owned();
    }
    let kept: Vec<_> = pairs.into_iter().filter(|(k, _)| k != field).collect();
    format_origin(&kept)
}

/// У файла нет тега названия: в `title` лежит имя файла (см. `providers::local::read_track`).
fn title_untagged(t: &ScannedTrack) -> bool {
    t.title.trim().is_empty() || t.title == file_stem(&t.path)
}

/// У файла нет тега исполнителя: сканер пишет заглушку.
fn artist_untagged(t: &ScannedTrack) -> bool {
    t.artist.trim().is_empty() || is_unknown_artist(&t.artist)
}

/// Нормализация для `title_norm` / `artist_norm`: нижний регистр, без краевых пробелов, одиночные пробелы.
pub fn normalize(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

fn file_stem(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(path)
        .to_string()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}
