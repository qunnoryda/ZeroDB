//! Страница «Профиль»: что рассказать о слушателе. Считает `storage::Db::profile_summary`,
//! правила те же, что в приложении для Android (`ProfileScreen.kt`).

use crate::{CoverKey, RecordingId};

/// Границы дней для расчёта, мс Unix. Их задаёт интерфейс по местному времени: сутки со сменой
/// часов длятся не 24 часа, поэтому смещения от UTC мало.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileQuery {
    /// Записи с временем позже этого не считаются.
    pub now_ms: i64,
    /// Начало каждого из последних 7 дней, `[6]` — сегодня.
    pub week_starts_ms: [i64; 7],
    /// Начало первого из последних 30 дней.
    pub recent_from_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileArtist {
    pub name: String,
    pub plays: u32,
    pub cover_key: Option<CoverKey>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileTrack {
    pub recording_id: RecordingId,
    pub title: String,
    pub artist: String,
    pub plays: u32,
    pub cover_key: Option<CoverKey>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProfileSummary {
    /// Всего прослушано, мс.
    pub listened_ms: i64,
    pub plays: u32,
    /// Лайкнутые песни без повторов.
    pub likes: u32,
    pub first_played_ms: Option<i64>,
    /// Прослушано за каждый из последних 7 дней, мс; `[6]` — сегодня.
    pub week_ms: [i64; 7],
    /// Исполнители и песни — за последние 30 дней; иначе за всё время.
    pub recent: bool,
    pub artists: Vec<ProfileArtist>,
    pub tracks: Vec<ProfileTrack>,
}
