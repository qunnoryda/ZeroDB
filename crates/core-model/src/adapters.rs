//! Внешние адаптеры (`docs/adapters.md`) и аккаунты в них.
//!
//! Адаптер — программа пользователя. Ядро вызывает её по JSON-RPC, данные входа хранит сам адаптер.
//! Каждый сервис адаптера (например, «YouTube», «SoundCloud») — отдельный источник поиска
//! `ProviderId::ExternalAdapter { adapter_id: "<адаптер>/<сервис>" }`.

use crate::ProviderId;

/// Состояние аккаунта в сервисе адаптера.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccountState {
    /// Ещё не спрашивали адаптер (сразу после старта).
    Unknown,
    NotConnected,
    /// Идёт вход (адаптер открыл браузер); отменяется `CancelConnect`.
    Connecting,
    Connected,
    /// Адаптер ответил «нужен вход» на запрос при подключённом аккаунте.
    Expired,
    /// Ошибка последнего вызова (текст для пользователя).
    Error(String),
}

/// Сервис адаптера.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterServiceRow {
    /// Источник поиска этого сервиса (для чипа поиска и бейджа источника).
    pub provider_id: ProviderId,
    /// Идентификатор сервиса в адаптере (`youtube`).
    pub service: String,
    /// Название для интерфейса (`YouTube`).
    pub title: String,
    /// У сервиса есть вход в аккаунт.
    pub has_account: bool,
    pub account: AccountState,
    pub display_name: Option<String>,
    /// Протокол 1.2: лайки и плейлисты аккаунта (`Collections`).
    pub collections: bool,
    /// Протокол 1.2: импорт плейлиста по ссылке (`ImportPlaylist`).
    pub playlists: bool,
}

/// Лайки или плейлист аккаунта в сервисе адаптера.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollectionRow {
    /// Передаётся в `ImportPlaylist` как есть.
    pub id: String,
    pub title: String,
    pub likes: bool,
    pub count: Option<u32>,
}

/// Ход импорта плейлиста из сервиса адаптера.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdapterImportState {
    Started,
    Done { playlist_id: crate::PlaylistId, title: String, count: u32 },
    Failed { message: String },
}

/// Установленный адаптер.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterRow {
    pub adapter_id: String,
    /// Имя из `adapter.capabilities` (до первого ответа — имя файла).
    pub name: String,
    pub version: String,
    /// Путь к файлу адаптера.
    pub path: String,
    pub services: Vec<AdapterServiceRow>,
    /// Адаптер не запустился или ответил не по протоколу.
    pub error: Option<String>,
    /// Ждём ответа на `adapter.capabilities`.
    pub checking: bool,
}

#[derive(Clone, Debug)]
pub enum AdapterCommand {
    /// Запросить `AdaptersState`.
    List,
    /// Установить адаптер по пути к файлу (после предупреждения в UI). Файл не копируется.
    Install { path: String },
    Remove { adapter_id: String },
    /// Перечитать возможности и состояние аккаунтов.
    Refresh { adapter_id: String },
    /// Войти в аккаунт сервиса (после предупреждения о рисках в UI). Таймаут 300 с.
    /// `profile` — профиль SoundCloud (ссылка или имя, протокол 1.3); для остальных — None.
    Connect { adapter_id: String, service: String, profile: Option<String> },
    CancelConnect { adapter_id: String, service: String },
    Disconnect { adapter_id: String, service: String },
    /// Лайки и плейлисты аккаунта: придёт `CoreEvent::AdapterCollections`.
    Collections { adapter_id: String, service: String },
    /// Открыть плейлист сервиса (id из `Collections` или ссылка) просмотром: сразу придёт
    /// `PlaylistEvent::PreviewOpened` (пустой плейлист-просмотр, его можно открыть), затем
    /// `CoreEvent::AdapterImport` — треки на месте. В фонотеку он попадает только по
    /// `PlaylistCommand::KeepPreview`. `title` — название, если уже известно (из выдачи поиска).
    ImportPlaylist { adapter_id: String, service: String, id_or_url: String, title: String },
}

/// Папка, из которой ядро принимает файлы, скачанные адаптерами (`adapter.resolve` → `file`):
/// `%TEMP%\ZeroDB-adapters`. Файлы из других мест не принимаются.
pub fn adapter_files_dir() -> std::path::PathBuf {
    std::env::temp_dir().join("ZeroDB-adapters")
}

/// Префикс «ссылки» на файл адаптера в `DownloadSpec::url`; загрузчик копирует такой файл.
pub const ADAPTER_FILE_PREFIX: &str = "file:";

/// Файл лежит в [`adapter_files_dir`] (после разрешения `..` и ссылок).
pub fn is_adapter_file(path: &std::path::Path) -> bool {
    match (path.canonicalize(), adapter_files_dir().canonicalize()) {
        (Ok(p), Ok(dir)) => p.starts_with(dir) && p.is_file(),
        _ => false,
    }
}

/// `ProviderId` сервиса адаптера.
pub fn adapter_provider_id(adapter_id: &str, service: &str) -> ProviderId {
    ProviderId::ExternalAdapter { adapter_id: format!("{adapter_id}/{service}") }
}

/// Обратное к [`adapter_provider_id`]: (адаптер, сервис).
pub fn split_adapter_provider(pid: &ProviderId) -> Option<(&str, &str)> {
    match pid {
        ProviderId::ExternalAdapter { adapter_id } => adapter_id.split_once('/'),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_id_round_trip() {
        let pid = adapter_provider_id("ytdlp", "youtube");
        assert_eq!(split_adapter_provider(&pid), Some(("ytdlp", "youtube")));
        assert_eq!(split_adapter_provider(&ProviderId::Jamendo), None);
    }
}
