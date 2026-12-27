//! Страница «Профиль»: цифры слушателя, последние 7 дней, любимые исполнители и песни.
//! Считает ядро (`LibraryCommand::GetProfile`); здесь — границы дней по местному времени, подписи и модели.
//! Последний ответ остаётся в моделях, поэтому страница открывается сразу, а новый заменяет его только при отличиях.

use std::rc::Rc;

use chrono::{DateTime, Datelike, Days, Local, NaiveDate, TimeZone};
use core_model::i18n::{Lang, current, tr, trf, trn};
use core_model::*;
use slint::{ComponentHandle, Image, Model, ModelRc, VecModel};

use super::stats::fmt_listened;
use super::{Presenter, ROW_COVER_PX, TILE_COVER_PX, artist_label, month_genitive};
use crate::artwork::Target;
use crate::{AppWindow, ProfileArtistData, ProfileDayData, ProfileInfo, ProfileTrackData};

pub(super) const PAGE_PROFILE: i32 = 18;
const HOUR_MS: i64 = 3_600_000;

#[derive(Default)]
pub(super) struct ProfileState {
    /// Почта вошедшего; пусто — не вошёл, показывать нечего.
    account: String,
    /// Что сейчас в моделях: день, язык и ответ ядра.
    shown: Option<(NaiveDate, Lang, ProfileSummary)>,
    artists: Rc<VecModel<ProfileArtistData>>,
    tracks: Rc<VecModel<ProfileTrackData>>,
    days: Rc<VecModel<ProfileDayData>>,
}

impl ProfileState {
    pub(super) fn new(ui: &AppWindow) -> Self {
        let s = Self::default();
        let g = ui.global::<ProfileInfo>();
        g.set_artists(ModelRc::from(s.artists.clone()));
        g.set_tracks(ModelRc::from(s.tracks.clone()));
        g.set_days(ModelRc::from(s.days.clone()));
        s
    }

    pub(super) fn cover_key(&self, t: Target) -> Option<CoverKey> {
        let (_, _, p) = self.shown.as_ref()?;
        match t {
            Target::ProfileArtist(i) => p.artists.get(i)?.cover_key.clone(),
            Target::ProfileTrack(i) => p.tracks.get(i)?.cover_key.clone(),
            _ => None,
        }
    }

    pub(super) fn set_image(&self, t: Target, img: Image, has: bool) {
        match t {
            Target::ProfileArtist(i) => {
                if let Some(mut d) = self.artists.row_data(i) {
                    d.cover = img;
                    d.has_cover = has;
                    self.artists.set_row_data(i, d);
                }
            }
            Target::ProfileTrack(i) => {
                if let Some(mut d) = self.tracks.row_data(i) {
                    d.cover = img;
                    d.has_cover = has;
                    self.tracks.set_row_data(i, d);
                }
            }
            _ => {}
        }
    }
}

/// Начало местных суток, мс Unix. Если полночь пропала при переводе часов — первый существующий час после неё.
fn day_start<Tz: TimeZone>(day: NaiveDate, zone: &Tz) -> i64 {
    (0..24)
        .filter_map(|h| day.and_hms_opt(h, 0, 0))
        .find_map(|t| zone.from_local_datetime(&t).earliest())
        .map_or(0, |t| t.timestamp_millis())
}

fn query<Tz: TimeZone>(now: &DateTime<Tz>) -> ProfileQuery {
    let today = now.date_naive();
    let back = |days: u64| day_start(today.checked_sub_days(Days::new(days)).unwrap_or(today), &now.timezone());
    ProfileQuery {
        now_ms: now.timestamp_millis(),
        week_starts_ms: std::array::from_fn(|i| back(6 - i as u64)),
        recent_from_ms: back(29),
    }
}

/// Число с разделителем тысяч: «1 234» или «1,234».
fn grouped(n: i64, lang: Lang) -> String {
    let digits = n.to_string();
    let sep = if lang == Lang::En { ',' } else { '\u{a0}' };
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(sep);
        }
        out.push(c);
    }
    out
}

/// «9 декабря 2026 г.» или «December 9, 2026».
fn long_date(d: NaiveDate, lang: Lang) -> String {
    let month = month_genitive(d.month0() as usize);
    if lang == Lang::En { format!("{month} {}, {}", d.day(), d.year()) } else { format!("{} {month} {} г.", d.day(), d.year()) }
}

fn weekday_short(d: NaiveDate) -> String {
    match d.weekday().num_days_from_monday() {
        0 => tr("пн"),
        1 => tr("вт"),
        2 => tr("ср"),
        3 => tr("чт"),
        4 => tr("пт"),
        5 => tr("сб"),
        _ => tr("вс"),
    }
}

fn times(n: u32) -> String {
    trn(i64::from(n), "{n} раз", "{n} раза", "{n} раз")
}

impl Presenter {
    /// Страница открыта: показанное остаётся на месте, пока не придёт свежий расчёт.
    pub fn profile_opened(&self) {
        self.request_profile();
    }

    /// Изменились история, лайки, фонотека или день: открытая страница пересчитывается, закрытая — при открытии.
    pub(super) fn refresh_profile(&self) {
        if self.ui().is_some_and(|ui| ui.get_page() == PAGE_PROFILE) {
            self.request_profile();
        }
    }

    fn request_profile(&self) {
        if !self.profile.account.is_empty() {
            self.core.send(UiCommand::Library(LibraryCommand::GetProfile(query(&Local::now()))));
        }
    }

    /// Вход, выход, другой аккаунт: чужие цифры убираются сразу.
    pub(super) fn profile_account_changed(&mut self, ui: &AppWindow, email: &str) {
        if self.profile.account == email {
            return;
        }
        self.profile.account = email.to_owned();
        self.clear_profile(ui);
        self.refresh_profile();
    }

    fn clear_profile(&mut self, ui: &AppWindow) {
        self.artwork.forget_targets(|t| matches!(t, Target::ProfileArtist(_) | Target::ProfileTrack(_)));
        self.profile.shown = None;
        self.profile.artists.set_vec(Vec::new());
        self.profile.tracks.set_vec(Vec::new());
        self.profile.days.set_vec(Vec::new());
        ui.global::<ProfileInfo>().set_ready(false);
    }

    pub(super) fn apply_profile(&mut self, ui: &AppWindow, p: ProfileSummary) {
        // ответ опоздал: из аккаунта уже вышли
        if self.profile.account.is_empty() {
            return;
        }
        let today = Local::now().date_naive();
        let lang = current();
        let next = Some((today, lang, p));
        if self.profile.shown == next {
            return;
        }
        self.artwork.forget_targets(|t| matches!(t, Target::ProfileArtist(_) | Target::ProfileTrack(_)));
        self.profile.shown = next;
        let Some((_, _, p)) = &self.profile.shown else { return };

        let g = ui.global::<ProfileInfo>();
        let hours = p.listened_ms / HOUR_MS;
        g.set_in_hours(hours > 0);
        g.set_listened(grouped(if hours > 0 { hours } else { p.listened_ms / 60_000 }, lang).into());
        g.set_plays(grouped(i64::from(p.plays), lang).into());
        g.set_likes(grouped(i64::from(p.likes), lang).into());
        let since = p.first_played_ms.and_then(DateTime::from_timestamp_millis).map(|t| t.with_timezone(&Local).date_naive());
        g.set_since(since.map(|d| trf("Первое прослушивание — {}", &[&long_date(d, lang)])).unwrap_or_default().into());
        g.set_empty(p.plays == 0);
        g.set_recent(p.recent);
        g.set_week(fmt_listened(p.week_ms.iter().sum()).into());

        let longest = p.week_ms.iter().copied().max().unwrap_or(0).max(1);
        self.profile.days.set_vec(
            (0u64..7)
                .map(|i| ProfileDayData {
                    label: weekday_short(today.checked_sub_days(Days::new(6 - i)).unwrap_or(today)).into(),
                    value: fmt_listened(p.week_ms[i as usize]).into(),
                    ratio: p.week_ms[i as usize] as f32 / longest as f32,
                })
                .collect::<Vec<_>>(),
        );
        self.profile.artists.set_vec(
            p.artists
                .iter()
                .map(|a| ProfileArtistData { name: a.name.trim().into(), plays: times(a.plays).into(), cover: Image::default(), has_cover: false })
                .collect::<Vec<_>>(),
        );
        self.profile.tracks.set_vec(
            p.tracks
                .iter()
                .map(|t| ProfileTrackData {
                    title: t.title.as_str().into(),
                    artist: artist_label(&t.artist).into(),
                    plays: times(t.plays).into(),
                    cover: Image::default(),
                    has_cover: false,
                })
                .collect::<Vec<_>>(),
        );
        g.set_ready(true);
        // плитки с теми же номерами остаются на месте и сами обложку заново не просят
        for i in 0..self.profile.artists.row_count() {
            self.request_profile_cover(0, i);
        }
        for i in 0..self.profile.tracks.row_count() {
            self.request_profile_cover(1, i);
        }
    }

    /// Любимая песня: играет она, в очереди — весь блок.
    pub fn profile_play(&self, index: usize) {
        if let Some((_, _, p)) = &self.profile.shown {
            self.play_from(p.tracks.iter().map(|t| t.recording_id).collect(), index, false);
        }
    }

    /// kind: 0 — исполнитель, 1 — песня.
    pub fn request_profile_cover(&mut self, kind: i32, index: usize) {
        let (target, px, has) = if kind == 0 {
            (Target::ProfileArtist(index), TILE_COVER_PX, self.profile.artists.row_data(index).map(|d| d.has_cover))
        } else {
            (Target::ProfileTrack(index), ROW_COVER_PX, self.profile.tracks.row_data(index).map(|d| d.has_cover))
        };
        if Self::row_has_cover(has) {
            return;
        }
        if let Some(key) = self.profile.cover_key(target)
            && let Some((img, _)) = self.request(&key, px, target)
        {
            self.profile.set_image(target, img, true);
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::FixedOffset;

    use super::*;

    #[test]
    fn days_start_at_local_midnight() {
        let zone = FixedOffset::east_opt(3 * 3600).unwrap();
        // 27 декабря 00:30 по местному — в UTC ещё 26-е
        let q = query(&zone.with_ymd_and_hms(2026, 12, 27, 0, 30, 0).unwrap());
        let at = |m, d| zone.with_ymd_and_hms(2026, m, d, 0, 0, 0).unwrap().timestamp_millis();
        assert_eq!(q.week_starts_ms, [at(12, 21), at(12, 22), at(12, 23), at(12, 24), at(12, 25), at(12, 26), at(12, 27)]);
        assert_eq!(q.recent_from_ms, at(11, 28), "сегодня и 29 дней до него");
    }

    #[test]
    fn numbers_and_dates_follow_the_language() {
        assert_eq!(grouped(7, Lang::Ru), "7");
        assert_eq!(grouped(1_234, Lang::Ru), "1\u{a0}234");
        assert_eq!(grouped(1_234_567, Lang::En), "1,234,567");
        let d = NaiveDate::from_ymd_opt(2026, 12, 9).unwrap();
        assert_eq!(long_date(d, Lang::Ru), "9 декабря 2026 г.");
        assert_eq!(times(1), "1 раз");
        assert_eq!(times(66), "66 раз");
        assert_eq!(times(2), "2 раза");
    }
}
