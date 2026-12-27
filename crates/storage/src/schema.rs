//! Миграции схемы SQLite. Версия хранится в `PRAGMA user_version`:
//! миграция с номером N (1-based) применяется, если текущая версия меньше N.

/// Текущая версия схемы = количество миграций.
pub const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

pub const MIGRATIONS: &[&str] =
    &[MIGRATION_1, MIGRATION_2, MIGRATION_3, MIGRATION_4, MIGRATION_5, MIGRATION_6, MIGRATION_7, MIGRATION_8, MIGRATION_9, MIGRATION_10, MIGRATION_11, MIGRATION_12, MIGRATION_13, MIGRATION_14, MIGRATION_15];

/// Миграция 1: полная схема (13 таблиц, индексы, FTS5 и триггеры).
const MIGRATION_1: &str = r#"
CREATE TABLE recordings (
    id                      INTEGER PRIMARY KEY,
    title                   TEXT NOT NULL,
    title_norm              TEXT NOT NULL,
    artist_display          TEXT NOT NULL,
    artist_norm             TEXT NOT NULL,
    album_title             TEXT NOT NULL DEFAULT '',
    version_tag             TEXT NOT NULL DEFAULT '',
    duration_ms             INTEGER,
    isrc                    TEXT,
    mb_recording_id         TEXT,
    cover_key               TEXT REFERENCES cover_assets(cover_key) ON DELETE SET NULL,
    metadata_origin         TEXT NOT NULL,
    metadata_adapter_id     TEXT,
    created_at              INTEGER NOT NULL,
    updated_at              INTEGER NOT NULL
);

CREATE INDEX idx_recordings_isrc ON recordings(isrc) WHERE isrc IS NOT NULL;
CREATE INDEX idx_recordings_norm ON recordings(title_norm, artist_norm);
CREATE INDEX idx_recordings_mbid ON recordings(mb_recording_id) WHERE mb_recording_id IS NOT NULL;

CREATE TABLE audio_candidates (
    id                      INTEGER PRIMARY KEY,
    recording_id            INTEGER NOT NULL REFERENCES recordings(id) ON DELETE CASCADE,
    provider_id             TEXT NOT NULL,
    provider_display_name   TEXT NOT NULL,
    external_id             TEXT NOT NULL,
    metadata_origin         TEXT NOT NULL,
    metadata_adapter_id     TEXT,
    codec                   TEXT,
    bitrate_kbps            INTEGER,
    sample_rate_hz          INTEGER,
    expected_bytes          INTEGER,
    license_label           TEXT,
    download_allowed        INTEGER NOT NULL DEFAULT 0,
    external_url            TEXT,
    availability_code       TEXT NOT NULL DEFAULT 'ok',
    next_action_code        TEXT NOT NULL DEFAULT 'none',
    last_checked_at         INTEGER,
    UNIQUE(provider_id, external_id)
);

CREATE INDEX idx_candidates_recording ON audio_candidates(recording_id);

CREATE TABLE local_library_roots (
    id                      INTEGER PRIMARY KEY,
    root_path               TEXT NOT NULL UNIQUE,
    enabled                 INTEGER NOT NULL DEFAULT 1,
    last_scan_at            INTEGER
);

CREATE TABLE local_files (
    id                      INTEGER PRIMARY KEY,
    root_id                 INTEGER NOT NULL REFERENCES local_library_roots(id) ON DELETE CASCADE,
    candidate_id            INTEGER NOT NULL UNIQUE REFERENCES audio_candidates(id) ON DELETE CASCADE,
    abs_path                TEXT NOT NULL UNIQUE,
    file_size               INTEGER NOT NULL,
    mtime_ns                INTEGER NOT NULL,
    quick_hash              TEXT,
    acoustid_fingerprint    TEXT,
    verified_at             INTEGER NOT NULL,
    missing_since           INTEGER
);

CREATE INDEX idx_local_files_root ON local_files(root_id);

CREATE TABLE cached_assets (
    candidate_id            INTEGER PRIMARY KEY REFERENCES audio_candidates(id) ON DELETE CASCADE,
    rel_path                TEXT NOT NULL UNIQUE,
    tier                    TEXT NOT NULL CHECK(tier IN ('ephemeral', 'pinned')),
    status                  TEXT NOT NULL CHECK(status IN ('ready', 'pending_delete')),
    byte_size               INTEGER NOT NULL,
    codec                   TEXT NOT NULL,
    duration_ms             INTEGER,
    blake3_hash             TEXT NOT NULL,
    created_at              INTEGER NOT NULL,
    last_accessed_at        INTEGER NOT NULL,
    pinned_at               INTEGER
);

CREATE INDEX idx_cached_assets_lru
    ON cached_assets(last_accessed_at ASC, candidate_id)
    WHERE tier = 'ephemeral' AND status = 'ready';

CREATE TABLE cover_assets (
    cover_key               TEXT PRIMARY KEY,
    accent_rgb              INTEGER NOT NULL,
    algo_version            INTEGER NOT NULL,
    total_bytes             INTEGER NOT NULL DEFAULT 0,
    last_accessed_at        INTEGER NOT NULL
);

CREATE INDEX idx_cover_assets_lru ON cover_assets(last_accessed_at ASC);

CREATE TABLE playlists (
    id                      INTEGER PRIMARY KEY,
    name                    TEXT NOT NULL,
    source_kind             TEXT NOT NULL CHECK(source_kind IN ('manual', 'imported')),
    import_format           TEXT,
    created_at              INTEGER NOT NULL,
    updated_at              INTEGER NOT NULL
);

CREATE TABLE playlist_items (
    id                      INTEGER PRIMARY KEY,
    playlist_id             INTEGER NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
    position                INTEGER NOT NULL,
    recording_id            INTEGER NOT NULL REFERENCES recordings(id) ON DELETE CASCADE,
    preferred_candidate_id  INTEGER REFERENCES audio_candidates(id) ON DELETE SET NULL,
    raw_import_ref          TEXT,
    added_at                INTEGER NOT NULL
);

CREATE INDEX idx_playlist_items_order ON playlist_items(playlist_id, position);

CREATE TABLE play_queue (
    entry_id                INTEGER PRIMARY KEY AUTOINCREMENT,
    position                INTEGER NOT NULL,
    recording_id            INTEGER NOT NULL REFERENCES recordings(id) ON DELETE CASCADE,
    selected_candidate_id   INTEGER REFERENCES audio_candidates(id) ON DELETE SET NULL,
    added_at                INTEGER NOT NULL
);

CREATE INDEX idx_play_queue_pos ON play_queue(position);

CREATE TABLE favorites (
    recording_id            INTEGER PRIMARY KEY REFERENCES recordings(id) ON DELETE CASCADE,
    created_at              INTEGER NOT NULL
);

CREATE TABLE play_history (
    id                      INTEGER PRIMARY KEY AUTOINCREMENT,
    recording_id            INTEGER NOT NULL REFERENCES recordings(id) ON DELETE CASCADE,
    candidate_id            INTEGER REFERENCES audio_candidates(id) ON DELETE SET NULL,
    played_at               INTEGER NOT NULL,
    listened_ms             INTEGER NOT NULL,
    completed               INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX idx_history_played_at ON play_history(played_at DESC);

CREATE TABLE track_mappings (
    source_key              TEXT PRIMARY KEY,
    recording_id            INTEGER NOT NULL REFERENCES recordings(id) ON DELETE CASCADE,
    confidence              REAL NOT NULL,
    match_method            TEXT NOT NULL,
    verified_by_user        INTEGER NOT NULL DEFAULT 0,
    updated_at              INTEGER NOT NULL
);

CREATE TABLE kv_settings (
    key                     TEXT PRIMARY KEY,
    value                   TEXT NOT NULL
);

CREATE VIRTUAL TABLE recordings_fts USING fts5(
    title,
    artist_display,
    album_title,
    version_tag,
    content = 'recordings',
    content_rowid = 'id',
    tokenize = "unicode61 remove_diacritics 2 tokenchars '-_'",
    prefix = '2 3'
);

CREATE TRIGGER recordings_ai AFTER INSERT ON recordings BEGIN
    INSERT INTO recordings_fts(rowid, title, artist_display, album_title, version_tag)
    VALUES (new.id, new.title, new.artist_display, new.album_title, new.version_tag);
END;

CREATE TRIGGER recordings_ad AFTER DELETE ON recordings BEGIN
    INSERT INTO recordings_fts(recordings_fts, rowid, title, artist_display, album_title, version_tag)
    VALUES ('delete', old.id, old.title, old.artist_display, old.album_title, old.version_tag);
END;

CREATE TRIGGER recordings_au AFTER UPDATE OF title, artist_display, album_title, version_tag ON recordings BEGIN
    INSERT INTO recordings_fts(recordings_fts, rowid, title, artist_display, album_title, version_tag)
    VALUES ('delete', old.id, old.title, old.artist_display, old.album_title, old.version_tag);
    INSERT INTO recordings_fts(rowid, title, artist_display, album_title, version_tag)
    VALUES (new.id, new.title, new.artist_display, new.album_title, new.version_tag);
END;
"#;

/// Миграция 2: колонки локальной библиотеки в `recordings` (теги и ReplayGain).
const MIGRATION_2: &str = r#"
ALTER TABLE recordings ADD COLUMN album_artist TEXT NOT NULL DEFAULT '';
ALTER TABLE recordings ADD COLUMN track_no INTEGER;
ALTER TABLE recordings ADD COLUMN disc_no INTEGER;
ALTER TABLE recordings ADD COLUMN year INTEGER;
ALTER TABLE recordings ADD COLUMN genre TEXT NOT NULL DEFAULT '';
ALTER TABLE recordings ADD COLUMN accent_rgb INTEGER;
ALTER TABLE recordings ADD COLUMN rg_track_gain REAL;
ALTER TABLE recordings ADD COLUMN rg_track_peak REAL;
ALTER TABLE recordings ADD COLUMN rg_album_gain REAL;
ALTER TABLE recordings ADD COLUMN rg_album_peak REAL;
"#;

/// Миграция 3: кеш ответов сетевых сервисов и тексты песен.
/// `metadata_cache.response` — сериализованный JSON ответа (пустой результат — `[]`/`null`, это негативный кеш).
/// Колонки `recordings.isrc`, `mb_recording_id`, `metadata_origin` уже есть (миграция 1), здесь не меняются.
const MIGRATION_3: &str = r#"
CREATE TABLE metadata_cache (
    service                 TEXT NOT NULL,
    query_key               TEXT NOT NULL,
    response                TEXT NOT NULL,
    fetched_at              INTEGER NOT NULL,
    PRIMARY KEY (service, query_key)
);

CREATE TABLE lyrics (
    recording_id            INTEGER PRIMARY KEY REFERENCES recordings(id) ON DELETE CASCADE,
    plain                   TEXT,
    synced                  TEXT,
    instrumental            INTEGER NOT NULL DEFAULT 0,
    source                  TEXT NOT NULL,
    fetched_at              INTEGER NOT NULL
);
"#;

/// Миграция 4: индекс под порядок страницы фонотеки (`Db::list_tracks`), чтобы SQLite не сортировал
/// всю выборку во временной таблице. Порядок столбцов совпадает с `ORDER BY` запроса.
const MIGRATION_4: &str = r#"
CREATE INDEX idx_recordings_browse
    ON recordings(artist_norm, album_title, disc_no, track_no, title_norm, id);
"#;

/// Миграция 5: удалённые кандидаты. `license_url` нужен источникам для повторного
/// resolve по сохранённой строке (лицензия Internet Archive проверяется по URL); `stream_allowed` —
/// право на потоковое воспроизведение, как в `RemoteTrack.actions`.
const MIGRATION_5: &str = r#"
ALTER TABLE audio_candidates ADD COLUMN license_url TEXT;
ALTER TABLE audio_candidates ADD COLUMN stream_allowed INTEGER NOT NULL DEFAULT 0;
"#;

/// Миграция 6: `playlist_items.source_key` связывает строку импорта с `track_mappings.source_key`.
/// `raw_import_ref` остаётся непрозрачной строкой (JSON пишет ядро, storage его не разбирает).
const MIGRATION_6: &str = r#"
ALTER TABLE playlist_items ADD COLUMN source_key TEXT;
CREATE INDEX idx_playlist_items_source_key ON playlist_items(source_key) WHERE source_key IS NOT NULL;
"#;

/// Миграция 7 (1.4): оценка записи 0–5 и индекс под сортировку по дате добавления.
const MIGRATION_7: &str = r#"
ALTER TABLE recordings ADD COLUMN rating INTEGER NOT NULL DEFAULT 0;
CREATE INDEX idx_history_recording ON play_history(recording_id);
"#;

/// Миграция 8 (1.6): подготовка к синхронизации между устройствами.
/// - `uid` — стабильный идентификатор строки (вместо локального autoincrement-id). Заполняется
///   для существующих строк и автоматически триггером при вставке, если поле не задано.
/// - `updated_at` у `favorites` и `playlist_items` (у `recordings` и `playlists` колонка уже есть) —
///   время последнего изменения, в миллисекундах Unix; обновляется триггерами.
/// - `sync_tombstones` — метки удалённых строк: после DELETE в `playlists`, `playlist_items`,
///   `favorites`, `play_history` туда пишется `uid` удалённой строки.
/// Время в триггерах — из `julianday`, с точностью до миллисекунды, как у остальных `*_at` полей.
const MIGRATION_8: &str = r#"
ALTER TABLE recordings ADD COLUMN uid TEXT;
ALTER TABLE playlists ADD COLUMN uid TEXT;
ALTER TABLE playlist_items ADD COLUMN uid TEXT;
ALTER TABLE playlist_items ADD COLUMN updated_at INTEGER;
ALTER TABLE favorites ADD COLUMN uid TEXT;
ALTER TABLE favorites ADD COLUMN updated_at INTEGER;
ALTER TABLE play_history ADD COLUMN uid TEXT;

UPDATE recordings SET uid = lower(hex(randomblob(16))) WHERE uid IS NULL;
UPDATE playlists SET uid = lower(hex(randomblob(16))) WHERE uid IS NULL;
UPDATE playlist_items SET uid = lower(hex(randomblob(16))) WHERE uid IS NULL;
UPDATE favorites SET uid = lower(hex(randomblob(16))) WHERE uid IS NULL;
UPDATE play_history SET uid = lower(hex(randomblob(16))) WHERE uid IS NULL;
UPDATE playlist_items SET updated_at = added_at WHERE updated_at IS NULL;
UPDATE favorites SET updated_at = created_at WHERE updated_at IS NULL;

CREATE UNIQUE INDEX idx_recordings_uid ON recordings(uid);
CREATE UNIQUE INDEX idx_playlists_uid ON playlists(uid);
CREATE UNIQUE INDEX idx_playlist_items_uid ON playlist_items(uid);
CREATE UNIQUE INDEX idx_favorites_uid ON favorites(uid);
CREATE UNIQUE INDEX idx_play_history_uid ON play_history(uid);

CREATE TRIGGER recordings_uid_ai AFTER INSERT ON recordings WHEN NEW.uid IS NULL BEGIN
    UPDATE recordings SET uid = lower(hex(randomblob(16))) WHERE rowid = NEW.rowid;
END;
CREATE TRIGGER playlists_uid_ai AFTER INSERT ON playlists WHEN NEW.uid IS NULL BEGIN
    UPDATE playlists SET uid = lower(hex(randomblob(16))) WHERE rowid = NEW.rowid;
END;
CREATE TRIGGER playlist_items_uid_ai AFTER INSERT ON playlist_items WHEN NEW.uid IS NULL BEGIN
    UPDATE playlist_items SET uid = lower(hex(randomblob(16))) WHERE rowid = NEW.rowid;
END;
CREATE TRIGGER favorites_uid_ai AFTER INSERT ON favorites WHEN NEW.uid IS NULL BEGIN
    UPDATE favorites SET uid = lower(hex(randomblob(16))) WHERE rowid = NEW.rowid;
END;
CREATE TRIGGER play_history_uid_ai AFTER INSERT ON play_history WHEN NEW.uid IS NULL BEGIN
    UPDATE play_history SET uid = lower(hex(randomblob(16))) WHERE rowid = NEW.rowid;
END;

CREATE TRIGGER playlist_items_ts_ai AFTER INSERT ON playlist_items WHEN NEW.updated_at IS NULL BEGIN
    UPDATE playlist_items SET updated_at = CAST(ROUND((julianday('now') - 2440587.5) * 86400000) AS INTEGER)
    WHERE rowid = NEW.rowid;
END;
CREATE TRIGGER favorites_ts_ai AFTER INSERT ON favorites WHEN NEW.updated_at IS NULL BEGIN
    UPDATE favorites SET updated_at = CAST(ROUND((julianday('now') - 2440587.5) * 86400000) AS INTEGER)
    WHERE rowid = NEW.rowid;
END;

-- Охрана `NEW.updated_at IS OLD.updated_at` не даёт триггеру сработать на явно заданное время;
-- `NEW.uid IS OLD.uid` не даёт сработать на UPDATE, который только проставляет uid при вставке. Рекурсия выключена по умолчанию.
CREATE TRIGGER recordings_ts_au AFTER UPDATE ON recordings
WHEN NEW.updated_at IS OLD.updated_at AND NEW.uid IS OLD.uid BEGIN
    UPDATE recordings SET updated_at = CAST(ROUND((julianday('now') - 2440587.5) * 86400000) AS INTEGER)
    WHERE rowid = NEW.rowid;
END;
CREATE TRIGGER playlists_ts_au AFTER UPDATE ON playlists
WHEN NEW.updated_at IS OLD.updated_at AND NEW.uid IS OLD.uid BEGIN
    UPDATE playlists SET updated_at = CAST(ROUND((julianday('now') - 2440587.5) * 86400000) AS INTEGER)
    WHERE rowid = NEW.rowid;
END;
CREATE TRIGGER playlist_items_ts_au AFTER UPDATE ON playlist_items
WHEN NEW.updated_at IS OLD.updated_at AND NEW.uid IS OLD.uid BEGIN
    UPDATE playlist_items SET updated_at = CAST(ROUND((julianday('now') - 2440587.5) * 86400000) AS INTEGER)
    WHERE rowid = NEW.rowid;
END;
CREATE TRIGGER favorites_ts_au AFTER UPDATE ON favorites
WHEN NEW.updated_at IS OLD.updated_at AND NEW.uid IS OLD.uid BEGIN
    UPDATE favorites SET updated_at = CAST(ROUND((julianday('now') - 2440587.5) * 86400000) AS INTEGER)
    WHERE rowid = NEW.rowid;
END;

CREATE TABLE sync_tombstones (
    table_name              TEXT NOT NULL,
    uid                     TEXT NOT NULL,
    deleted_at              INTEGER NOT NULL,
    PRIMARY KEY (table_name, uid)
);

CREATE TRIGGER playlists_tomb_ad AFTER DELETE ON playlists WHEN OLD.uid IS NOT NULL BEGIN
    INSERT OR REPLACE INTO sync_tombstones (table_name, uid, deleted_at)
    VALUES ('playlists', OLD.uid, CAST(ROUND((julianday('now') - 2440587.5) * 86400000) AS INTEGER));
END;
CREATE TRIGGER playlist_items_tomb_ad AFTER DELETE ON playlist_items WHEN OLD.uid IS NOT NULL BEGIN
    INSERT OR REPLACE INTO sync_tombstones (table_name, uid, deleted_at)
    VALUES ('playlist_items', OLD.uid, CAST(ROUND((julianday('now') - 2440587.5) * 86400000) AS INTEGER));
END;
CREATE TRIGGER favorites_tomb_ad AFTER DELETE ON favorites WHEN OLD.uid IS NOT NULL BEGIN
    INSERT OR REPLACE INTO sync_tombstones (table_name, uid, deleted_at)
    VALUES ('favorites', OLD.uid, CAST(ROUND((julianday('now') - 2440587.5) * 86400000) AS INTEGER));
END;
CREATE TRIGGER play_history_tomb_ad AFTER DELETE ON play_history WHEN OLD.uid IS NOT NULL BEGIN
    INSERT OR REPLACE INTO sync_tombstones (table_name, uid, deleted_at)
    VALUES ('play_history', OLD.uid, CAST(ROUND((julianday('now') - 2440587.5) * 86400000) AS INTEGER));
END;
"#;

/// Миграция 9: кеш онлайн-счётчиков исполнителя (Deezer): число альбомов и треков каталога.
/// Ключ — имя исполнителя как в фонотеке (без учёта регистра). Нужен, чтобы список исполнителей
/// показывал счётчики сети и без открытой страницы исполнителя. `tracks` может быть NULL: Deezer
/// не всегда отдаёт число треков.
const MIGRATION_9: &str = r#"
CREATE TABLE artist_online_counts (
    name        TEXT PRIMARY KEY COLLATE NOCASE,
    albums      INTEGER NOT NULL,
    tracks      INTEGER,
    updated_at  INTEGER NOT NULL
);
"#;

/// Миграция 10: связь записей с сервера синхронизации со своими. Если запись, пришедшая с другого
/// устройства, нашлась в своей фонотеке под другим `uid`, здесь хранится, какой своей записи
/// соответствует чужой `uid` (ADR 0003). Пути и файлы сюда не попадают.
const MIGRATION_10: &str = r#"
CREATE TABLE sync_recording_alias (
    uid           TEXT PRIMARY KEY,
    recording_id  INTEGER NOT NULL REFERENCES recordings(id) ON DELETE CASCADE
);
CREATE INDEX idx_sync_alias_recording ON sync_recording_alias(recording_id);
"#;

/// Миграция 11: синхронизация настроек, сохранённых альбомов и поиск копий (ADR 0003, третья партия).
/// - `sync_settings_state` — когда менялась каждая синхронизируемая настройка (у `kv_settings` своего
///   времени нет). Список ключей — `crate::sync::SYNCED_SETTINGS`, он же в триггерах ниже. Уже заданные
///   настройки получают время 1: уйдут при первой синхронизации, но уступят любому настоящему изменению.
/// - `sync_saved_releases` — сохранённые альбомы по одному (сам список с порядком — в kv
///   `online.saved_releases`), с меткой удаления.
/// - `sync_copy_attempts` — когда последний раз искали копию для записи «только метаданные».
const MIGRATION_11: &str = r#"
CREATE TABLE sync_settings_state (
    key         TEXT PRIMARY KEY,
    updated_at  INTEGER NOT NULL
);
INSERT INTO sync_settings_state (key, updated_at)
    SELECT key, 1 FROM kv_settings WHERE key IN ('ui.theme', 'ui.reduce_motion', 'ui.discord', 'ui.check_updates', 'playback.eq', 'playback.rg_mode', 'playback.rg_preamp_db', 'playback.speed', 'playback.crossfade_ms', 'metadata.online', 'lyrics.transliterate');

CREATE TRIGGER kv_settings_sync_ai AFTER INSERT ON kv_settings
WHEN NEW.key IN ('ui.theme', 'ui.reduce_motion', 'ui.discord', 'ui.check_updates', 'playback.eq', 'playback.rg_mode', 'playback.rg_preamp_db', 'playback.speed', 'playback.crossfade_ms', 'metadata.online', 'lyrics.transliterate') BEGIN
    -- upsert, а не OR REPLACE: внутри триггера правило конфликта подменяется правилом внешнего запроса.
    INSERT INTO sync_settings_state (key, updated_at) VALUES (NEW.key, CAST(ROUND((julianday('now') - 2440587.5) * 86400000) AS INTEGER))
        ON CONFLICT(key) DO UPDATE SET updated_at = excluded.updated_at;
END;
CREATE TRIGGER kv_settings_sync_au AFTER UPDATE OF value ON kv_settings
WHEN NEW.key IN ('ui.theme', 'ui.reduce_motion', 'ui.discord', 'ui.check_updates', 'playback.eq', 'playback.rg_mode', 'playback.rg_preamp_db', 'playback.speed', 'playback.crossfade_ms', 'metadata.online', 'lyrics.transliterate') AND NEW.value IS NOT OLD.value BEGIN
    -- upsert, а не OR REPLACE: внутри триггера правило конфликта подменяется правилом внешнего запроса.
    INSERT INTO sync_settings_state (key, updated_at) VALUES (NEW.key, CAST(ROUND((julianday('now') - 2440587.5) * 86400000) AS INTEGER))
        ON CONFLICT(key) DO UPDATE SET updated_at = excluded.updated_at;
END;

CREATE TABLE sync_saved_releases (
    uid         TEXT PRIMARY KEY,
    data        TEXT NOT NULL,
    deleted     INTEGER NOT NULL DEFAULT 0,
    updated_at  INTEGER NOT NULL
);

CREATE TABLE sync_copy_attempts (
    recording_id  INTEGER PRIMARY KEY REFERENCES recordings(id) ON DELETE CASCADE,
    tried_at      INTEGER NOT NULL
);
"#;

/// Миграция 12: место остановки в треке («продолжить с того же места»). Только локально, в синхронизацию
/// не идёт: позиция меняется каждые несколько секунд, а `recordings.updated_at` трогать нельзя.
const MIGRATION_12: &str = r#"
CREATE TABLE resume_positions (
    recording_id  INTEGER PRIMARY KEY REFERENCES recordings(id) ON DELETE CASCADE,
    position_ms   INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL
);
"#;

/// Миграция 13: индексы под частые выборки. `metadata_cache(fetched_at)` — чистка устаревших ответов
/// (`cache_put`). Остальные — колонки `updated_at`/`deleted_at`, по которым выгрузка синхронизации
/// (`sync.rs`, `sync_*_since`) выбирает строки «новее курсора»; без индекса это полный проход таблицы.
/// `play_history(recording_id)` уже есть (`idx_history_recording`, миграция 7).
const MIGRATION_13: &str = r#"
CREATE INDEX IF NOT EXISTS idx_metadata_cache_fetched ON metadata_cache(fetched_at);
CREATE INDEX IF NOT EXISTS idx_recordings_updated ON recordings(updated_at);
CREATE INDEX IF NOT EXISTS idx_playlists_updated ON playlists(updated_at);
CREATE INDEX IF NOT EXISTS idx_playlist_items_updated ON playlist_items(updated_at);
CREATE INDEX IF NOT EXISTS idx_favorites_updated ON favorites(updated_at);
CREATE INDEX IF NOT EXISTS idx_sync_settings_updated ON sync_settings_state(updated_at);
CREATE INDEX IF NOT EXISTS idx_sync_saved_releases_updated ON sync_saved_releases(updated_at);
CREATE INDEX IF NOT EXISTS idx_sync_tombstones_deleted ON sync_tombstones(deleted_at);
"#;

/// Миграция 14: копии, пришедшие с телефона (или из резервной копии), записывались без права слушать
/// и с внутренним именем источника вместо названия — трек не играл. Значения — как в
/// `remote::provider_defaults` и `remote::track_page`.
const MIGRATION_14: &str = r#"
UPDATE audio_candidates SET
    stream_allowed = 1,
    provider_display_name = CASE
        WHEN provider_id = 'jamendo' THEN 'Jamendo'
        WHEN provider_id = 'audius' THEN 'Audius'
        WHEN provider_id = 'internet_archive' THEN 'Internet Archive'
        WHEN provider_id LIKE 'adapter:%/youtube' THEN 'YouTube'
        WHEN provider_id LIKE 'adapter:%/ytmusic' THEN 'YouTube Music'
        WHEN provider_id LIKE 'adapter:%/soundcloud' THEN 'SoundCloud'
        WHEN provider_id LIKE 'adapter:%/deezer' THEN 'Deezer'
        WHEN provider_id LIKE 'adapter:%/spotify' THEN 'Spotify'
        ELSE provider_display_name END,
    download_allowed = CASE
        WHEN provider_id IN ('audius', 'internet_archive') OR provider_id LIKE 'adapter:%/soundcloud' THEN 0
        ELSE download_allowed END,
    external_url = COALESCE(external_url, CASE
        WHEN provider_id LIKE 'adapter:%/youtube' THEN 'https://www.youtube.com/watch?v=' || external_id
        WHEN provider_id LIKE 'adapter:%/ytmusic' THEN 'https://music.youtube.com/watch?v=' || external_id
        WHEN provider_id LIKE 'adapter:%/soundcloud' AND external_id LIKE 'https://soundcloud.com/%' THEN external_id
        WHEN provider_id LIKE 'adapter:%/deezer' THEN 'https://www.deezer.com/track/' || external_id END)
WHERE metadata_origin = 'ExternalAdapter' AND stream_allowed = 0;
"#;

/// Миграция 15: общие для всех устройств «Моя волна» и миксы (ADR 0005). Ключи — `crate::sync::is_synced_setting`,
/// они же в триггерах. Прежние версии пропускали чужие строки этих видов, а номер сервера уходил вперёд:
/// один раз забираем всё заново (уже применённое ничего не меняет).
const MIGRATION_15: &str = r#"
DROP TRIGGER kv_settings_sync_ai;
DROP TRIGGER kv_settings_sync_au;
CREATE TRIGGER kv_settings_sync_ai AFTER INSERT ON kv_settings
WHEN (NEW.key IN ('ui.theme', 'ui.reduce_motion', 'ui.discord', 'ui.check_updates', 'playback.eq', 'playback.rg_mode', 'playback.rg_preamp_db', 'playback.speed', 'playback.crossfade_ms', 'metadata.online', 'lyrics.transliterate', 'wave.settings', 'wave.forgiven', 'wave.forgotten')
    OR NEW.key GLOB 'wave.r.*' OR NEW.key GLOB 'wave.next.*' OR NEW.key GLOB 'mix.set.*' OR NEW.key GLOB 'mix.part.*') BEGIN
    INSERT INTO sync_settings_state (key, updated_at) VALUES (NEW.key, CAST(ROUND((julianday('now') - 2440587.5) * 86400000) AS INTEGER))
        ON CONFLICT(key) DO UPDATE SET updated_at = excluded.updated_at;
END;
CREATE TRIGGER kv_settings_sync_au AFTER UPDATE OF value ON kv_settings
WHEN (NEW.key IN ('ui.theme', 'ui.reduce_motion', 'ui.discord', 'ui.check_updates', 'playback.eq', 'playback.rg_mode', 'playback.rg_preamp_db', 'playback.speed', 'playback.crossfade_ms', 'metadata.online', 'lyrics.transliterate', 'wave.settings', 'wave.forgiven', 'wave.forgotten')
    OR NEW.key GLOB 'wave.r.*' OR NEW.key GLOB 'wave.next.*' OR NEW.key GLOB 'mix.set.*' OR NEW.key GLOB 'mix.part.*') AND NEW.value IS NOT OLD.value BEGIN
    INSERT INTO sync_settings_state (key, updated_at) VALUES (NEW.key, CAST(ROUND((julianday('now') - 2440587.5) * 86400000) AS INTEGER))
        ON CONFLICT(key) DO UPDATE SET updated_at = excluded.updated_at;
END;
INSERT OR IGNORE INTO sync_settings_state (key, updated_at) SELECT key, 1 FROM kv_settings WHERE key = 'wave.settings';
UPDATE kv_settings SET value = '0' WHERE key = 'sync.cursor';
"#;
