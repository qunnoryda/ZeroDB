//! «Главная» (2.0): новые релизы любимых исполнителей, «давно не слушали», итоги месяца и года.
//! Команды и события между экраном и ядром (`core/src/service/home.rs`). Даты — календарные дни
//! от эпохи; локальное время — смещение UTC в минутах, как в статистике (`stats`).

use crate::{CoverKey, LibraryTrackRow, OnlineAlbum, RecordingId, StatsArtist, StatsTrack};

/// Сутки в миллисекундах.
pub const DAY_MS: i64 = 86_400_000;

/// Команды экрана «Главная».
#[derive(Clone, Debug)]
pub enum HomeCommand {
    /// Открыт экран: итоги месяца и года пересчитываются, новые релизы — из кеша или из сети.
    Open { tz_offset_min: i32 },
    /// «Давно не слушали»: случайная выборка (экран запрашивает один раз за сеанс).
    LoadForgotten,
    /// Открыть микс: ответ — `HomeEvent::MixOpened`.
    OpenMix { id: String },
    /// Играть микс: очередь заменяется его треками. `start` — с какого трека (место в списке микса).
    PlayMix { id: String, start: Option<usize>, shuffle: bool },
    /// Сохранить микс обычным плейлистом с именем `name` (имя составляет экран).
    SaveMix { id: String, name: String },
}

/// Время суток по часам пользователя.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DayPart {
    /// 5:00–11:59
    Morning,
    /// 12:00–17:59
    Day,
    /// 18:00–22:59
    Evening,
    /// 23:00–4:59
    Night,
}

impl DayPart {
    pub fn from_hour(hour: u32) -> Self {
        match hour % 24 {
            5..=11 => Self::Morning,
            12..=17 => Self::Day,
            18..=22 => Self::Evening,
            _ => Self::Night,
        }
    }
}

/// На чём собран микс. Название и подпись по нему составляет экран (перевод — там же).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MixKind {
    /// «Микс дня»: любимое и частое последних недель, немного нового.
    Daily,
    /// По исполнителю: он и похожие на него.
    Artist { name: String },
    /// По песне: она первая, дальше похожее.
    Track { title: String, artist: String },
    /// По жанру из тегов фонотеки.
    Genre { name: String },
    /// Что обычно слушают в это время суток.
    PartOfDay { part: DayPart },
    /// «Открытия»: ещё не игранное от исполнителей, похожих на любимых.
    Discover,
    /// «Из прошлого»: слушали часто, но давно.
    Rewind,
}

/// Микс на «Главной». `id` не меняется, пока набор миксов не пересобран (раз в сутки).
#[derive(Clone, Debug, PartialEq)]
pub struct Mix {
    pub id: String,
    pub kind: MixKind,
    /// До четырёх разных обложек треков микса, самые заметные сначала. Может быть пусто.
    pub covers: Vec<CoverKey>,
    /// До трёх исполнителей для подписи.
    pub artists: Vec<String>,
    pub track_count: u32,
}

/// Трек микса: запись фонотеки или трек из сети (временная запись, как в радио).
#[derive(Clone, Debug, PartialEq)]
pub struct MixTrack {
    pub recording_id: RecordingId,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: Option<u64>,
    pub cover_key: Option<CoverKey>,
    pub is_favorite: bool,
    /// Откуда звук: имя сервиса, как в строках поиска. Пусто — локальный файл.
    pub source: String,
}

/// Итоги периода: сумма, число засчитанных прослушиваний, лучшие исполнитель и трек.
#[derive(Clone, Debug)]
pub struct HomePeriod {
    pub listened_ms: i64,
    pub plays: u32,
    pub top_artist: Option<StatsArtist>,
    pub top_track: Option<StatsTrack>,
}

/// Новый релиз: альбом (как в «Онлайн») и сколько дней назад он вышел (от сегодняшней локальной даты).
#[derive(Clone, Debug)]
pub struct NewRelease {
    pub album: OnlineAlbum,
    pub days_ago: i64,
}

/// События экрана «Главная».
#[derive(Clone, Debug)]
pub enum HomeEvent {
    /// Итоги текущего календарного месяца и года (с начала периода до сейчас).
    Overview { month: HomePeriod, year: HomePeriod },
    /// «Давно не слушали»: фонотечные записи, порядок случайный.
    Forgotten { rows: Vec<LibraryTrackRow> },
    /// Новые релизы за последние 90 дней, новые сначала. Пусто — раздел скрыть (нет данных или сеть выключена).
    Releases { items: Vec<NewRelease> },
    /// Миксы в порядке показа. Пусто — раздел скрыть: слушали ещё слишком мало.
    Mixes { items: Vec<Mix> },
    /// Содержимое микса (ответ на `OpenMix`).
    MixOpened { mix: Mix, tracks: Vec<MixTrack> },
}

/// Календарная дата → дни от 1970-01-01 (алгоритм Хиннанта; месяц 1–12).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (i64::from(m) + 9) % 12; // март = 0
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Дни от 1970-01-01 → (год, месяц 1–12, день 1–31).
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Дата `YYYY-MM-DD` (как в Deezer) → дни от эпохи. Неполная или испорченная дата — `None`.
pub fn parse_date_days(s: &str) -> Option<i64> {
    let mut it = s.trim().split('-');
    let y: i64 = it.next()?.parse().ok()?;
    let m: u32 = it.next()?.parse().ok()?;
    let d: u32 = it.next()?.parse().ok()?;
    if it.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(days_from_civil(y, m, d))
}

/// Локальный календарный день (дни от эпохи) момента `now_ms` при смещении `tz_offset_min` (UTC+3 = 180).
pub fn local_day(now_ms: i64, tz_offset_min: i32) -> i64 {
    (now_ms + i64::from(tz_offset_min) * 60_000).div_euclid(DAY_MS)
}

/// Начало локального дня `day` в мс Unix.
pub fn local_day_start_ms(day: i64, tz_offset_min: i32) -> i64 {
    day * DAY_MS - i64::from(tz_offset_min) * 60_000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_parts_cover_the_clock() {
        let parts: Vec<DayPart> = [4, 5, 11, 12, 17, 18, 22, 23, 0].into_iter().map(DayPart::from_hour).collect();
        use DayPart::*;
        assert_eq!(parts, [Night, Morning, Morning, Day, Day, Evening, Evening, Night, Night]);
    }

    #[test]
    fn epoch_and_known_dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(1970, 1, 2), 1);
        // 2000-03-01 минус 2000-02-29 — один день (високосный год).
        assert_eq!(parse_date_days("2000-03-01").unwrap() - parse_date_days("2000-02-29").unwrap(), 1);
    }

    #[test]
    fn civil_round_trip() {
        for day in [-800_000i64, -1, 0, 59, 60, 11_000, 20_000, 30_000] {
            let (y, m, d) = civil_from_days(day);
            assert_eq!(days_from_civil(y, m, d), day, "день {day}");
        }
        assert_eq!(civil_from_days(days_from_civil(2026, 12, 9)), (2026, 12, 9));
    }

    #[test]
    fn parse_date_rejects_garbage() {
        assert!(parse_date_days("2026-11-03").is_some());
        assert_eq!(parse_date_days("2026-13-01"), None);
        assert_eq!(parse_date_days("0000-00-00"), None);
        assert_eq!(parse_date_days("2026"), None);
        assert_eq!(parse_date_days("2026-01-01-01"), None);
        assert_eq!(parse_date_days("не дата"), None);
    }

    #[test]
    fn local_day_follows_offset() {
        // 23:30 UTC 2026-01-01 — уже 2 января в UTC+3.
        let now = days_from_civil(2026, 1, 1) * DAY_MS + 23 * 3_600_000 + 30 * 60_000;
        assert_eq!(local_day(now, 180), days_from_civil(2026, 1, 2));
        assert_eq!(local_day(now, 0), days_from_civil(2026, 1, 1));
        assert_eq!(local_day_start_ms(days_from_civil(2026, 1, 2), 180), days_from_civil(2026, 1, 1) * DAY_MS + 21 * 3_600_000);
    }
}
