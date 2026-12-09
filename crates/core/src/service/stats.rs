//! Статистика прослушиваний (экран «Статистика»): диапазон периода от текущего времени и выборка из фонотеки.

use core_model::i18n::{trf};
use std::time::{SystemTime, UNIX_EPOCH};

use core_model::*;

use super::Core;

/// Сколько треков и исполнителей показывать в топах.
const STATS_TOP_N: u32 = 10;
const DAY_MS: i64 = 86_400_000;

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Диапазон `[from, to)` периода в мс Unix. Периоды — последние N локальных дней, включая сегодня:
/// начало — полночь первого дня, конец — «бесконечность». «Всё время» начинается с эпохи.
fn stats_range(period: StatsPeriod, now: i64, tz_offset_min: i32) -> (i64, i64) {
    let off = i64::from(tz_offset_min) * 60_000;
    let today = (now + off).div_euclid(DAY_MS);
    let from = match period.days() {
        Some(days) => (today - i64::from(days) + 1) * DAY_MS - off,
        None => 0,
    };
    (from, i64::MAX)
}

impl Core {
    /// Присылает `LibraryEvent::Stats` за период (см. `stats_range`).
    pub(super) fn send_stats(&self, period: StatsPeriod, tz_offset_min: i32) {
        let now = now_ms();
        let (from, to) = stats_range(period, now, tz_offset_min);
        match self.db.stats_summary(from, to, now, tz_offset_min, STATS_TOP_N) {
            Ok(summary) => self.emit(CoreEvent::Library(LibraryEvent::Stats { period, summary })),
            Err(e) => self.error(trf("Не удалось посчитать статистику: {}", &[&e])),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = DAY_MS;

    #[test]
    fn week_starts_at_local_midnight_six_days_back() {
        // now = 10:00 UTC дня 20000; локально UTC+3 — 13:00 того же дня.
        let now = 20_000 * DAY + 10 * 3_600_000;
        let (from, to) = stats_range(StatsPeriod::Week, now, 180);
        // Локальный «сегодня» начинается в 21:00 UTC предыдущего дня; неделя — на 6 дней раньше.
        assert_eq!(from, (20_000 - 6) * DAY - 3 * 3_600_000);
        assert_eq!(to, i64::MAX);
        assert!(from <= now && now < to);
    }

    #[test]
    fn all_time_starts_at_epoch() {
        let (from, _) = stats_range(StatsPeriod::All, 20_000 * DAY, 0);
        assert_eq!(from, 0);
    }

    #[test]
    fn month_and_year_span_their_days() {
        let now = 20_000 * DAY + 1;
        assert_eq!(stats_range(StatsPeriod::Month, now, 0).0, (20_000 - 29) * DAY);
        assert_eq!(stats_range(StatsPeriod::Year, now, 0).0, (20_000 - 364) * DAY);
    }
}
