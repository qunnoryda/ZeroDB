//! Подбор треков «Моей волны»: чистые функции без базы и сети. Пороги и веса — те же, что в приложении
//! для телефона (`WavePicker.kt`); случайность — только из переданного зерна.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use core_model::*;
use metadata::DzSound;
use providers::local::UNKNOWN_ARTIST;
use storage::normalize;

use crate::online::NetTrack;
use crate::service::advice::{Version, hash, own_versions, song_forms, song_length, versions};
use crate::service::guides::{FINDS, Guides};
use crate::service::mixes::pick::{main_artist, song_key};
use crate::service::radio::{Rng, Source, TrackKey};
use crate::service::reactions::Reaction;
use crate::service::song_radio::Landmark;
use super::profile::Profile;

/// За сколько дней прослушивание теряет половину веса.
const HALF_LIFE_DAYS: f64 = 30.0;
/// Избранный трек весит как столько свежих прослушиваний.
const LIKED_WEIGHT: f32 = 2.0;
/// Слышали на днях: трек уступает остальным, но не исключён.
const LATELY_MS: i64 = 2 * DAY_MS;
/// Слышали только что: трек берётся, лишь когда других нет.
const JUST_NOW_MS: i64 = 2 * 60 * 60 * 1000;
/// Один исполнитель не звучит снова раньше, чем через столько треков.
const ARTIST_GAP: usize = 3;
/// Насколько хуже может подходить по звучанию трек ради очереди «знакомое — новое».
const FIT_TOLERANCE: f32 = 0.5;
/// Добавка к оценке, своя у каждой песни и потока: чтобы потоки не повторяли друг друга.
const NOISE: f32 = 0.15;
/// Уже ставили этого исполнителя: на столько ниже за каждый раз, но не больше `TURNS_LIMIT` раз.
const TURN_PENALTY: f32 = 0.1;
const TURNS_LIMIT: usize = 5;
/// Разнообразие: столько теряет трек, советчики которого те же, что у одного из последних `NEAR_WINDOW`.
const DIVERSITY: f32 = 0.25;
const NEAR_WINDOW: usize = 3;
/// Вес пожелания и того, что показало прослушивание, и штраф за неизвестное звучание.
const WISH_WEIGHT: f32 = 2.0;
const WISH_UNKNOWN: f32 = 0.6;
const SITTING_WEIGHT: f32 = 0.7;
const SITTING_UNKNOWN: f32 = 0.35;
/// По скольким последним трекам считается доля знакомых.
const SHARE_WINDOW: usize = 8;
/// Прослушивания в это же время суток говорят о текущем вкусе больше.
const SAME_TIME: f64 = 1.6;
const SAME_TIME_MS: i64 = 3 * 3_600_000;
/// С такой поправкой исполнителя вокруг его песен не ищем.
const UNWELCOME: f32 = -0.8;
/// С этой поправки за сеанс исполнитель считается отвергнутым (одно «Не нравится»).
const REJECTED: f32 = -1.0;

/// Столько ориентиров помнит реакция.
const SOURCES: usize = 3;

/// Энергия, к которой стремится поток, от 0 до 1. `None` — слушатель ничего не пожелал.
pub fn wish(s: &WaveSettings) -> Option<f32> {
    let activity = s.activity.map(|a| match a {
        WaveActivity::WakeUp => 0.55,
        WaveActivity::Road => 0.7,
        WaveActivity::Work => 0.35,
        WaveActivity::Sport => 1.0,
        WaveActivity::Sleep => 0.0,
    });
    let mood = s.mood.map(|m| match m {
        WaveMood::Energetic => 0.95,
        WaveMood::Happy => 0.7,
        WaveMood::Calm => 0.2,
        WaveMood::Sad => 0.1,
    });
    match (activity, mood) {
        (Some(a), Some(m)) => Some((a + m) / 2.0),
        (one, other) => one.or(other),
    }
}

/// Энергия записи по громкости и темпу: 0 — тихо и медленно, 1 — громко и быстро. Ноль у Deezer — «не знаю».
pub fn energy(s: DzSound) -> Option<f32> {
    let loud = (s.gain != 0.0).then(|| ((s.gain + 14.0) / 8.0).clamp(0.0, 1.0));
    let fast = (s.bpm > 0.0).then(|| ((s.bpm - 70.0) / 90.0).clamp(0.0, 1.0));
    match (loud, fast) {
        (Some(l), Some(f)) => Some(l * 0.7 + f * 0.3),
        (one, other) => one.or(other),
    }
}

/// Как слушатель принял трек волны.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    Like,
    Dislike,
    Skip,
    Finish,
}

/// О чём говорит уход с трека. `None` — в середине: слушатель мог просто торопиться.
pub fn left_signal(finished: bool, position_ms: u64, duration_ms: u64) -> Option<Signal> {
    if finished {
        return Some(Signal::Finish);
    }
    if duration_ms == 0 {
        return (position_ms < 30_000).then_some(Signal::Skip);
    }
    let part = position_ms as f64 / duration_ms as f64;
    if part >= 0.8 {
        Some(Signal::Finish)
    } else if part < 0.5 {
        Some(Signal::Skip)
    } else {
        None
    }
}

/// Что ставить в очередь.
#[derive(Clone, Debug)]
pub enum Item {
    /// Запись из базы и копия, которую играть.
    Record(RecordingId, Option<CandidateId>),
    /// Трек каталога: запись создаётся при постановке в очередь.
    Remote(Box<NetTrack>),
}

/// Трек, который волна может поставить.
#[derive(Clone, Debug)]
pub struct Cand {
    pub key: TrackKey,
    /// Все написания песни; первое — без пометок о версии.
    pub forms: Vec<TrackKey>,
    pub title: String,
    /// Главный исполнитель, как написан.
    pub artist: String,
    pub duration_ms: Option<u64>,
    pub item: Item,
    /// Номер в Deezer, если известен: по нему узнаём звучание.
    pub deezer: Option<u64>,
    /// Популярность в Deezer.
    pub rank: u64,
    /// Есть в истории, избранном или фонотеке.
    pub known: bool,
    /// Играет без сети: свой файл или уже скачан.
    pub local: bool,
    pub energy: Option<f32>,
    /// Песни, на которые трек похож, и насколько близко, от 0 до 1.
    pub sources: Vec<(Source, f32)>,
    /// Недавно играл или был пропущен: берётся, лишь когда других нет.
    pub resting: bool,
}

impl Cand {
    pub fn new(title: &str, artist: &str, duration_ms: Option<u64>, item: Item) -> Self {
        let deezer = match &item {
            Item::Remote(t) => if let NetTrack::Deezer(t) = &**t { Some(t.id) } else { None },
            Item::Record(..) => None,
        };
        Self {
            key: song_key(title, artist),
            forms: song_forms(title, artist),
            title: title.to_owned(),
            artist: main_artist(artist).to_owned(),
            duration_ms,
            item,
            deezer,
            rank: 0,
            known: false,
            local: false,
            energy: None,
            sources: Vec::new(),
            resting: false,
        }
    }

    /// Реакция на трек со всем, что о нём известно. `heard` — где с него ушли и сколько он длится.
    pub fn reaction(&self, at: i64, signal: Option<Signal>, heard: Option<(u64, u64)>) -> Reaction {
        let percent = |part: f64| (part * 100.0).round().clamp(0.0, 100.0) as u8;
        let mut near: Vec<(&TrackKey, f32)> =
            self.sources.iter().filter_map(|(s, near)| if let Source::Song(k) = s { Some((k, *near)) } else { None }).collect();
        near.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        Reaction {
            at,
            signal,
            title: self.title.clone(),
            artist: self.artist.clone(),
            energy: self.energy.map(|e| percent(f64::from(e))),
            known: Some(self.known),
            part: heard.filter(|h| h.1 > 0).map(|(at, whole)| percent(at as f64 / whole as f64)),
            seconds: heard.map(|h| u32::try_from(h.0 / 1000).unwrap_or(u32::MAX)),
            sources: near.into_iter().take(SOURCES).map(|s| s.0.clone()).collect(),
        }
    }

    /// Песня как ориентир.
    pub fn landmark(&self) -> Landmark {
        let video = match &self.item {
            Item::Remote(t) => if let NetTrack::YtMusic(t) = &**t { Some(t.video_id.clone()) } else { None },
            Item::Record(..) => None,
        };
        let key = self.forms.first().unwrap_or(&self.key).clone();
        Landmark { key, title: self.title.clone(), artist: self.artist.clone(), duration_ms: self.duration_ms, video }
    }

    /// Ту же песню посоветовали ещё раз.
    pub fn join(&mut self, other: Cand) {
        // Своя копия лучше такой же из сети.
        if matches!((&self.item, &other.item), (Item::Remote(_), Item::Record(..))) {
            (self.item, self.local, self.duration_ms) = (other.item, other.local, other.duration_ms);
        }
        self.rank = self.rank.max(other.rank);
        self.known |= other.known;
        self.resting |= other.resting;
        self.deezer = self.deezer.or(other.deezer);
        self.energy = self.energy.or(other.energy);
        for (source, near) in other.sources {
            match self.sources.iter_mut().find(|s| s.0 == source) {
                Some(s) => s.1 = s.1.max(near),
                None => self.sources.push((source, near)),
            }
        }
    }
}

static UNKNOWN: LazyLock<String> = LazyLock::new(|| normalize(UNKNOWN_ARTIST));

/// Ключ исполнителя трека; пусто — исполнитель неизвестен.
fn artist_of(key: &TrackKey) -> &str {
    if key.1 == *UNKNOWN { "" } else { &key.1 }
}

pub(super) fn artist_unknown(artist: &str) -> bool {
    artist.is_empty() || *artist == *UNKNOWN
}

/// Вкус по истории и избранному.
#[derive(Default, Debug)]
pub struct WaveTaste {
    /// Ключ исполнителя → вес от 0 до 1; 1 — самый любимый.
    artists: HashMap<String, f32>,
    lately: HashSet<TrackKey>,
    just_now: HashSet<TrackKey>,
    /// Песни, вокруг которых можно искать, и их вес от 0 до 1; порядок постоянный.
    songs: Vec<(Landmark, f32)>,
    weights: HashMap<TrackKey, f32>,
    /// Версии, которые слушатель включает сам: других не предлагаем.
    versions: HashSet<Version>,
}

impl WaveTaste {
    /// `plays` — засчитанные прослушивания: трек и момент. `liked` — избранное.
    pub fn new<'a>(
        plays: impl IntoIterator<Item = (&'a TrackKey, i64)>,
        liked: impl IntoIterator<Item = &'a TrackKey>,
        now: i64,
    ) -> Self {
        let mut t = Self::default();
        for (key, at) in plays {
            let ago = (now - at).max(0);
            t.add(key, 0.5f64.powf(ago as f64 / DAY_MS as f64 / HALF_LIFE_DAYS) as f32);
            if ago <= LATELY_MS {
                t.lately.insert(key.clone());
            }
            if ago <= JUST_NOW_MS {
                t.just_now.insert(key.clone());
            }
        }
        for key in liked {
            t.add(key, LIKED_WEIGHT);
        }
        let top = t.artists.values().copied().fold(0.0, f32::max);
        if top > 0.0 {
            t.artists.values_mut().for_each(|w| *w /= top);
        }
        t
    }

    /// Любимые песни. `plays` — засчитанные прослушивания: песня и момент, `liked` — избранное.
    pub fn with_songs<'a>(
        mut self,
        plays: impl IntoIterator<Item = (&'a Landmark, i64)>,
        liked: impl IntoIterator<Item = &'a Landmark>,
        now: i64,
    ) -> Self {
        let mut love: HashMap<&TrackKey, (&Landmark, f64, bool)> = HashMap::new();
        for (song, at) in plays {
            let days = (now - at).max(0) as f64 / DAY_MS as f64;
            let apart = (now - at).rem_euclid(DAY_MS);
            let same_time = apart.min(DAY_MS - apart) <= SAME_TIME_MS;
            let heat = 0.5f64.powf(days / HALF_LIFE_DAYS) * if same_time { SAME_TIME } else { 1.0 };
            love.entry(&song.key).or_insert((song, 0.0, false)).1 += heat;
        }
        for song in liked {
            love.entry(&song.key).or_insert((song, 0.0, false)).2 = true;
        }
        self.versions = own_versions(love.values().map(|s| (s.0.title.as_str(), s.0.artist.as_str())));
        // Корень: одна песня на повторе не вытесняет остальные ориентиры.
        let mut songs: Vec<(Landmark, f32)> = love
            .into_values()
            .filter(|(s, _, _)| !artist_of(&s.key).is_empty() && !s.title.trim().is_empty())
            .map(|(s, heat, liked)| (s.clone(), (heat.sqrt() + if liked { 1.0 } else { 0.0 }) as f32))
            .collect();
        let top = songs.iter().map(|s| s.1).fold(0.0, f32::max);
        songs.iter_mut().for_each(|s| s.1 /= top);
        songs.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.key.cmp(&b.0.key)));
        self.weights = songs.iter().map(|(s, w)| (s.key.clone(), *w)).collect();
        self.songs = songs;
        self
    }

    fn add(&mut self, key: &TrackKey, weight: f32) {
        let artist = artist_of(key);
        if !artist.is_empty() {
            *self.artists.entry(artist.to_owned()).or_default() += weight;
        }
    }
}

struct Choice<'a> {
    cand: &'a Cand,
    artist: &'a str,
    /// Оценка без учёта соседей и с ним.
    base: f32,
    score: f32,
    /// Разведка: новое имя, за которое ручается не больше одной песни.
    explores: bool,
    fit: f32,
    /// 0 — обычный, 1 — играл только что, 2 — исполнитель отвергнут: следующие берутся, когда кончились прежние.
    tier: u8,
}

fn explores(cand: &Cand, taste: &WaveTaste) -> bool {
    !cand.known && cand.sources.len() <= 1 && !taste.artists.contains_key(artist_of(&cand.key))
}

/// Насколько у двух треков общие советчики, от 0 до 1.
fn alike(a: &[(Source, f32)], b: &[(Source, f32)]) -> f32 {
    let shared: f32 = a.iter().filter_map(|x| b.iter().find(|y| y.0 == x.0).map(|y| x.1.min(y.1))).sum();
    let total: f32 = a.iter().chain(b).map(|x| x.1).sum::<f32>() - shared;
    if total > 0.0 { shared / total } else { 0.0 }
}

/// Добавка от 0 до `NOISE`, одинаковая здесь и на телефоне: от «название⏎исполнитель⏎соль».
fn noise(salt: u64, key: &TrackKey) -> f32 {
    (hash(&format!("{}\n{}\n{salt}", key.0, key.1)) >> 40) as f32 / 16_777_216.0 * NOISE
}

fn best(options: &[Choice], rule: impl Fn(&Choice) -> bool) -> Option<usize> {
    let fitting = options.iter().enumerate().filter(|(_, o)| rule(o));
    fitting.max_by(|a, b| a.1.score.total_cmp(&b.1.score)).map(|(i, _)| i)
}

/// Подбор одного сеанса. Как слушатель принимал треки, говорит профиль аккаунта (`profile.rs`).
pub struct Picker {
    /// Соль добавки к оценкам: своя у каждого потока.
    salt: u64,
    profile: Profile,
    guides: Guides,
    /// Серия пропусков: пора искать вокруг других песен.
    turn: bool,
}

/// Из чего выбрать ориентиры: взвешенный жребий ждёт, пока рабочий поток узнает звучание любимых песен.
#[derive(Clone, Debug, Default)]
pub struct Lots {
    /// Понравившиеся новинки: берутся точно.
    pub finds: Vec<Landmark>,
    pub songs: Vec<(Landmark, f32)>,
    pub count: usize,
}

impl Lots {
    /// Песни разных исполнителей: сначала находки, затем любимые по весу. С пожеланием (`wish`) — чаще те, что
    /// звучат похоже, насколько это известно.
    pub fn draw(self, wish: Option<f32>, energy_of: impl Fn(&TrackKey) -> Option<f32>, rng: &mut Rng) -> Vec<Landmark> {
        let mut out: Vec<Landmark> = Vec::new();
        for find in self.finds.into_iter().take(self.count) {
            if out.iter().all(|s| s.key.1 != find.key.1) {
                out.push(find);
            }
        }
        let fit = |key: &TrackKey| match wish {
            None => 1.0,
            Some(at) => energy_of(key).map_or(0.15, |e| (-5.0 * (e - at).abs()).exp()),
        };
        let mut options: Vec<(Landmark, f32)> = self.songs.into_iter().map(|(s, w)| (s.clone(), w * fit(&s.key))).collect();
        loop {
            options.retain(|o| out.iter().all(|s| s.key.1 != o.0.key.1));
            if out.len() >= self.count || options.is_empty() {
                return out;
            }
            let mut roll = rng.unit() * options.iter().map(|o| o.1).sum::<f32>();
            let hit = options.iter().position(|o| {
                roll -= o.1;
                roll < 0.0
            });
            out.push(options.swap_remove(hit.unwrap_or(options.len() - 1)).0);
        }
    }
}

impl Picker {
    pub fn new(mut rng: Rng, profile: Profile) -> Self {
        let salt = (rng.unit() * 16_777_216.0) as u64;
        let mut p = Self { salt, profile: Profile::default(), guides: Guides::default(), turn: false };
        p.adopt(profile);
        p
    }

    /// Профиль аккаунта изменился: здесь или на другом устройстве.
    pub fn adopt(&mut self, profile: Profile) {
        self.guides.set_trust(profile.trust.iter().map(|(k, v)| (Source::Song(k.clone()), *v)).collect());
        self.profile = profile;
    }

    /// К какой энергии стремиться: пожелание, а без него — то, что показал сеанс.
    pub fn target(&self, settings: &WaveSettings) -> Option<f32> {
        wish(settings).or(self.profile.energy)
    }

    /// Слушатель принял трек; `cand` — тот же трек, что в `reaction`.
    pub fn signal(&mut self, reaction: &Reaction, cand: &Cand) {
        let Some(signal) = reaction.signal else { return };
        let find = (!cand.known).then(|| cand.landmark());
        self.guides.learn(signal, [], find.as_ref());
        let mut profile = std::mem::take(&mut self.profile);
        profile.learn(reaction);
        self.turn |= profile.turned();
        self.adopt(profile);
    }

    fn delta(&self, artist: &str) -> f32 {
        self.profile.artists.get(artist).copied().unwrap_or(0.0)
    }

    /// Искать пора сразу: слушатель показал новинку или пропускает всё подряд.
    pub fn found_something(&self) -> bool {
        self.turn || self.guides.found_something()
    }

    /// Насколько ориентиры сошлись на треке.
    pub fn agreement(&self, cand: &Cand) -> f32 {
        self.guides.agreement(&cand.sources)
    }

    /// Песни, вокруг которых искать музыку: находки сеанса и любимые, вокруг которых ещё не искали.
    pub fn lots(&mut self, taste: &WaveTaste, count: usize) -> Lots {
        self.turn = false;
        let finds: Vec<Landmark> = self.guides.take_finds().into_iter().take(FINDS.min(count)).collect();
        let options = |p: &Self| -> Vec<(Landmark, f32)> {
            let fresh = taste.songs.iter().filter(|(s, _)| !p.guides.asked(&s.key) && p.delta(&s.key.1) > UNWELCOME);
            // Советы, которые не приняли, — не то направление.
            let trust = |key: &TrackKey| p.profile.trust.get(key).copied().unwrap_or(1.0);
            fresh.map(|(s, w)| (s.clone(), (w + 0.05 + p.delta(&s.key.1).max(0.0)) * trust(&s.key))).collect()
        };
        let mut songs = options(self);
        if songs.is_empty() && finds.is_empty() {
            self.guides.forget_asked();
            songs = options(self);
        }
        Lots { finds, songs, count }
    }

    /// Вокруг этих песен поискали.
    pub fn looked_around(&mut self, songs: &[Landmark]) {
        self.guides.mark_asked(songs);
    }

    /// До `count` следующих треков из `pool`. `before` — все треки волны перед ними по порядку, `skip` — отвергнутые и уже
    /// поставленные. Пусто — только если годного нет совсем: неизвестное звучание ничего не запрещает.
    pub fn choose(
        &mut self,
        pool: &[Cand],
        taste: &WaveTaste,
        settings: &WaveSettings,
        skip: impl Fn(&Cand) -> bool,
        before: &[Cand],
        count: usize,
    ) -> Vec<Cand> {
        let mut seen: HashSet<&TrackKey> = HashSet::new();
        let mut options: Vec<Choice> = Vec::new();
        for cand in pool {
            let wrong = match settings.familiarity {
                Some(WaveFamiliarity::Favorite) => !cand.known,
                Some(WaveFamiliarity::Discover) => cand.known,
                _ => false,
            };
            let unwanted = || {
                !song_length(cand.duration_ms) || !versions(&cand.title, &cand.artist).iter().all(|v| taste.versions.contains(v))
            };
            if wrong || cand.key.0.is_empty() || skip(cand) || (!cand.known && unwanted()) || cand.forms.iter().any(|f| seen.contains(f)) {
                continue;
            }
            seen.extend(&cand.forms);
            let artist = artist_of(&cand.key);
            let turns = before.iter().filter(|c| c.key.1 == cand.key.1 && !artist.is_empty()).count().min(TURNS_LIMIT) as f32;
            let base = self.score(cand, artist, taste, settings) + noise(self.salt, &cand.key) - TURN_PENALTY * turns;
            let rejected = self.delta(artist) <= REJECTED || self.profile.rejected.contains(artist);
            options.push(Choice {
                cand,
                artist,
                base,
                score: base,
                explores: explores(cand, taste),
                fit: self.fit(cand.energy, settings),
                tier: if rejected { 2 } else { u8::from(cand.resting || taste.just_now.contains(&cand.key)) },
            });
        }
        let mut last: Vec<&str> = before.iter().rev().take(ARTIST_GAP).rev().map(|c| artist_of(&c.key)).collect();
        // Знакомый ли и разведка ли — у последних треков.
        let mut kinds: Vec<(bool, bool)> =
            before.iter().rev().take(SHARE_WINDOW).rev().map(|c| (c.known, explores(c, taste))).collect();
        let mut near: Vec<&[(Source, f32)]> = before.iter().rev().take(NEAR_WINDOW).rev().map(|c| &c.sources[..]).collect();
        let mut out = Vec::new();
        while out.len() < count {
            let Some(tier) = options.iter().map(|o| o.tier).min() else { break };
            // Без пожелания о знакомстве доля знакомых — своя у сеанса (вначале каждый третий), и на стыке с прежними.
            let due = |share: f32| ((kinds.len() + 1) as f32 * share + 0.01) as usize;
            let familiar = kinds.iter().filter(|k| k.0).count() < due(self.profile.known_share);
            // Разведка — равномерно и не два раза подряд; выбранное слушателем знакомство важнее.
            let venture = kinds.iter().filter(|k| k.1).count() < due(self.profile.explore_share)
                && !kinds.last().is_some_and(|k| k.1);
            let kind_ok = |o: &Choice| settings.familiarity.is_some() || o.cand.known == familiar;
            let venture_ok = |o: &Choice| settings.familiarity.is_some() || o.explores == venture;
            for o in &mut options {
                let same = near.iter().map(|n| alike(&o.cand.sources, n)).fold(0.0, f32::max);
                o.score = o.base - DIVERSITY * same;
            }
            let artist_ok = |o: &Choice| o.artist.is_empty() || !last.contains(&o.artist);
            let fitting = best(&options, |o| o.tier == tier && artist_ok(o));
            // Очередь знакомого и разведки не берёт трек, который заметно хуже по звучанию.
            let close = |i: &usize| fitting.is_none_or(|f| options[*i].fit >= options[f].fit - FIT_TOLERANCE);
            let turn = best(&options, |o| o.tier == tier && artist_ok(o) && kind_ok(o) && venture_ok(o))
                .filter(close)
                .or_else(|| best(&options, |o| o.tier == tier && artist_ok(o) && kind_ok(o)).filter(close))
                // Нужного по знакомству нет совсем: очередь разведки всё равно держится.
                .or_else(|| best(&options, |o| o.tier == tier && artist_ok(o) && venture_ok(o)).filter(close));
            let pick = turn
                .or(fitting)
                .or_else(|| best(&options, |o| o.tier == tier && kind_ok(o)))
                .or_else(|| best(&options, |o| o.tier == tier));
            let Some(i) = pick else { break };
            let o = options.swap_remove(i);
            last.push(o.artist);
            if last.len() > ARTIST_GAP {
                last.remove(0);
            }
            kinds.push((o.cand.known, o.explores));
            if kinds.len() > SHARE_WINDOW {
                kinds.remove(0);
            }
            near.push(&o.cand.sources);
            if near.len() > NEAR_WINDOW {
                near.remove(0);
            }
            out.push(o.cand.clone());
        }
        out
    }

    fn score(&self, cand: &Cand, artist: &str, taste: &WaveTaste, settings: &WaveSettings) -> f32 {
        let popularity = (cand.rank as f32 / 1_000_000.0).clamp(0.0, 1.0);
        // Новое — это новые имена: любимые исполнители не должны их вытеснять.
        let (loyalty, rank) = match settings.familiarity {
            Some(WaveFamiliarity::Discover) => (0.15, 0.0),
            Some(WaveFamiliarity::Popular) => (0.8, popularity * 1.2),
            Some(WaveFamiliarity::Favorite) => (0.8, popularity * 0.15),
            None => (0.4, popularity * 0.15),
        };
        let lately = if taste.lately.contains(&cand.key) { 0.8 } else { 0.0 };
        let dear = if cand.known { cand.forms.iter().find_map(|f| taste.weights.get(f)).copied().unwrap_or(0.0) } else { 0.0 };
        1.6 * self.agreement(cand)
            + 0.6 * dear
            + loyalty * taste.artists.get(artist).copied().unwrap_or(0.0)
            + self.delta(artist) / 2.0
            + self.fit(cand.energy, settings)
            + rank
            - lately
    }

    /// Штраф за звучание: 0 — точно в цель. Неизвестное звучание — риск: после тех, что точно подходят.
    fn fit(&self, energy: Option<f32>, settings: &WaveSettings) -> f32 {
        let (target, weight, unknown) = match (wish(settings), self.profile.energy) {
            (Some(t), _) => (t, WISH_WEIGHT, WISH_UNKNOWN),
            (None, Some(t)) => (t, SITTING_WEIGHT * self.profile.strength, SITTING_UNKNOWN),
            (None, None) => return 0.0,
        };
        -weight * energy.map_or(unknown, |e| (e - target).abs())
    }
}

#[cfg(test)]
#[path = "pick_tests.rs"]
mod tests;
