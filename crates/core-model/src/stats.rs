//! Статистика прослушиваний (экран «Статистика»): периоды и сводка. Считает `storage::Db::stats_summary`.
//! Засчитываются только прослушивания не короче порога (см. `storage::stats`).

use crate::RecordingId;

/// Период статистики. Неделя, месяц и год — последние N локальных дней, включая сегодня.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum StatsPeriod {
    Week,
    Month,
    Year,
    /// Всё время.
    All,
}

impl StatsPeriod {
    /// Порядок переключателя периодов на экране.
    pub const ALL: [StatsPeriod; 4] = [StatsPeriod::Week, StatsPeriod::Month, StatsPeriod::Year, StatsPeriod::All];

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|p| *p == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or(StatsPeriod::Week)
    }

    /// Сколько последних локальных дней входит в период; `None` — всё время.
    pub fn days(self) -> Option<u32> {
        match self {
            StatsPeriod::Week => Some(7),
            StatsPeriod::Month => Some(30),
            StatsPeriod::Year => Some(365),
            StatsPeriod::All => None,
        }
    }
}

/// Строка «Топ треков»: сколько раз засчитано и сколько мс прослушано за период.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatsTrack {
    pub recording_id: RecordingId,
    pub title: String,
    pub artist: String,
    pub plays: u32,
    pub listened_ms: i64,
}

/// Строка «Топ исполнителей». Группировка по имени без учёта регистра.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatsArtist {
    pub name: String,
    pub plays: u32,
    pub listened_ms: i64,
}

/// Сводка статистики за период.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatsSummary {
    /// Всего прослушано за период, мс.
    pub listened_ms: i64,
    /// Засчитанных прослушиваний за период.
    pub plays: u32,
    pub top_tracks: Vec<StatsTrack>,
    pub top_artists: Vec<StatsArtist>,
    /// Прослушано за каждый из последних 7 локальных дней, мс; `[0]` — самый ранний, `[6]` — сегодня.
    /// Не зависит от выбранного периода.
    pub week_ms: [i64; 7],
    /// Прослушано по часам суток (локальное время), мс; считается за тот же период.
    pub hours_ms: [i64; 24],
}
