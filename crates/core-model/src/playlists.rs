//! Плейлисты и импорт.
//!
//! Модель: каждая строка плейлиста — запись (`RecordingId > 0`). Строка импорта, для которой копия
//! не найдена, становится записью «только метаданные» (`MetadataOrigin::UserImportedPlaylist`,
//! без кандидатов): её можно позже связать с найденной копией.
//! Результаты сопоставления хранятся в `track_mappings` и не пересчитываются молча.

use crate::{AvailabilityBadge, CandidateId, CoverKey, PlaylistImportFormat, RecordingId, SearchRecordingRow};

/// `playlists.id`.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct PlaylistId(pub i64);

/// `playlist_items.id` — конкретное вхождение (различает дубликаты одной записи).
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct PlaylistItemId(pub i64);

/// Монотонный ID задания импорта.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct ImportJobId(pub u64);

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum PlaylistKind {
    Manual,
    Imported,
}

impl PlaylistKind {
    /// Значение `playlists.source_kind`.
    pub fn as_db(self) -> &'static str {
        match self {
            PlaylistKind::Manual => "manual",
            PlaylistKind::Imported => "imported",
        }
    }

    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "manual" => Some(PlaylistKind::Manual),
            "imported" => Some(PlaylistKind::Imported),
            _ => None,
        }
    }
}

impl PlaylistImportFormat {
    /// Значение `playlists.import_format`.
    pub fn as_db(self) -> &'static str {
        match self {
            PlaylistImportFormat::M3u => "m3u",
            PlaylistImportFormat::Xspf => "xspf",
            PlaylistImportFormat::Csv => "csv",
            PlaylistImportFormat::Json => "json",
        }
    }

    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "m3u" => Some(PlaylistImportFormat::M3u),
            "xspf" => Some(PlaylistImportFormat::Xspf),
            "csv" => Some(PlaylistImportFormat::Csv),
            "json" => Some(PlaylistImportFormat::Json),
            _ => None,
        }
    }
}

/// Строка списка плейлистов (экран «Плейлисты»).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaylistRow {
    pub id: PlaylistId,
    pub name: String,
    pub kind: PlaylistKind,
    pub import_format: Option<PlaylistImportFormat>,
    pub track_count: u32,
    pub duration_ms: u64,
    /// Обложка первой строки с обложкой (для плитки).
    pub cover_key: Option<CoverKey>,
    /// Для импортированного: сколько строк ещё ждут решения пользователя («сомнительно»).
    pub doubtful_count: u32,
    /// Для импортированного: сколько строк без копии.
    pub not_found_count: u32,
    pub updated_at_ms: i64,
    /// Просмотр: открыт по ссылке или из файла, но в фонотеку ещё не добавлен (нет в списке,
    /// не синхронизируется, удаляется, когда с него уходят).
    pub preview: bool,
}

/// Строка плейлиста (экран «Плейлист»).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaylistTrackRow {
    pub item_id: PlaylistItemId,
    pub recording_id: RecordingId,
    /// Предпочтительная копия; `None` — у записи нет копий («только метаданные»).
    pub candidate_id: Option<CandidateId>,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: Option<u32>,
    pub cover_key: Option<CoverKey>,
    pub is_favorite: bool,
    /// Источник копии («Jamendo», «Navidrome»…); `None` — локальный файл или копии нет.
    pub source: Option<String>,
    pub badge: AvailabilityBadge,
    /// Статус сопоставления для импортированной строки; `None` — добавлено вручную.
    pub match_status: Option<MatchStatus>,
}

// ----------------------------------------------------------------------------
// Импорт
// ----------------------------------------------------------------------------

/// Одна строка разобранного файла плейлиста (вход сопоставления). Пустая строка = поля нет.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportedTrackLine {
    /// Номер строки/элемента в файле, с 1 (для отчёта).
    pub line_no: u32,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: Option<u32>,
    pub isrc: Option<String>,
    /// Абсолютный путь к файлу (M3U/XSPF `file://`), уже разрешённый относительно файла плейлиста.
    pub path: Option<String>,
    /// URL из плейлиста (http/https, `spotify:track:…`) — только для отчёта.
    pub url: Option<String>,
}

/// Результат разбора файла плейлиста.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedPlaylist {
    pub format: PlaylistImportFormat,
    /// Название из файла (XSPF `<title>`, M3U `#PLAYLIST:`), иначе `None` (берётся имя файла).
    pub name: Option<String>,
    pub lines: Vec<ImportedTrackLine>,
    /// Пропущенные строки файла (пустые/нераспознанные элементы) — для отчёта.
    pub skipped: u32,
}

/// Чем найдено соответствие.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum MatchMethod {
    /// Путь из M3U/XSPF совпал с файлом фонотеки.
    LocalPath,
    /// ISRC совпал (|Δ длительности| ≤ 15 с).
    Isrc,
    /// Нечёткое сравнение с локальной фонотекой.
    FuzzyLocal,
    /// Нечёткое сравнение с выдачей сетевых источников.
    FuzzyRemote,
    /// Выбрано пользователем.
    Manual,
    /// Соответствия нет.
    None,
}

impl MatchMethod {
    /// Значение `track_mappings.match_method`.
    pub fn as_db(self) -> &'static str {
        match self {
            MatchMethod::LocalPath => "path",
            MatchMethod::Isrc => "isrc",
            MatchMethod::FuzzyLocal => "fuzzy_local",
            MatchMethod::FuzzyRemote => "fuzzy_remote",
            MatchMethod::Manual => "manual",
            MatchMethod::None => "none",
        }
    }

    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "path" => Some(MatchMethod::LocalPath),
            "isrc" => Some(MatchMethod::Isrc),
            "fuzzy_local" => Some(MatchMethod::FuzzyLocal),
            "fuzzy_remote" => Some(MatchMethod::FuzzyRemote),
            "manual" => Some(MatchMethod::Manual),
            "none" => Some(MatchMethod::None),
            _ => None,
        }
    }
}

/// Статус строки отчёта.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum MatchStatus {
    /// Связано автоматически (≥ 0,85, ISRC или путь).
    Auto,
    /// 0,65–0,85: ждёт подтверждения.
    Doubtful,
    /// Копии нет (< 0,65 или пользователь отклонил).
    NotFound,
    /// Подтверждено или выбрано пользователем.
    Confirmed,
}

impl MatchStatus {
    /// Вкладка отчёта: «Найдено» = Auto + Confirmed, «Проверить» = Doubtful, «Не найдено» = NotFound.
    pub fn is_found(self) -> bool {
        matches!(self, MatchStatus::Auto | MatchStatus::Confirmed)
    }
}

/// Строка отчёта о сопоставлении.
#[derive(Clone, Debug, PartialEq)]
pub struct ImportReportRow {
    pub item_id: PlaylistItemId,
    /// Что было в файле.
    pub line: ImportedTrackLine,
    pub status: MatchStatus,
    pub method: MatchMethod,
    /// Оценка 0..=1 (для `NotFound` — лучшая найденная, может быть 0).
    pub confidence: f32,
    /// С чем связано (для `NotFound` — `None`).
    pub matched: Option<PlaylistTrackRow>,
}

/// Отчёт об импорте (сохраняется: его можно открыть снова из плейлиста).
#[derive(Clone, Debug, PartialEq)]
pub struct ImportReport {
    pub playlist_id: PlaylistId,
    pub playlist_name: String,
    pub format: PlaylistImportFormat,
    pub total: u32,
    pub found: u32,
    pub doubtful: u32,
    pub not_found: u32,
    /// Пропущено при разборе файла.
    pub skipped: u32,
    pub rows: Vec<ImportReportRow>,
}

// ----------------------------------------------------------------------------
// Команды и события
// ----------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub enum PlaylistCommand {
    /// Запросить список: придёт `PlaylistEvent::List`.
    List,
    /// Открыть плейлист: придёт `PlaylistEvent::Detail`.
    Open { playlist_id: PlaylistId },
    /// Создать пустой (или с записями). Придут `List` и `Created`.
    Create { name: String, recordings: Vec<(RecordingId, Option<CandidateId>)> },
    Rename { playlist_id: PlaylistId, name: String },
    Delete { playlist_id: PlaylistId },
    /// Добавить в конец. Временные записи поиска (`RecordingId < 0`) ядро сохраняет само.
    AddRecordings { playlist_id: PlaylistId, recordings: Vec<(RecordingId, Option<CandidateId>)> },
    RemoveItems { playlist_id: PlaylistId, item_ids: Vec<PlaylistItemId> },
    MoveItem { playlist_id: PlaylistId, item_id: PlaylistItemId, new_index: usize },
    /// Сохранить плейлист в M3U8 (UTF-8). Попадают строки с локальным файлом; придёт `Exported`.
    ExportM3u { playlist_id: PlaylistId, path: String },
    /// Заменить очередь плейлистом и играть с `start_item` (или с первой играбельной строки).
    /// Строки «только метаданные» пропускаются.
    Play { playlist_id: PlaylistId, start_item: Option<PlaylistItemId>, shuffle: bool },
    /// Импортировать файл (M3U/M3U8/XSPF/CSV). `name: None` — из файла или по имени файла.
    /// Работает в фоне: `ImportStarted` → `ImportProgress`… → `ImportFinished`/`ImportFailed`.
    ImportFile { path: String, name: Option<String> },
    CancelImport { job_id: ImportJobId },
    /// Открыть сохранённый отчёт импортированного плейлиста: придёт `Report`.
    GetImportReport { playlist_id: PlaylistId },
    /// Подтвердить сомнительное совпадение.
    ConfirmMatch { item_id: PlaylistItemId },
    /// Отклонить совпадение: строка становится «не найдено» (запись «только метаданные»).
    RejectMatch { item_id: PlaylistItemId },
    /// Найти варианты для строки (локально и в сетевых источниках): придёт `MatchOptions`.
    FindMatches { item_id: PlaylistItemId },
    /// Выбрать другую копию/запись для строки («Другая копия»). Временная запись сохраняется ядром.
    ChooseMatch { item_id: PlaylistItemId, recording_id: RecordingId, candidate_id: Option<CandidateId> },
    /// Обновить по сети тексты, обложки и исполнителей всех записей плейлиста, по одной записи
    /// за раз. Повторная команда во время обновления его отменяет. Придут `RefreshProgress`.
    RefreshMetadata { playlist_id: PlaylistId },
    /// Скачать и закрепить офлайн все сетевые копии плейлиста (строки с локальным файлом и «только метаданные» пропускаются). Придут `DownloadAllQueued` и `DownloadProgress`; повторная команда во время загрузки её отменяет.
    DownloadAll { playlist_id: PlaylistId },
    /// Добавить в «Избранное» все играбельные треки плейлиста (строки «только метаданные»
    /// пропускаются). Порядок как в плейлисте: первая строка — самая новая в «Избранном».
    /// Предлагается после импорта лайков из сервиса. Придёт `AddedToFavorites`.
    AddToFavorites { playlist_id: PlaylistId },
    /// «Добавить в фонотеку»: просмотр становится обычным плейлистом. Придут `Created` и `List`.
    KeepPreview { playlist_id: PlaylistId },
    /// С просмотра ушли, не добавив: он удаляется (и его загрузка, если идёт, отменяется).
    DiscardPreview { playlist_id: PlaylistId },
}

#[derive(Clone, Debug)]
pub enum PlaylistEvent {
    /// Полный список плейлистов (после запроса и после любого изменения).
    List { rows: Vec<PlaylistRow> },
    /// Создан плейлист (по `Create` или импорту) — UI может сразу его открыть.
    Created { playlist_id: PlaylistId },
    /// Содержимое плейлиста (после `Open` и после изменений открытого плейлиста).
    Detail { playlist: PlaylistRow, items: Vec<PlaylistTrackRow> },
    /// Создан просмотр (по ссылке или из файла), треки ещё грузятся — UI сразу его открывает.
    /// Конец загрузки — `AdapterImport` (`Done`/`Failed`) или `ImportFinished`/`ImportFailed`.
    PreviewOpened { playlist_id: PlaylistId },
    /// Удалён — UI закрывает экран, если он открыт.
    Deleted { playlist_id: PlaylistId },
    ImportStarted { job_id: ImportJobId, path: String, total: u32 },
    /// Троттлится до ≤ 4 Гц.
    ImportProgress { job_id: ImportJobId, processed: u32, total: u32, found: u32, doubtful: u32, not_found: u32 },
    ImportFinished { job_id: ImportJobId, report: ImportReport },
    /// Ошибка разбора/чтения файла или отмена (`message` — для пользователя).
    ImportFailed { job_id: ImportJobId, message: String },
    /// Сохранённый отчёт (после `GetImportReport`).
    Report { report: ImportReport },
    /// Строка отчёта изменилась (после `ConfirmMatch`/`RejectMatch`/`ChooseMatch`).
    ReportRowUpdated { playlist_id: PlaylistId, row: Box<ImportReportRow> },
    /// Варианты для строки (после `FindMatches`); временные записи — как в поиске.
    MatchOptions { item_id: PlaylistItemId, rows: Vec<SearchRecordingRow>, done: bool },
    /// Плейлист сохранён в M3U8 (`ExportM3u`): `written` строк записано, `skipped` — без локального
    /// файла (сетевые копии и «только метаданные»). Ошибка записи приходит как `CoreEvent::Error`.
    Exported { playlist_id: PlaylistId, path: String, written: u32, skipped: u32 },
    /// Ход `RefreshMetadata`: обработано `done` из `total`. `done == total` — обновление закончено
    /// (или отменено: тогда `cancelled`).
    RefreshProgress { playlist_id: PlaylistId, done: u32, total: u32, cancelled: bool },
    /// Ответ на `DownloadAll`: `queued` — загрузки начаты (или уже идут), `already` — строки уже
    /// локальные или закреплённые офлайн и пропущены.
    DownloadAllQueued { playlist_id: PlaylistId, queued: u32, already: u32 },
    /// Ход «Скачать всё»: `done` из `total` загрузок закончились (`failed` из них неудачно).
    /// `running: false` — всё закончилось или отменено повторным `DownloadAll`. `downloaded` —
    /// кандидаты, чьи файлы стали готовы с прошлого события (значок «скачан» у строк).
    DownloadProgress {
        playlist_id: PlaylistId,
        done: u32,
        failed: u32,
        total: u32,
        running: bool,
        downloaded: Vec<CandidateId>,
    },
    /// Ответ на `AddToFavorites`: `added` новых в «Избранном» из `total` играбельных треков
    /// (остальные уже были там).
    AddedToFavorites { playlist_id: PlaylistId, added: u32, total: u32 },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_strings_round_trip() {
        for m in [
            MatchMethod::LocalPath,
            MatchMethod::Isrc,
            MatchMethod::FuzzyLocal,
            MatchMethod::FuzzyRemote,
            MatchMethod::Manual,
            MatchMethod::None,
        ] {
            assert_eq!(MatchMethod::from_db(m.as_db()), Some(m));
        }
        for k in [PlaylistKind::Manual, PlaylistKind::Imported] {
            assert_eq!(PlaylistKind::from_db(k.as_db()), Some(k));
        }
        for f in [PlaylistImportFormat::M3u, PlaylistImportFormat::Xspf, PlaylistImportFormat::Csv, PlaylistImportFormat::Json] {
            assert_eq!(PlaylistImportFormat::from_db(f.as_db()), Some(f));
        }
        assert_eq!(MatchMethod::from_db("x"), None);
    }
}
