//! «Главная» (2.0): новые релизы любимых исполнителей (каталог Deezer в рабочем потоке, кеш 12 ч
//! в `kv_settings`), итоги месяца и года (статистика за календарные периоды), «давно не слушали».

use core_model::i18n::{trf};
use std::collections::HashSet;
use std::thread;

use core_model::*;
use metadata::{Deezer, Http};
use providers::covers::CoverStore;
use providers::local::UNKNOWN_ARTIST;

use super::{Core, Msg};
use crate::online::{CoverMemo, fetch_covers, releases_from};

/// Ключ `kv_settings` с кешем новых релизов (JSON).
const RELEASES_KEY: &str = "home.releases";
/// Сколько живёт кеш новых релизов, мс.
const CACHE_TTL_MS: i64 = 12 * 3_600_000;
/// Окно «новых» релизов, дней (включая сегодня).
const RELEASE_WINDOW_DAYS: i64 = 90;
/// Сколько карточек релизов показывать.
const RELEASE_LIMIT: usize = 12;
/// Исполнителей по прослушиваниям за окно.
const TOP_ARTISTS: u32 = 15;
/// Сколько исполнителей максимум опрашиваем в сети за одно обновление.
const FETCH_ARTISTS_LIMIT: usize = 30;
/// «Давно не слушали»: сколько строк, минимум засчитанных прослушиваний и тишина, дней.
const FORGOTTEN_LIMIT: u32 = 10;
const FORGOTTEN_MIN_PLAYS: u32 = 3;
const FORGOTTEN_QUIET_DAYS: i64 = 60;

/// Состояние «Главной» в ядре.
#[derive(Default)]
pub(crate) struct HomeRuntime {
    /// Рабочий поток новых релизов уже идёт.
    releases_busy: bool,
}

/// Ответ рабочего потока. У релизов `items: None` — ни один запрос в сеть не удался (кеш не трогаем).
pub(super) enum HomeMsg {
    Releases { tz_offset_min: i32, items: Option<Vec<CachedRelease>> },
    Mixes(super::mixes::MixesMsg),
    /// Обложки миксов с другого устройства: адрес → ключ.
    MixCovers(std::collections::HashMap<String, CoverKey>),
}

/// Релиз в кеше `kv_settings` (поля плоские, как у сохранённых релизов).
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub(super) struct CachedRelease {
    id: u64,
    title: String,
    artist: String,
    kind: String,
    date: String,
    #[serde(default)]
    cover: Option<String>,
}

/// Кеш целиком: когда получен и что показывать.
#[derive(serde::Serialize, serde::Deserialize)]
struct CachedReleases {
    at_ms: i64,
    items: Vec<CachedRelease>,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Ключ сравнения имён: регистр и лишние пробелы не важны.
fn name_key(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

fn same_name(a: &str, b: &str) -> bool {
    name_key(a) == name_key(b)
}

/// Имена исполнителей из списков по порядку: без повторов, без пустых и без «неизвестного»,
/// не больше `limit`. Сначала идут самые слушаемые, потом любимые.
pub fn merge_artists(lists: &[Vec<String>], limit: usize) -> Vec<String> {
    let unknown = name_key(UNKNOWN_ARTIST);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for name in lists.iter().flatten() {
        let key = name_key(name);
        if key.is_empty() || key == unknown || !seen.insert(key) {
            continue;
        }
        out.push(name.split_whitespace().collect::<Vec<_>>().join(" "));
        if out.len() >= limit {
            break;
        }
    }
    out
}

/// Релиз попадает в окно «новых»: вышел не раньше `RELEASE_WINDOW_DAYS` дней назад и не в будущем.
fn in_release_window(date_day: i64, today: i64) -> bool {
    (0..=RELEASE_WINDOW_DAYS).contains(&(today - date_day))
}

/// Оставляет релизы из окна, без повторов по id, новые сначала, не больше `limit`.
fn select_releases(
    mut items: Vec<(OnlineRelease, Option<String>, String)>,
    today: i64,
    limit: usize,
) -> Vec<(OnlineRelease, Option<String>, String)> {
    items.retain(|(r, _, _)| core_model::parse_date_days(&r.release_date).is_some_and(|d| in_release_window(d, today)));
    items.sort_by(|a, b| b.0.release_date.cmp(&a.0.release_date));
    let mut seen = HashSet::new();
    items.retain(|(r, _, _)| seen.insert(r.id));
    items.truncate(limit);
    items
}

fn kind_code(k: ReleaseKind) -> &'static str {
    match k {
        ReleaseKind::Album => "album",
        ReleaseKind::Single => "single",
        ReleaseKind::Ep => "ep",
        ReleaseKind::Compilation => "compile",
    }
}

/// Новые релизы из сети: исполнители по очереди (поиск, затем альбомы), окно 90 дней, обложки.
/// `None` — сеть не ответила ни на один поиск.
fn fetch_new_releases(
    http: &Http,
    store: Option<&CoverStore>,
    memo: &CoverMemo,
    names: &[String],
    today: i64,
) -> Option<Vec<CachedRelease>> {
    let dz = Deezer::new(http.clone());
    let mut found: Vec<(OnlineRelease, Option<String>, String)> = Vec::new();
    let mut any_ok = false;
    for name in names {
        let Ok(hits) = dz.search_artist(name) else { continue };
        any_ok = true;
        let Some(artist) = hits.iter().find(|a| same_name(&a.name, name)) else { continue };
        let Ok(albums) = dz.artist_albums(artist.id) else { continue };
        for (release, url) in releases_from(albums) {
            found.push((release, url, artist.name.clone()));
        }
    }
    if !any_ok {
        return None;
    }
    let picked = select_releases(found, today, RELEASE_LIMIT);
    let urls: Vec<String> = picked.iter().filter_map(|(_, u, _)| u.clone()).collect();
    let covers = fetch_covers(http, store, memo, urls);
    Some(
        picked
            .into_iter()
            .map(|(r, url, artist)| CachedRelease {
                id: r.id,
                title: r.title,
                artist,
                kind: kind_code(r.kind).to_owned(),
                date: r.release_date,
                cover: url.and_then(|u| covers.get(&u)).map(|k| k.0.clone()),
            })
            .collect(),
    )
}

/// Кешированные релизы → события для экрана: дни назад считаются от сегодняшней даты, лишние выбрасываются.
fn new_releases(items: &[CachedRelease], today: i64) -> Vec<NewRelease> {
    items
        .iter()
        .filter_map(|c| {
            let day = core_model::parse_date_days(&c.date)?;
            if !in_release_window(day, today) {
                return None;
            }
            Some(NewRelease {
                album: OnlineAlbum {
                    release: OnlineRelease {
                        id: c.id,
                        title: c.title.clone(),
                        kind: ReleaseKind::from_deezer(&c.kind),
                        release_date: c.date.clone(),
                        cover_key: c.cover.clone().map(CoverKey),
                    },
                    artist: c.artist.clone(),
                },
                days_ago: today - day,
            })
        })
        .collect()
}

impl Core {
    pub(super) fn handle_home(&mut self, cmd: HomeCommand) {
        match cmd {
            HomeCommand::Open { tz_offset_min } => self.home_open(tz_offset_min),
            HomeCommand::LoadForgotten => self.home_forgotten(),
            HomeCommand::OpenMix { id } => self.mix_open(&id),
            HomeCommand::PlayMix { id, start, shuffle } => self.mix_play(&id, start, shuffle),
            HomeCommand::SaveMix { id, name } => self.mix_save(&id, &name),
        }
    }

    /// Открыт экран: итоги пересчитываются; релизы показываем из кеша и, если кеш старше 12 ч,
    /// обновляем в фоне. Настройка «Запросы в сеть» выключена — раздел пуст, сеть не трогаем.
    fn home_open(&mut self, tz: i32) {
        self.mixes_open(tz);
        let now = now_ms();
        let (month, year) = self.home_periods(now, tz);
        self.emit(CoreEvent::Home(HomeEvent::Overview { month, year }));

        if !self.online_metadata {
            return self.emit(CoreEvent::Home(HomeEvent::Releases { items: Vec::new() }));
        }
        let cache = self.home_cache();
        let fresh = cache.as_ref().is_some_and(|c| now - c.at_ms < CACHE_TTL_MS);
        let items = cache.map(|c| c.items).unwrap_or_default();
        self.emit(CoreEvent::Home(HomeEvent::Releases { items: new_releases(&items, local_day(now, tz)) }));
        if !fresh {
            self.start_home_releases(now, tz);
        }
    }

    fn home_cache(&self) -> Option<CachedReleases> {
        let json = self.db.get_setting(RELEASES_KEY).ok().flatten()?;
        serde_json::from_str(&json).ok()
    }

    /// Итоги текущего календарного месяца и года: от локальной полуночи первого дня до сейчас.
    fn home_periods(&self, now: i64, tz: i32) -> (HomePeriod, HomePeriod) {
        let (y, m, _) = civil_from_days(local_day(now, tz));
        let month_from = local_day_start_ms(days_from_civil(y, m, 1), tz);
        let year_from = local_day_start_ms(days_from_civil(y, 1, 1), tz);
        (self.home_period(month_from), self.home_period(year_from))
    }

    fn home_period(&self, from: i64) -> HomePeriod {
        // Только итоги и топ-1: недельный и почасовой срезы сводки здесь не нужны.
        let totals = self.db.stats_totals(from, i64::MAX).and_then(|(listened_ms, plays)| {
            let top_artist = self.db.stats_top_artists(from, i64::MAX, 1)?.into_iter().next();
            let top_track = self.db.stats_top_tracks(from, i64::MAX, 1)?.into_iter().next();
            Ok((listened_ms, plays, top_artist, top_track))
        });
        match totals {
            Ok((listened_ms, plays, top_artist, top_track)) => {
                HomePeriod { listened_ms, plays, top_artist, top_track }
            }
            Err(e) => {
                log::warn!("итоги периода: {e}");
                HomePeriod { listened_ms: 0, plays: 0, top_artist: None, top_track: None }
            }
        }
    }

    /// Исполнители для поиска релизов: самые слушаемые за 90 дней, затем из избранного.
    fn home_artist_names(&self, now: i64) -> Vec<String> {
        let from = now - 90 * DAY_MS;
        let top: Vec<String> = self
            .db
            .stats_top_artists(from, i64::MAX, TOP_ARTISTS)
            .unwrap_or_default()
            .into_iter()
            .map(|a| a.name)
            .collect();
        let favs: Vec<String> = self.db.list_favorites().unwrap_or_default().into_iter().map(|t| t.artist).collect();
        merge_artists(&[top, favs], FETCH_ARTISTS_LIMIT)
    }

    fn start_home_releases(&mut self, now: i64, tz: i32) {
        if self.home.releases_busy {
            return;
        }
        let names = self.home_artist_names(now);
        if names.is_empty() {
            return;
        }
        let (http, memo, tx, dir) =
            (self.online_http.clone(), self.online_memo.clone(), self.self_tx.clone(), self.covers_dir.clone());
        let today = local_day(now, tz);
        self.home.releases_busy = true;
        let spawned = thread::Builder::new().name("home-releases".into()).spawn(move || {
            let store = CoverStore::new(&dir).ok();
            let items = fetch_new_releases(&http, store.as_ref(), &memo, &names, today);
            let _ = tx.send(Msg::Home(HomeMsg::Releases { tz_offset_min: tz, items }));
        });
        if let Err(e) = spawned {
            self.home.releases_busy = false;
            log::warn!("поток новых релизов не запущен: {e}");
        }
    }

    /// Ответ рабочего потока: кеш сохраняется (если сеть ответила) и уходит на экран.
    pub(super) fn finish_home(&mut self, msg: HomeMsg) {
        let (tz, items) = match msg {
            HomeMsg::Releases { tz_offset_min, items } => (tz_offset_min, items),
            HomeMsg::Mixes(msg) => return self.finish_mixes(msg),
            HomeMsg::MixCovers(covers) => return self.finish_mix_covers(&covers),
        };
        self.home.releases_busy = false;
        let Some(items) = items else { return };
        let now = now_ms();
        let json = serde_json::to_string(&CachedReleases { at_ms: now, items: items.clone() }).unwrap_or_default();
        self.save_setting(RELEASES_KEY, &json);
        if self.online_metadata {
            self.emit(CoreEvent::Home(HomeEvent::Releases { items: new_releases(&items, local_day(now, tz)) }));
        }
    }

    /// «Давно не слушали»: случайная выборка фонотеки (порог и тишина — см. константы).
    fn home_forgotten(&self) {
        let quiet_before = now_ms() - FORGOTTEN_QUIET_DAYS * DAY_MS;
        match self.db.forgotten_tracks(FORGOTTEN_MIN_PLAYS, quiet_before, FORGOTTEN_LIMIT) {
            Ok(rows) => self.emit(CoreEvent::Home(HomeEvent::Forgotten { rows })),
            Err(e) => self.error(trf("Не удалось подобрать «давно не слушали»: {}", &[&e])),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel(id: u64, date: &str) -> (OnlineRelease, Option<String>, String) {
        (
            OnlineRelease { id, title: format!("Альбом {id}"), kind: ReleaseKind::Album, release_date: date.into(), cover_key: None },
            None,
            "Артист".into(),
        )
    }

    #[test]
    fn merge_keeps_order_dedupes_and_skips_unknown() {
        let top = vec!["Daft Punk".to_string(), "  Radiohead ".into(), "Неизвестный исполнитель".into()];
        let favs = vec!["daft  punk".to_string(), "".into(), "Boards of Canada".into(), "RADIOHEAD".into()];
        assert_eq!(merge_artists(&[top, favs], 10), vec!["Daft Punk", "Radiohead", "Boards of Canada"]);
    }

    #[test]
    fn merge_respects_limit() {
        let list = vec!["A".to_string(), "B".into(), "C".into()];
        assert_eq!(merge_artists(&[list], 2), vec!["A", "B"]);
    }

    #[test]
    fn releases_window_and_order() {
        let today = core_model::parse_date_days("2026-12-09").unwrap();
        let items = vec![
            rel(1, "2026-11-01"),
            rel(2, "2026-12-08"),
            rel(3, "2026-08-01"), // старше 90 дней
            rel(4, "2026-12-20"), // будущий
            rel(5, "нет даты"),
            rel(2, "2026-12-08"), // повтор id
            rel(6, "2026-10-01"),
        ];
        let ids: Vec<u64> = select_releases(items, today, 12).iter().map(|(r, _, _)| r.id).collect();
        assert_eq!(ids, vec![2, 1, 6]);
    }

    #[test]
    fn releases_limit_applies_after_sorting() {
        let today = core_model::parse_date_days("2026-12-09").unwrap();
        let items = vec![rel(1, "2026-10-01"), rel(2, "2026-12-01"), rel(3, "2026-11-01")];
        let ids: Vec<u64> = select_releases(items, today, 2).iter().map(|(r, _, _)| r.id).collect();
        assert_eq!(ids, vec![2, 3]);
    }

    #[test]
    fn cached_releases_get_days_ago_and_drop_stale_ones() {
        let today = core_model::parse_date_days("2026-12-09").unwrap();
        let cached = vec![
            CachedRelease { id: 1, title: "A".into(), artist: "X".into(), kind: "ep".into(), date: "2026-12-06".into(), cover: None },
            CachedRelease { id: 2, title: "B".into(), artist: "Y".into(), kind: "album".into(), date: "2026-01-01".into(), cover: None },
        ];
        let out = new_releases(&cached, today);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].days_ago, 3);
        assert_eq!(out[0].album.release.kind, ReleaseKind::Ep);
    }
}
