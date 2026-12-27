//! Онлайн-данные исполнителя и релизов (Deezer, без ключа): фото, популярные треки, релизы.
//!
//! Треки приходят строками единого поиска с временными id записей (как выдача поиска): их можно
//! играть и ставить в очередь, ядро сохранит запись в фонотеку при первом использовании.

use crate::{CoverKey, SearchRecordingRow};

/// Тип релиза.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReleaseKind {
    Album,
    Single,
    Ep,
    Compilation,
}

impl ReleaseKind {
    /// По `record_type` Deezer (`album`, `single`, `ep`, `compile`).
    pub fn from_deezer(s: &str) -> Self {
        match s {
            "single" => Self::Single,
            "ep" => Self::Ep,
            "compile" | "compilation" => Self::Compilation,
            _ => Self::Album,
        }
    }

    pub fn label(self) -> String {
        use crate::i18n::tr;
        match self {
            Self::Album => tr("Альбом"),
            Self::Single => tr("Сингл"),
            Self::Ep => "EP".to_string(),
            Self::Compilation => tr("Сборник"),
        }
    }
}

/// Релиз исполнителя.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OnlineRelease {
    /// Id релиза в Deezer (для `OnlineCommand::OpenRelease`).
    pub id: u64,
    pub title: String,
    pub kind: ReleaseKind,
    /// `YYYY-MM-DD`, может быть пустой.
    pub release_date: String,
    pub cover_key: Option<CoverKey>,
}

impl OnlineRelease {
    /// Год выпуска или пусто.
    pub fn year(&self) -> &str {
        self.release_date.get(..4).filter(|y| y.bytes().all(|b| b.is_ascii_digit())).unwrap_or("")
    }
}

/// Исполнитель в сети.
#[derive(Clone, Debug)]
pub struct ArtistOnline {
    /// Имя, которое запрашивали (по нему UI сверяет, та ли это страница).
    pub query: String,
    /// Имя в каталоге.
    pub name: String,
    pub picture_key: Option<CoverKey>,
    pub fans: Option<u64>,
    /// Популярные треки (до 10).
    pub top: Vec<SearchRecordingRow>,
    /// Все релизы, новые сначала.
    pub releases: Vec<OnlineRelease>,
    /// Число альбомов каталога (релизы типа «альбом», без повторов explicit/clean).
    pub album_count: u32,
    /// Число треков всей дискографии, если Deezer его отдал; иначе `None`.
    pub track_count: Option<u32>,
    /// Треки можно слушать: установлен адаптер с сервисом Deezer.
    pub playable: bool,
}

/// Релиз с треклистом.
#[derive(Clone, Debug)]
pub struct OnlineReleaseDetail {
    pub release: OnlineRelease,
    pub artist: String,
    pub tracks: Vec<SearchRecordingRow>,
    pub playable: bool,
}

/// Релиз каталога вместе с исполнителем: строка поиска альбомов и сохранённый («лайкнутый») релиз.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OnlineAlbum {
    pub release: OnlineRelease,
    pub artist: String,
}

/// Публичный плейлист из сети (Deezer, YouTube, SoundCloud…): строка выдачи «Плейлисты».
/// Открывается импортом по ссылке через сервис адаптера, поэтому здесь только то, что нужно для плитки.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OnlinePlaylist {
    /// Адаптер и его сервис, через которые плейлист импортируется (`zerodb-ytdlp` + `deezer`, `youtube`…).
    pub adapter_id: String,
    pub service: String,
    /// Ссылка на плейлист (для импорта, она же — ключ без повторов).
    pub url: String,
    pub title: String,
    /// Автор плейлиста (пустой, если сервис не отдал).
    pub owner: String,
    /// Число треков, если известно.
    pub track_count: Option<u32>,
    pub cover_key: Option<CoverKey>,
}

#[derive(Clone, Debug)]
pub enum OnlineCommand {
    /// Найти исполнителя по имени: придёт `OnlineEvent::Artist`.
    Artist { name: String },
    /// Треклист релиза: придёт `OnlineEvent::Release`.
    OpenRelease { release_id: u64 },
    /// Альбомы каталога по запросу поиска: придёт `OnlineEvent::Albums`.
    SearchAlbums { query: String },
    /// Публичные плейлисты по запросу поиска: придёт по `OnlineEvent::Playlists` от каждого сервиса
    /// (Deezer и сервисы адаптеров, умеющие искать плейлисты); выдачи складываются.
    SearchPlaylists { query: String },
    /// Сохранить релиз в избранное (без сети): придёт `OnlineEvent::SavedReleases`.
    SaveRelease(OnlineAlbum),
    /// Убрать релиз из избранного: придёт `OnlineEvent::SavedReleases`.
    ForgetRelease { release_id: u64 },
}

#[derive(Clone, Debug)]
pub enum OnlineEvent {
    Artist(ArtistOnline),
    /// Исполнителя не нашли или сеть не ответила; `message` — для пользователя.
    ArtistFailed { query: String, message: String },
    Release(OnlineReleaseDetail),
    ReleaseFailed { release_id: u64, message: String },
    /// Альбомы по запросу (пусто — ничего не нашли или сеть не ответила).
    Albums { query: String, albums: Vec<OnlineAlbum> },
    /// Публичные плейлисты по запросу (пусто — ничего не нашли или сеть не ответила).
    Playlists { query: String, playlists: Vec<OnlinePlaylist> },
    /// Сохранённые релизы, недавно сохранённые сначала (при старте и после каждого изменения).
    SavedReleases(Vec<OnlineAlbum>),
    /// Число треков дискографии досчитано после `Artist` (по запросу к каждому релизу).
    ArtistTracks { query: String, track_count: u32 },
}
