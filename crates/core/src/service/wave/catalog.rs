//! Сеть «Моей волны»: треки вокруг любимых песен (YouTube Music) и их исполнителей (Deezer), звучание записей. Работает в отдельном потоке.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use metadata::DzRanked;
use storage::normalize;

use super::pick::{Cand, Lots, energy};
use crate::online::NetTrack;
use crate::service::advice::{closeness, song_forms, versions};
use crate::service::mixes::MixCatalog;
use crate::service::mixes::pick::{main_artist, song_key};
use crate::service::radio::{Rng, TrackKey, shuffle};
use crate::service::song_radio::{Landmark, SongRadios};

/// Запросов одновременно; частоту держит общий ограничитель `metadata::Http`.
const THREADS: usize = 5;
const RADIO_LIMIT: u32 = 40;
const CHART_LIMIT: u32 = 50;
/// «Популярное»: треков самого исполнителя; похожих в ответе, из них берём; треков каждого.
const OWN_TOP: u32 = 10;
const RELATED_LIMIT: u32 = 20;
const RELATED_TAKE: usize = 6;
const RELATED_TOP: u32 = 5;
/// Там каждый исполнитель стоит дюжины запросов: берём первых ориентиров.
const POPULAR_ARTISTS: usize = 3;
/// Вес советов Deezer рядом с радио песни: обычный и для «Популярного».
const RADIO_WEIGHT: f64 = 0.3;
const POPULAR_WEIGHT: f64 = 0.6;
/// У скольких самых любимых песен узнаём звучание, чтобы искать вокруг подходящих к пожеланию, и за какое время.
const OWN_SOUNDS: usize = 12;
const OWN_SOUNDS_BUDGET: Duration = Duration::from_secs(4);
/// Наибольшая разница длительностей, при которой трек с тем же названием — та же запись.
const DURATION_SLACK_MS: u64 = 7_000;
/// Сколько ответов помнить.
const MEMO_LIMIT: usize = 5_000;

/// Ответы Deezer, которые незачем спрашивать дважды за запуск.
#[derive(Default)]
pub struct Memo {
    artists: HashMap<String, Option<u64>>,
    /// Энергия записи; `None` — Deezer её не знает.
    sounds: HashMap<TrackKey, Option<f32>>,
}

impl Memo {
    pub fn sound(&self, key: &TrackKey) -> Option<Option<f32>> {
        self.sounds.get(key).copied()
    }

    /// Звучание, узнанное в прошлых запусках.
    pub fn remember(&mut self, sounds: impl IntoIterator<Item = (TrackKey, Option<f32>)>) {
        self.sounds.extend(sounds);
    }
}

pub type SharedMemo = Arc<Mutex<Memo>>;

pub fn lock(memo: &SharedMemo) -> MutexGuard<'_, Memo> {
    memo.lock().unwrap_or_else(|e| e.into_inner())
}

/// Запись, звучание которой нужно узнать.
#[derive(Clone, Debug)]
pub struct Ask {
    key: TrackKey,
    deezer: Option<u64>,
    title: String,
    artist: String,
    duration_ms: Option<u64>,
}

impl From<&Cand> for Ask {
    fn from(c: &Cand) -> Self {
        Self {
            key: c.key.clone(),
            deezer: c.deezer,
            title: c.title.clone(),
            artist: c.artist.clone(),
            duration_ms: c.duration_ms,
        }
    }
}

impl From<&Landmark> for Ask {
    fn from(s: &Landmark) -> Self {
        let (title, artist) = (s.title.clone(), s.artist.clone());
        Self { key: s.key.clone(), deezer: None, title, artist, duration_ms: s.duration_ms }
    }
}

/// Какую музыку искать.
pub struct Gather {
    /// Из каких песен выбрать ориентиры; нет ни одной — хит-парад.
    pub lots: Lots,
    /// К какому звучанию стремится слушатель.
    pub wish: Option<f32>,
    /// Номера любимых песен в Deezer, если известны: искать их там не нужно.
    pub ids: HashMap<TrackKey, u64>,
    /// Известные песни похожих исполнителей вместо «радио».
    pub popular: bool,
    /// Радио песен; `None` — играть его треки нечем.
    pub songs: Option<Arc<SongRadios>>,
    /// У скольких из найденных сразу узнать звучание и какие не спрашивать.
    pub listen: usize,
    pub skip: HashSet<TrackKey>,
}

/// Задание рабочего потока.
pub struct Job {
    pub cancel: Arc<AtomicBool>,
    /// Подождать: настройки часто меняют несколько раз подряд.
    pub delay: Duration,
    pub gather: Option<Gather>,
    pub ask: Vec<Ask>,
    /// Сколько времени можно потратить на звучание.
    pub budget: Duration,
}

/// Найденный трек.
#[derive(Clone, Debug)]
pub struct Advice {
    pub track: NetTrack,
    /// Популярность в Deezer.
    pub rank: u64,
    /// Ключ песни-ориентира и близость к ней; хит-парад не похож ни на что.
    pub source: Option<(TrackKey, f32)>,
}

/// Ответ рабочего потока.
#[derive(Default)]
pub struct Found {
    pub tracks: Vec<Advice>,
    /// Песни, вокруг которых искали.
    pub seeds: Vec<Landmark>,
    /// Звучание любимых песен, узнанное сейчас.
    pub learned: Vec<(TrackKey, Option<f32>)>,
    /// Искали, но Deezer не ответил.
    pub failed: bool,
    /// О чьём звучании спросили (ответы — в `Memo`).
    pub asked: Vec<TrackKey>,
}

/// Обрабатывает `items` в `threads` потоков; порядок ответов прежний, `None` — не успели или отменено.
pub fn each<T: Sync, R: Send>(
    items: &[T],
    threads: usize,
    stop: impl Fn() -> bool + Sync,
    f: impl Fn(&T) -> R + Sync,
) -> Vec<Option<R>> {
    let out: Mutex<Vec<Option<R>>> = Mutex::new(items.iter().map(|_| None).collect());
    let next = std::sync::atomic::AtomicUsize::new(0);
    thread::scope(|s| {
        for _ in 0..threads.min(items.len()) {
            s.spawn(|| {
                while !stop() {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else { break };
                    let answer = f(item);
                    out.lock().unwrap_or_else(|e| e.into_inner())[i] = Some(answer);
                }
            });
        }
    });
    out.into_inner().unwrap_or_else(|e| e.into_inner())
}

pub fn run(cat: &dyn MixCatalog, memo: &SharedMemo, job: Job) -> Found {
    thread::sleep(job.delay);
    let cancelled = || job.cancel.load(Ordering::Relaxed);
    let mut found = Found::default();
    let mut ask = job.ask;
    if cancelled() {
        return found;
    }
    if let Some(g) = job.gather {
        found.seeds = choose_seeds(cat, memo, g.lots, g.wish, &g.ids, cancelled, &mut found.learned);
        gather(cat, memo, g.songs.as_deref(), g.popular, cancelled, &mut found);
        // Коллекция пуста или её исполнителей нет в каталогах. Без сети второй раз не ждём.
        if found.tracks.is_empty() && !found.failed && !cancelled() {
            match cat.chart(CHART_LIMIT) {
                Ok(list) => found.tracks = list.into_iter().map(|t| Advice { track: t.track.into(), rank: t.rank, source: None }).collect(),
                Err(e) => {
                    log::info!("волна: хит-парад не получен: {e}");
                    found.failed = true;
                }
            }
        }
        shuffle(&mut found.tracks, &mut Rng::from_clock());
        // Сначала спрашиваем о самых близких: их скорее всего и выберут.
        let near = |t: &Advice| t.source.as_ref().map_or(0.0, |s| s.1);
        found.tracks.sort_by(|a, b| near(b).total_cmp(&near(a)));
        let mut seen: HashSet<TrackKey> = g.skip;
        seen.extend(ask.iter().map(|a| a.key.clone()));
        let fresh = found.tracks.iter().filter_map(|a| {
            let (title, artist) = (a.track.title(), a.track.artist());
            let key = song_key(title, artist);
            let deezer = if let NetTrack::Deezer(t) = &a.track { Some(t.id) } else { None };
            seen.insert(key.clone()).then(|| Ask {
                key,
                deezer,
                title: title.to_owned(),
                artist: main_artist(artist).to_owned(),
                duration_ms: a.track.duration_ms(),
            })
        });
        ask.extend(fresh.take(g.listen));
    }
    let until = Instant::now() + job.budget;
    let asked = each(&ask, THREADS, || cancelled() || Instant::now() >= until, |a| listen(cat, memo, a));
    found.asked = ask.into_iter().zip(asked).filter(|(_, a)| a.is_some()).map(|(a, _)| a.key).collect();
    found
}

/// Ориентиры. С пожеланием сначала узнаёт, как звучат самые любимые песни: «Засыпаю» ищет вокруг тихих.
fn choose_seeds(
    cat: &dyn MixCatalog,
    memo: &SharedMemo,
    lots: Lots,
    wish: Option<f32>,
    ids: &HashMap<TrackKey, u64>,
    cancelled: impl Fn() -> bool + Sync,
    learned: &mut Vec<(TrackKey, Option<f32>)>,
) -> Vec<Landmark> {
    if wish.is_some() {
        let mut songs: Vec<&(Landmark, f32)> = lots.songs.iter().filter(|s| lock(memo).sound(&s.0.key).is_none()).collect();
        songs.sort_by(|a, b| b.1.total_cmp(&a.1));
        let ask: Vec<Ask> = songs.iter().take(OWN_SOUNDS).map(|s| Ask { deezer: ids.get(&s.0.key).copied(), ..Ask::from(&s.0) }).collect();
        let until = Instant::now() + OWN_SOUNDS_BUDGET;
        each(&ask, THREADS, || cancelled() || Instant::now() >= until, |a| listen(cat, memo, a));
        let memo = lock(memo);
        learned.extend(ask.into_iter().filter_map(|a| {
            let sound = memo.sound(&a.key)?;
            Some((a.key, sound))
        }));
    }
    lots.draw(wish, |key| lock(memo).sound(key).flatten(), &mut Rng::from_clock())
}

/// Музыка вокруг `found.seeds`: радио самих песен и их исполнители в Deezer, сразу оба каталога.
fn gather(
    cat: &dyn MixCatalog,
    memo: &SharedMemo,
    radios: Option<&SongRadios>,
    popular: bool,
    cancelled: impl Fn() -> bool + Sync,
    found: &mut Found,
) {
    let seeds = &found.seeds;
    let weight = if popular { POPULAR_WEIGHT } else { RADIO_WEIGHT };
    let artists = &seeds[..if popular { seeds.len().min(POPULAR_ARTISTS) } else { seeds.len() }];
    let (alike, around) = thread::scope(|s| {
        let alike = s.spawn(|| radios.map_or_else(|| Ok(HashMap::new()), |r| r.around_all(cat, seeds)));
        let around = each(artists, THREADS, &cancelled, |s| around(cat, memo, &s.artist, popular));
        (alike.join().unwrap_or_else(|_| Err("поток радио песен упал".to_owned())), around)
    });
    let mut tracks = Vec::new();
    let mut alike = alike.unwrap_or_else(|e| {
        log::info!("волна: YouTube Music не ответил, ищем в Deezer: {e}");
        HashMap::new()
    });
    for seed in seeds {
        for (place, t) in alike.remove(&seed.key).unwrap_or_default().into_iter().enumerate() {
            tracks.push(Advice { track: t.into(), rank: 0, source: Some((seed.key.clone(), closeness(place) as f32)) });
        }
    }
    for (seed, answer) in artists.iter().zip(around) {
        match answer {
            Some(Ok(list)) => tracks.extend(list.into_iter().enumerate().map(|(place, t)| Advice {
                track: t.track.into(),
                rank: t.rank,
                source: Some((seed.key.clone(), (weight * closeness(place)) as f32)),
            })),
            Some(Err(e)) => {
                log::info!("волна: Deezer не ответил: {e}");
                found.failed = true;
            }
            None => {}
        }
    }
    found.tracks = tracks;
}

/// Номер исполнителя: только точное имя — однофамилец или трибьют хуже, чем ничего.
fn artist_id(cat: &dyn MixCatalog, memo: &SharedMemo, name: &str) -> Result<Option<u64>, String> {
    let key = normalize(main_artist(name));
    if let Some(id) = lock(memo).artists.get(&key) {
        return Ok(*id);
    }
    let id = cat.search_artist(name)?.iter().find(|a| normalize(&a.name) == key).map(|a| a.id);
    lock(memo).artists.insert(key, id);
    Ok(id)
}

/// Музыка вокруг исполнителя: он сам и похожие.
fn around(cat: &dyn MixCatalog, memo: &SharedMemo, name: &str, popular: bool) -> Result<Vec<DzRanked>, String> {
    let Some(id) = artist_id(cat, memo, name)? else { return Ok(Vec::new()) };
    if !popular {
        return cat.artist_radio(id, RADIO_LIMIT);
    }
    let mut out = cat.artist_top_ranked(id, OWN_TOP)?;
    let mut near: Vec<u64> = cat.artist_related(id, RELATED_LIMIT)?.iter().map(|a| a.id).filter(|r| *r != id).collect();
    shuffle(&mut near, &mut Rng::from_clock());
    for other in near.into_iter().take(RELATED_TAKE) {
        match cat.artist_top_ranked(other, RELATED_TOP) {
            Ok(list) => out.extend(list),
            Err(e) => log::info!("волна: популярное исполнителя {other}: {e}"),
        }
    }
    Ok(out)
}

/// Узнаёт звучание записи и запоминает ответ. Сбой сети не запоминается.
fn listen(cat: &dyn MixCatalog, memo: &SharedMemo, a: &Ask) {
    if lock(memo).sounds.contains_key(&a.key) {
        return;
    }
    let forms = song_forms(&a.title, &a.artist);
    let id = match a.deezer {
        Some(id) => Ok(Some(id)),
        // Ищем само название: пометок вроде «(from …)» в Deezer может не быть. Замедленная копия звучит иначе.
        None => cat.find_track(forms.first().map_or(&a.title, |f| &f.0), &a.artist).map(|list| {
            let kinds = versions(&a.title, &a.artist);
            let same = |ms: u64| a.duration_ms.is_none_or(|own| own.abs_diff(ms) <= DURATION_SLACK_MS);
            list.iter()
                .filter(|t| versions(&t.title, &t.artist) == kinds)
                .find(|t| song_forms(&t.title, &t.artist).iter().any(|f| forms.contains(f)) && same(u64::from(t.duration_s) * 1000))
                .map(|t| t.id)
        }),
    };
    let sound = id.and_then(|id| id.map_or(Ok(None), |id| cat.track_sound(id)));
    match sound {
        Ok(s) => {
            let mut memo = lock(memo);
            if memo.sounds.len() >= MEMO_LIMIT {
                memo.sounds.clear();
            }
            memo.sounds.insert(a.key.clone(), s.and_then(energy));
        }
        Err(e) => log::debug!("волна: звучание не узнали: {e}"),
    }
}

#[cfg(test)]
#[path = "catalog_tests.rs"]
mod tests;
