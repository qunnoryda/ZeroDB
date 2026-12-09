//! Статистика прослушиваний (экран «Статистика»): выбранный период, сводка, топы и график за 7 дней.
//! Данные считает ядро (`LibraryCommand::GetStats`); здесь — подписи и модели для Slint.

use std::rc::Rc;

use chrono::{Datelike, Duration as ChronoDuration, Local};
use core_model::i18n::{tr, trf};
use core_model::*;
use slint::{ModelRc, VecModel};

use super::Presenter;
use crate::{AppWindow, StatsArtistData, StatsDayData, StatsTrackData};

/// Подпись дня графика (`num_days_from_monday`: 0 — понедельник).
fn weekday_label(index: usize) -> String {
    match index {
        0 => tr("Пн"),
        1 => tr("Вт"),
        2 => tr("Ср"),
        3 => tr("Чт"),
        4 => tr("Пт"),
        5 => tr("Сб"),
        _ => tr("Вс"),
    }
}

pub(super) struct StatsState {
    pub(super) period: StatsPeriod,
    days_model: Rc<VecModel<StatsDayData>>,
    tracks_model: Rc<VecModel<StatsTrackData>>,
    artists_model: Rc<VecModel<StatsArtistData>>,
}

impl StatsState {
    pub(super) fn new(ui: &AppWindow) -> Self {
        let s = Self {
            period: StatsPeriod::Week,
            days_model: Rc::new(VecModel::default()),
            tracks_model: Rc::new(VecModel::default()),
            artists_model: Rc::new(VecModel::default()),
        };
        ui.set_stats_days(ModelRc::from(s.days_model.clone()));
        ui.set_stats_tracks(ModelRc::from(s.tracks_model.clone()));
        ui.set_stats_artists(ModelRc::from(s.artists_model.clone()));
        ui.set_stats_period(s.period.index() as i32);
        s
    }
}

/// Длительность для экрана: «12 ч 30 мин», «45 мин».
pub fn fmt_listened(ms: i64) -> String {
    let minutes = ms.max(0) / 60_000;
    if minutes >= 60 { trf("{} ч {} мин", &[&(minutes / 60), &(minutes % 60)]) } else { trf("{} мин", &[&minutes]) }
}

/// Смещение локального времени от UTC в минутах (UTC+3 = 180): ядро считает дни и часы по нему.
fn local_offset_min() -> i32 {
    Local::now().offset().local_minus_utc() / 60
}

impl Presenter {
    /// Открыт экран «Статистика»: данные запрашиваются заново (прослушивания могли появиться).
    pub fn stats_opened(&self) {
        self.request_stats();
    }

    /// Переключатель периода: 0 Неделя, 1 Месяц, 2 Год, 3 Всё время.
    pub fn stats_period_picked(&mut self, index: i32) {
        self.stats.period = StatsPeriod::from_index(usize::try_from(index).unwrap_or(0));
        if let Some(ui) = self.ui() {
            ui.set_stats_period(self.stats.period.index() as i32);
        }
        self.request_stats();
    }

    /// Клик по треку в «Топ треков»: играет только он, очередь не меняется (как строка истории).
    pub fn stats_play(&self, recording_id: i32) {
        self.core.send(UiCommand::PlayRecording {
            recording_id: RecordingId(i64::from(recording_id)),
            candidate_id: None,
            enqueue_mode: EnqueueMode::PlayNow,
        });
    }

    fn request_stats(&self) {
        self.core.send(UiCommand::Library(LibraryCommand::GetStats {
            period: self.stats.period,
            tz_offset_min: local_offset_min(),
        }));
    }

    /// Ответ ядра. Ответ на другой период (запоздавший) пропускаем.
    pub(super) fn apply_stats(&mut self, ui: &AppWindow, period: StatsPeriod, s: StatsSummary) {
        if period != self.stats.period {
            return;
        }
        ui.set_stats_listened(fmt_listened(s.listened_ms).into());
        ui.set_stats_plays_count(i32::try_from(s.plays).unwrap_or(i32::MAX));
        ui.set_stats_empty(s.plays == 0);

        // График: последние 7 локальных дней, [6] — сегодня; высота — доля от самого большого дня.
        let today = Local::now().date_naive();
        let max = s.week_ms.iter().copied().max().unwrap_or(0);
        let days: Vec<StatsDayData> = s
            .week_ms
            .iter()
            .enumerate()
            .map(|(i, &ms)| {
                let date = today - ChronoDuration::days(6 - i as i64);
                StatsDayData {
                    label: weekday_label(date.weekday().num_days_from_monday() as usize).into(),
                    value: if ms > 0 { fmt_listened(ms).into() } else { "".into() },
                    ratio: if max > 0 { ms as f32 / max as f32 } else { 0.0 },
                }
            })
            .collect();
        self.stats.days_model.set_vec(days);

        let tracks: Vec<StatsTrackData> = s
            .top_tracks
            .iter()
            .enumerate()
            .map(|(i, t)| StatsTrackData {
                recording_id: i32::try_from(t.recording_id.0).unwrap_or(-1),
                rank: i as i32 + 1,
                title: t.title.as_str().into(),
                artist: t.artist.as_str().into(),
                plays: i32::try_from(t.plays).unwrap_or(i32::MAX),
            })
            .collect();
        self.stats.tracks_model.set_vec(tracks);

        let artists: Vec<StatsArtistData> = s
            .top_artists
            .iter()
            .enumerate()
            .map(|(i, a)| StatsArtistData {
                name: a.name.as_str().into(),
                rank: i as i32 + 1,
                plays: i32::try_from(a.plays).unwrap_or(i32::MAX),
            })
            .collect();
        self.stats.artists_model.set_vec(artists);
    }
}

#[cfg(test)]
mod tests {
    use super::fmt_listened;

    #[test]
    fn listened_time_format() {
        assert_eq!(fmt_listened(0), "0 мин");
        assert_eq!(fmt_listened(45 * 60_000), "45 мин");
        assert_eq!(fmt_listened((12 * 60 + 30) * 60_000), "12 ч 30 мин");
    }
}
