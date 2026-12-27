//! Подбор миксов: чистые функции без базы и сети. Случайность — только от дня, названия микса и самой песни ([`Chance`]),
//! поэтому из одних данных один и тот же набор выходит в любой день один раз и на любом устройстве. Правила — те же, что в
//! `MixPicker.kt` телефона; их держит вместе общий пример `tests/fixtures/mix_parity.json`.

use std::collections::{HashMap, HashSet};

use core_model::*;
use providers::local::UNKNOWN_ARTIST;
use storage::{MixListen, MixTrackRow, normalize};

use crate::online::NetTrack;
use crate::service::advice::{RELATED, Version, closeness, hash, own_versions, song_forms, song_length, versions};
use crate::service::radio::TrackKey;
use crate::service::song_radio::Landmark;

/// Треков в миксе; меньше `MIN_LOCAL` (а с треками из сети — `MIN_NET`) микс не показываем.
pub const SIZE: usize = 30;
pub const MIN_NET: usize = 20;
pub const MIN_LOCAL: usize = 8;
/// Засчитанных прослушиваний, с которых вообще есть о чём судить.
pub const MIN_LISTENS: usize = 10;
/// Треков одного исполнителя: знакомых, похожих, новых.
const CAP: usize = 4;
const CAP_RELATED: usize = 3;
const CAP_NEW: usize = 2;
/// Своих треков в миксе по исполнителю, когда есть чем его разбавить, и предел, когда нечем.
const OWN: usize = 12;
const OWN_ALONE: usize = 25;
/// Соседей по сеансам в миксе исполнителя, когда похожих подсказала сеть: их слушают рядом, но похожи они не всегда.
const NEIGHBOURS: usize = 5;
const ARTIST_MIXES: usize = 3;
const TRACK_MIXES: usize = 2;
/// Исполнителей, чьих похожих спрашиваем в сети (кроме затравок-песен).
const NET_ARTISTS: usize = 5;
/// Любимых песен разных исполнителей, вокруг которых ищем новое (кроме песен самих миксов).
const LANDMARKS: usize = 8;
/// Любимых песен исполнителя, по которым ищем похожее в его микс.
const ARTIST_RADIOS: usize = 2;
/// Засчитанных прослушиваний исполнителя за 60 дней для своего микса.
const MIN_ARTIST_PLAYS: usize = 4;
/// Засчитанных прослушиваний песни за две недели, чтобы считать её «на повторе».
const REPEATS: usize = 3;
/// Соседи по сеансу: треки, игравшие не дальше этого от затравки.
const SESSION_MS: i64 = 30 * 60_000;
/// Доля общих треков, при которой два микса — по сути один и тот же.
const SAME_SHARE: f64 = 0.6;
/// Во столько раз реже берём трек, который уже есть в другом миксе.
const REUSE: f64 = 0.4;
/// Засчитанное прослушивание — тот же порог, что в статистике.
const COUNTED_MS: i64 = 30_000;

/// Имена, которые не делятся по запятой.
const WHOLE_NAMES: &[&str] = &["earth, wind & fire", "crosby, stills & nash", "crosby, stills, nash & young", "emerson, lake & palmer"];
const JOINERS: &[&str] = &[" feat. ", " feat ", " ft. ", " ft ", " featuring ", " (feat", " (ft", ";", " / ", ", "];
const JUNK_GENRES: &[&str] = &["other", "unknown", "misc", "music", "genre", "другое", "неизвестно", "музыка"];

/// Главный исполнитель: «A, B», «A feat. B» → «A». Запятая внутри имени («Tyler, The Creator») не мешает.
pub fn main_artist(name: &str) -> &str {
    let name = name.trim();
    let name = name.strip_suffix(" - Topic").unwrap_or(name);
    let low = name.to_ascii_lowercase();
    if WHOLE_NAMES.contains(&low.as_str()) {
        return name;
    }
    let mut end = name.len();
    for j in JOINERS {
        // `to_ascii_lowercase` не меняет длину строки: смещения те же.
        if let Some(i) = low.find(j)
            && i > 0
            && !(*j == ", " && low[i + 2..].starts_with("the "))
        {
            end = end.min(i);
        }
    }
    name[..end].trim()
}

/// Ключ песни: название без приписки «(feat. …)» и главный исполнитель.
pub fn song_key(title: &str, artist: &str) -> TrackKey {
    let mut t = normalize(title);
    for open in [" (feat", " [feat", " (ft.", " [ft."] {
        if let Some(i) = t.find(open) {
            let tail = t[i..].find([')', ']']).map_or("", |j| &t[i + j + 1..]).to_owned();
            t.truncate(i);
            t.push_str(&tail);
        }
    }
    (t, normalize(main_artist(artist)))
}

/// Первый жанр тега («Rock; Pop» → «Rock»); пусто, если тег ничего не говорит.
pub fn first_genre(tag: &str) -> &str {
    let g = tag.split([';', ',', '\0']).next().unwrap_or("").trim();
    if JUNK_GENRES.contains(&g.to_lowercase().as_str()) { "" } else { g }
}

/// Часть суток момента `ms` по местному времени.
pub fn part_at(ms: i64, tz_offset_min: i32) -> DayPart {
    let local = ms + i64::from(tz_offset_min) * 60_000;
    DayPart::from_hour((local.rem_euclid(DAY_MS) / 3_600_000) as u32)
}

fn days_ago(now: i64, at: i64) -> f64 {
    (now - at).max(0) as f64 / DAY_MS as f64
}

fn decay(days: f64, half_life: f64) -> f64 {
    0.5f64.powf(days / half_life)
}

/// Песня: одна или несколько записей с одинаковыми названием и главным исполнителем.
#[derive(Debug)]
struct Song {
    id: RecordingId,
    key: TrackKey,
    /// Все написания (`song_forms`).
    forms: Vec<TrackKey>,
    title: String,
    artist: String,
    duration_ms: Option<u32>,
    genre: String,
    playable: bool,
    local: bool,
    fav_at: Option<i64>,
    /// Засчитанные прослушивания, из них дослушанные, и короткие (пропуски).
    plays: u32,
    completed: u32,
    skips: u32,
    last_at: i64,
    /// Прослушивания за 60 дней: недавние и дослушанные весят больше.
    heat: f64,
}

impl Song {
    /// Включали и всё время бросали.
    fn abandoned(&self) -> bool {
        self.skips >= 3 && self.completed == 0 && self.skips > 2 * self.plays
    }
    fn heard(&self) -> bool {
        self.plays + self.skips > 0
    }
}

struct Play {
    song: usize,
    at: i64,
    /// 1 — дослушано, 0,5 — засчитано, 0 — пропуск.
    weight: f64,
}

/// Всё, что известно о слушателе на момент `now`.
pub struct Taste {
    now: i64,
    tz: i32,
    day: i64,
    songs: Vec<Song>,
    index: HashMap<TrackKey, usize>,
    /// Песня под любым написанием и в любой версии.
    forms: HashMap<TrackKey, usize>,
    /// Песни, которые слушатель пропустил дважды: новыми их не предлагаем.
    pub unwanted: HashSet<TrackKey>,
    /// Отвергнутые «Не нравится»: их нет ни в одном миксе.
    pub disliked: HashSet<TrackKey>,
    /// Прослушивания от старых к новым.
    plays: Vec<Play>,
}

/// Из чего собирать: выбирается до похода в сеть, чтобы знать, кого там искать.
#[derive(Default, Debug)]
pub struct Plan {
    /// Исполнители миксов: ключ и имя.
    artists: Vec<(String, String)>,
    /// Ещё любимые исполнители — для «Открытий» и новинок «Микса дня».
    more: Vec<(String, String)>,
    /// Песни-затравки.
    tracks: Vec<usize>,
    pub genre: Option<String>,
    /// Любимые песни разных исполнителей: новое — то, на чём сходятся несколько.
    landmarks: Vec<usize>,
    /// Любимые песни исполнителей миксов.
    artist_songs: Vec<(String, Vec<usize>)>,
    track_artists: Vec<(String, String)>,
}

impl Plan {
    /// Исполнители, о которых нужно спросить сеть и фонотеку: ключ и имя, без повторов.
    pub fn seeds(&self) -> Vec<(String, String)> {
        let mut seen = HashSet::new();
        let all = self.artists.iter().chain(&self.track_artists).chain(&self.more);
        all.filter(|(k, _)| seen.insert(k.clone())).cloned().collect()
    }

    /// Песни, радио которых нужно спросить.
    fn radios(&self) -> Vec<usize> {
        let mut seen = HashSet::new();
        let songs = self.artist_songs.iter().flat_map(|a| &a.1);
        self.tracks.iter().chain(&self.landmarks).chain(songs).copied().filter(|i| seen.insert(*i)).collect()
    }
}

/// Ответ сети об одном исполнителе: его популярные треки и популярные треки похожих (с весом).
#[derive(Default, Debug)]
pub struct SeedNet {
    pub own: Vec<(NetTrack, f64)>,
    pub related: Vec<(NetTrack, f64)>,
}

/// Всё, что ответила сеть.
#[derive(Default, Debug)]
pub struct Net {
    /// По ключу исполнителя.
    pub artists: HashMap<String, SeedNet>,
    /// Похожее на песню по её ключу, ближайшее первым.
    pub radios: HashMap<TrackKey, Vec<NetTrack>>,
}

#[derive(Clone, Debug)]
pub enum Item {
    Record(RecordingId),
    Remote(NetTrack),
}

#[derive(Clone, Debug)]
pub struct Pick {
    pub item: Item,
    pub key: TrackKey,
    /// Все написания: песня в другой версии — та же песня.
    pub forms: Vec<TrackKey>,
    pub weight: f64,
}

/// Собранный микс.
#[derive(Debug)]
pub struct Draft {
    pub id: String,
    pub kind: MixKind,
    pub picks: Vec<Pick>,
}

impl Draft {
    /// Места самых заметных треков (для обложек и подписи), сначала самые весомые.
    pub fn lead(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.picks.len()).collect();
        order.sort_by(|a, b| self.picks[*b].weight.total_cmp(&self.picks[*a].weight));
        // Микс исполнителя представляют похожие из каталога, а не то, что просто играло рядом.
        if matches!(self.kind, MixKind::Artist { .. }) {
            order.sort_by_key(|i| matches!(self.picks[*i].item, Item::Record(_)));
        }
        // Песня-затравка и сам исполнитель — лицо своего микса.
        if matches!(self.kind, MixKind::Track { .. } | MixKind::Artist { .. }) {
            order.retain(|i| *i != 0);
            order.insert(0, 0);
        }
        order
    }
}

impl Taste {
    /// `listens` — от новых к старым; `rows` — записи истории и избранного.
    pub fn new(now: i64, tz: i32, listens: &[MixListen], rows: Vec<MixTrackRow>) -> Self {
        let mut t = Self {
            now,
            tz,
            day: local_day(now, tz),
            songs: Vec::new(),
            index: HashMap::new(),
            forms: HashMap::new(),
            unwanted: HashSet::new(),
            disliked: HashSet::new(),
            plays: Vec::new(),
        };
        let ids: HashMap<RecordingId, usize> = rows.into_iter().map(|r| (r.recording_id, t.add(r))).collect();
        for l in listens.iter().rev() {
            let Some(&song) = ids.get(&l.recording_id) else { continue };
            let counted = l.listened_ms >= COUNTED_MS || l.completed;
            let weight = if l.completed { 1.0 } else if counted { 0.5 } else { 0.0 };
            let s = &mut t.songs[song];
            s.last_at = s.last_at.max(l.played_at_ms);
            s.plays += u32::from(counted);
            s.completed += u32::from(l.completed);
            s.skips += u32::from(!counted);
            let days = days_ago(now, l.played_at_ms);
            if days < 60.0 {
                s.heat += weight * decay(days, 14.0);
            }
            t.plays.push(Play { song, at: l.played_at_ms, weight });
        }
        t
    }

    /// Добавляет запись. Другая копия известной песни сливается с ней; играть будем лучшую из них.
    pub fn add(&mut self, r: MixTrackRow) -> usize {
        let key = song_key(&r.title, &r.artist);
        let (playable, local) = (r.candidate_id.is_some(), r.source.is_none());
        if let Some(&i) = self.index.get(&key) {
            let s = &mut self.songs[i];
            if (playable, playable && local) > (s.playable, s.playable && s.local) {
                (s.id, s.playable, s.local) = (r.recording_id, playable, local);
            }
            s.fav_at = s.fav_at.max(r.favorite_at_ms);
            if s.genre.is_empty() {
                s.genre = first_genre(&r.genre).to_owned();
            }
            return i;
        }
        let i = self.songs.len();
        self.index.insert(key.clone(), i);
        let forms = song_forms(&r.title, &r.artist);
        for form in &forms {
            self.forms.entry(form.clone()).or_insert(i);
        }
        self.songs.push(Song {
            id: r.recording_id,
            key,
            forms,
            duration_ms: r.duration_ms,
            artist: main_artist(&r.artist).to_owned(),
            genre: first_genre(&r.genre).to_owned(),
            title: r.title,
            playable,
            local,
            fav_at: r.favorite_at_ms,
            plays: 0,
            completed: 0,
            skips: 0,
            last_at: 0,
            heat: 0.0,
        });
        i
    }

    /// Своя песня, под каким бы написанием и в какой бы версии её ни дала сеть.
    fn find(&self, key: &TrackKey, forms: &[TrackKey]) -> Option<&Song> {
        self.index.get(key).or_else(|| forms.iter().find_map(|f| self.forms.get(f))).map(|i| &self.songs[*i])
    }

    /// Версии, которые слушатель включает сам.
    fn versions(&self) -> HashSet<Version> {
        let mine = self.songs.iter().filter(|s| s.plays > 0 || s.fav_at.is_some());
        own_versions(mine.map(|s| (s.title.as_str(), s.artist.as_str())))
    }

    /// Песни плана, радио которых нужно спросить, и их записи.
    pub fn landmarks(&self, plan: &Plan) -> Vec<(RecordingId, Landmark)> {
        let landmark = |s: &Song| Landmark {
            key: s.key.clone(),
            title: s.title.clone(),
            artist: s.artist.clone(),
            duration_ms: s.duration_ms.map(u64::from),
            video: None,
        };
        plan.radios().into_iter().map(|i| (self.songs[i].id, landmark(&self.songs[i]))).collect()
    }

    /// Слушали достаточно, чтобы что-то советовать.
    pub fn enough(&self) -> bool {
        self.plays.iter().filter(|p| p.weight > 0.0).count() >= MIN_LISTENS
    }

    fn chance(&self, mix: &str) -> Chance {
        Chance(format!("{}\n{mix}", self.day))
    }

    /// Можно ли брать песню в микс.
    fn usable(&self, s: &Song) -> bool {
        s.playable && !self.rejected(s)
    }

    fn rejected(&self, s: &Song) -> bool {
        s.abandoned() || s.forms.iter().chain([&s.key]).any(|f| self.disliked.contains(f))
    }

    fn fav_weight(&self, s: &Song) -> f64 {
        s.fav_at.map_or(0.0, |at| 0.4 + 0.8 * decay(days_ago(self.now, at), 30.0))
    }

    /// Насколько песня любима сейчас. Корень сглаживает: сто повторов не вытесняют всё остальное.
    fn love(&self, s: &Song) -> f64 {
        s.heat.sqrt() + self.fav_weight(s)
    }

    pub fn plan(&self) -> Plan {
        let unknown = normalize(UNKNOWN_ARTIST);
        let known = |key: &str| !key.is_empty() && key != unknown;
        // Исполнители: вес прослушиваний за 60 дней.
        let mut heat: HashMap<&str, (usize, f64, &str)> = HashMap::new();
        let mut recent: HashMap<usize, (usize, f64)> = HashMap::new();
        for p in self.plays.iter().filter(|p| p.weight > 0.0) {
            let days = days_ago(self.now, p.at);
            let s = &self.songs[p.song];
            if days < 60.0 && known(&s.key.1) {
                let e = heat.entry(&s.key.1).or_insert((0, 0.0, &s.artist));
                e.0 += 1;
                e.1 += p.weight * decay(days, 30.0);
            }
            if days < 14.0 {
                let e = recent.entry(p.song).or_default();
                e.0 += 1;
                e.1 += p.weight;
            }
        }
        let mut top: Vec<(&str, usize, f64, &str)> = heat.into_iter().map(|(k, (n, w, name))| (k, n, w, name)).collect();
        top.sort_by(|a, b| b.2.total_cmp(&a.2).then(a.0.cmp(b.0)));
        // Первый — всегда самый любимый, остальные меняются день ото дня среди следующих пяти.
        let strong: Vec<_> = top.iter().filter(|a| a.1 >= MIN_ARTIST_PLAYS).take(6).collect();
        let chance = self.chance("artists");
        let mut order: Vec<(f64, usize)> =
            strong.iter().enumerate().map(|(i, a)| (if i == 0 { -1.0 } else { chance.lot(a.2, "", a.0) }, i)).collect();
        order.sort_by(|a, b| a.0.total_cmp(&b.0));
        let own = |k: &str, name: &str| (k.to_owned(), name.to_owned());
        let artists: Vec<_> = order.iter().take(ARTIST_MIXES).map(|(_, i)| own(strong[*i].0, strong[*i].3)).collect();

        // Песни: на повторе последние две недели или только что в избранном.
        let mut seeds: Vec<(f64, i64, usize)> = Vec::new();
        for (i, s) in self.songs.iter().enumerate() {
            let fresh_fav = s.fav_at.filter(|at| days_ago(self.now, *at) < 7.0);
            let (n, w) = recent.get(&i).copied().unwrap_or_default();
            if self.usable(s) && known(&s.key.1) && (n >= REPEATS || fresh_fav.is_some()) {
                seeds.push((w + if fresh_fav.is_some() { 2.0 } else { 0.0 }, s.last_at.max(fresh_fav.unwrap_or(0)), i));
            }
        }
        seeds.sort_by(|a, b| b.0.total_cmp(&a.0).then(b.1.cmp(&a.1)).then_with(|| self.songs[a.2].key.cmp(&self.songs[b.2].key)));
        let mut busy: HashSet<&str> = artists.iter().map(|a| a.0.as_str()).collect();
        let tracks: Vec<usize> =
            seeds.iter().map(|s| s.2).filter(|i| busy.insert(&self.songs[*i].key.1)).take(TRACK_MIXES).collect();

        // Любимые сверх миксов: по прослушиваниям, затем по числу избранных.
        let mut favs: HashMap<&str, (usize, &str)> = HashMap::new();
        for s in self.songs.iter().filter(|s| s.fav_at.is_some() && known(&s.key.1)) {
            favs.entry(&s.key.1).or_insert((0, &s.artist)).0 += 1;
        }
        let mut favs: Vec<_> = favs.into_iter().collect();
        favs.sort_by(|a, b| b.1.0.cmp(&a.1.0).then(a.0.cmp(b.0)));
        let more = top.iter().map(|a| (a.0, a.3)).chain(favs.iter().map(|f| (f.0, f.1.1)));
        let more: Vec<_> =
            more.filter(|a| busy.insert(a.0)).take(NET_ARTISTS.saturating_sub(artists.len())).map(|a| own(a.0, a.1)).collect();

        let mut genres: HashMap<String, (usize, f64, &str)> = HashMap::new();
        for s in self.songs.iter().filter(|s| !s.genre.is_empty() && self.usable(s)) {
            let love = self.love(s);
            if love > 0.0 {
                let e = genres.entry(s.genre.to_lowercase()).or_insert((0, 0.0, &s.genre));
                e.0 += 1;
                e.1 += love;
            }
        }
        let genre = genres
            .into_iter()
            .filter(|(_, g)| g.0 >= 3)
            .max_by(|a, b| a.1.1.total_cmp(&b.1.1).then(b.0.cmp(&a.0)))
            .map(|(_, g)| g.2.to_owned());
        let track_artists = tracks.iter().map(|i| own(&self.songs[*i].key.1, &self.songs[*i].artist)).collect();

        // Ориентиры: самые любимые песни, по одной от исполнителя; из первых двадцати день ото дня берутся разные.
        let mut dear: Vec<(f64, usize)> = self
            .songs
            .iter()
            .enumerate()
            .filter(|(_, s)| self.usable(s) && known(&s.key.1))
            .map(|(i, s)| (self.love(s), i))
            .filter(|(love, _)| *love > 0.0)
            .collect();
        dear.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| self.songs[a.1].key.cmp(&self.songs[b.1].key)));
        let artist_songs = artists
            .iter()
            .map(|(key, _)| {
                let own = dear.iter().map(|d| d.1).filter(|i| self.songs[*i].key.1 == *key);
                (key.clone(), own.take(ARTIST_RADIOS).collect())
            })
            .collect();
        let mut names = HashSet::new();
        dear.retain(|(_, i)| names.insert(&self.songs[*i].key.1));
        dear.truncate(LANDMARKS * 5 / 2);
        let chance = self.chance("landmarks");
        let mut order: Vec<(f64, usize)> = dear.iter().map(|(love, i)| (chance.lot_of(*love, &self.songs[*i].key), *i)).collect();
        order.sort_by(|a, b| a.0.total_cmp(&b.0));
        let landmarks = order.into_iter().take(LANDMARKS).map(|o| o.1).collect();
        Plan { artists, more, tracks, genre, landmarks, artist_songs, track_artists }
    }

    /// Похожее из своей истории: что играло рядом с затравкой, плюс тот же жанр.
    fn neighbours(&self, seeds: &HashSet<usize>, artist: &str) -> Vec<(usize, f64)> {
        let mut near: HashMap<usize, f64> = HashMap::new();
        for (i, p) in self.plays.iter().enumerate().filter(|(_, p)| p.weight > 0.0 && seeds.contains(&p.song)) {
            let before = self.plays[..i].iter().rev().take_while(|q| p.at - q.at <= SESSION_MS);
            let after = self.plays[i + 1..].iter().take_while(|q| q.at - p.at <= SESSION_MS);
            for q in before.chain(after).filter(|q| q.weight > 0.0) {
                *near.entry(q.song).or_default() += 1.0;
            }
        }
        let mut genres: HashMap<String, usize> = HashMap::new();
        for s in self.songs.iter().filter(|s| s.key.1 == artist && !s.genre.is_empty()) {
            *genres.entry(s.genre.to_lowercase()).or_default() += 1;
        }
        let genre = genres.into_iter().max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0))).map(|g| g.0);
        let mut out = Vec::new();
        for (i, s) in self.songs.iter().enumerate().filter(|(_, s)| self.usable(s) && s.key.1 != artist) {
            // Делим на корень прослушиваний: то, что играет всегда, — сосед всему подряд.
            let mut w = near.get(&i).map_or(0.0, |n| n / f64::from(s.plays.max(1)).sqrt());
            if genre.as_ref().is_some_and(|g| s.genre.to_lowercase() == *g) {
                w += 0.3;
            }
            if w > 0.0 {
                out.push((i, w));
            }
        }
        out
    }
}

/// Случай одного микса: день и название. У каждой песни он свой и от порядка вопросов не зависит.
struct Chance(String);

impl Chance {
    /// От 0 (не выпадает) до 1.
    fn unit(&self, title: &str, artist: &str) -> f64 {
        ((hash(&format!("{}\n{title}\n{artist}", self.0)) >> 11) + 1) as f64 / (1u64 << 53) as f64
    }

    /// Жребий для взвешенного выбора без возврата: меньше — раньше.
    fn lot(&self, weight: f64, title: &str, artist: &str) -> f64 {
        -self.unit(title, artist).ln() / weight.max(1e-6)
    }

    fn lot_of(&self, weight: f64, key: &TrackKey) -> f64 {
        self.lot(weight, &key.0, &key.1)
    }

    fn unit_of(&self, key: &TrackKey) -> f64 {
        self.unit(&key.0, &key.1)
    }
}

/// До `count` исполнителей из похожих `near`: каждый день разные, одинаково здесь и на телефоне.
pub fn pick_related(day: i64, near: &[u64], count: usize) -> Vec<u64> {
    let chance = Chance(format!("{day}\nrelated"));
    let mut order: Vec<(f64, u64)> = near.iter().map(|id| (chance.unit(&id.to_string(), ""), *id)).collect();
    order.sort_by(|a, b| a.0.total_cmp(&b.0));
    order.into_iter().take(count).map(|o| o.1).collect()
}

/// Что уже взято в микс: песни под всеми написаниями и число треков на исполнителя.
#[derive(Default)]
struct Taken {
    keys: HashSet<TrackKey>,
    artists: HashMap<String, usize>,
}

/// Берёт до `n` треков из `pool`: случайно, но чаще те, что весят больше; не больше `cap` на исполнителя.
fn choose(pool: &[Pick], n: usize, cap: usize, taken: &mut Taken, chance: &Chance) -> Vec<Pick> {
    let mut order: Vec<(f64, usize)> = pool.iter().enumerate().map(|(i, p)| (chance.lot_of(p.weight, &p.key), i)).collect();
    order.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut out = Vec::new();
    for (_, i) in order {
        if out.len() >= n {
            break;
        }
        let p = &pool[i];
        let count = taken.artists.entry(p.key.1.clone()).or_default();
        if *count < cap && !taken.keys.contains(&p.key) && !p.forms.iter().any(|f| taken.keys.contains(f)) {
            taken.keys.insert(p.key.clone());
            taken.keys.extend(p.forms.iter().cloned());
            *count += 1;
            out.push(p.clone());
        }
    }
    out
}

/// Порядок без одного исполнителя подряд, пока есть другие. В отличие от раундов радио не копит
/// в хвосте треки исполнителя, которого больше остальных: его очередь подходит, как только он
/// составляет половину остатка. `last` — исполнитель, стоящий перед списком.
fn spread(picks: Vec<Pick>, mut last: Option<String>, chance: &Chance) -> Vec<Pick> {
    let mut groups: Vec<(String, Vec<Pick>)> = Vec::new();
    let mut left = picks.len();
    for p in picks {
        match groups.iter_mut().find(|g| g.0 == p.key.1) {
            Some(g) => g.1.push(p),
            None => groups.push((p.key.1.clone(), vec![p])),
        }
    }
    groups.sort_by(|a, b| a.0.cmp(&b.0));
    for g in &mut groups {
        g.1.sort_by(|a, b| chance.unit_of(&b.key).total_cmp(&chance.unit_of(&a.key)));
    }
    let mut out = Vec::with_capacity(left);
    while left > 0 {
        let live: Vec<usize> = (0..groups.len()).filter(|&i| !groups[i].1.is_empty()).collect();
        let mut free: Vec<usize> = live.iter().copied().filter(|&i| Some(&groups[i].0) != last.as_ref()).collect();
        if free.is_empty() {
            free = live;
        }
        let pressing = free.iter().copied().find(|&i| groups[i].1.len() * 2 > left);
        let next = pressing.unwrap_or_else(|| {
            let total: usize = free.iter().map(|&i| groups[i].1.len()).sum();
            let mut at = ((chance.unit("", &left.to_string()) * total as f64) as usize).min(total - 1);
            *free.iter().find(|&&i| {
                let n = groups[i].1.len();
                let hit = at < n;
                at = at.saturating_sub(n);
                hit
            }).unwrap_or(&free[0])
        });
        last = Some(groups[next].0.clone());
        out.extend(groups[next].1.pop());
        left -= 1;
    }
    out
}

/// Микс с треками из сети короче `MIN_NET` остаётся без них; слишком короткий не нужен вовсе.
fn settle(mut picks: Vec<Pick>) -> Option<Vec<Pick>> {
    if picks.len() < MIN_NET {
        picks.retain(|p| matches!(p.item, Item::Record(_)));
    }
    (picks.len() >= MIN_LOCAL).then_some(picks)
}

fn part_code(part: DayPart) -> &'static str {
    match part {
        DayPart::Morning => "morning",
        DayPart::Day => "day",
        DayPart::Evening => "evening",
        DayPart::Night => "night",
    }
}

/// Сборка набора: помнит, что уже разошлось по миксам, чтобы они не повторяли друг друга.
struct Builder<'a> {
    t: &'a Taste,
    net: Option<&'a Net>,
    versions: HashSet<Version>,
    used: HashMap<TrackKey, i32>,
    out: Vec<Draft>,
}

impl Builder<'_> {
    fn pick(&self, item: Item, key: &TrackKey, forms: &[TrackKey], weight: f64) -> Pick {
        let used = self.used.get(key).copied().unwrap_or(0);
        Pick { item, key: key.clone(), forms: forms.to_vec(), weight: weight * REUSE.powi(used) }
    }

    fn song(&self, s: &Song, weight: f64) -> Pick {
        self.pick(Item::Record(s.id), &s.key, &s.forms, weight)
    }

    /// Трек из сети. Известная песня играет своей копией; отвергнутая не берётся. `unheard` — только неигранное.
    fn remote(&self, t: &NetTrack, weight: f64, unheard: bool) -> Option<Pick> {
        let key = song_key(t.title(), t.artist());
        let forms = song_forms(t.title(), t.artist());
        match self.t.find(&key, &forms) {
            Some(s) if self.t.rejected(s) || (unheard && (s.heard() || s.fav_at.is_some())) => return None,
            Some(s) if s.playable => return Some(self.song(s, weight)),
            None if !self.welcomes(t, &forms) => return None,
            _ => {}
        }
        Some(self.pick(Item::Remote(t.clone()), &key, &forms, weight))
    }

    /// Можно ли вообще предлагать этот новый трек.
    fn welcomes(&self, t: &NetTrack, forms: &[TrackKey]) -> bool {
        song_length(t.duration_ms())
            && !forms.iter().any(|f| self.t.unwanted.contains(f) || self.t.disliked.contains(f))
            && versions(t.title(), t.artist()).iter().all(|v| self.versions.contains(v))
    }

    /// Треки, к которым ведут песни `songs` и похожие на `artists`. Советы складываются; куб суммы делает то,
    /// на чём сошлись несколько песен, намного вероятнее одиночной подсказки.
    fn advised<'k>(&self, songs: &[usize], artists: impl IntoIterator<Item = &'k str>) -> Vec<(NetTrack, f64)> {
        let Some(net) = self.net else { return Vec::new() };
        let mut sums: Vec<(NetTrack, f64)> = Vec::new();
        let mut index: HashMap<TrackKey, usize> = HashMap::new();
        let mut add = |list: &mut dyn Iterator<Item = (&NetTrack, f64)>| {
            // Две версии песни в одном списке — один совет.
            let mut voted = HashSet::new();
            for (t, weight) in list {
                let forms = song_forms(t.title(), t.artist());
                let at = forms.iter().find_map(|f| index.get(f)).copied().unwrap_or_else(|| {
                    sums.push((t.clone(), 0.0));
                    sums.len() - 1
                });
                for form in forms {
                    index.entry(form).or_insert(at);
                }
                if voted.insert(at) {
                    sums[at].1 += weight;
                }
            }
        };
        for song in songs {
            if let Some(list) = net.radios.get(&self.t.songs[*song].key) {
                add(&mut list.iter().enumerate().map(|(place, t)| (t, closeness(place))));
            }
        }
        for artist in artists {
            if let Some(n) = net.artists.get(artist) {
                add(&mut n.related.iter().map(|(t, w)| (t, w * RELATED)));
            }
        }
        sums.into_iter().map(|(t, sum)| (t, sum.powi(3))).collect()
    }

    fn push(&mut self, id: String, kind: MixKind, picks: Vec<Pick>) {
        let keys: HashSet<&TrackKey> = picks.iter().map(|p| &p.key).collect();
        let same = self.out.iter().any(|d| {
            let common = d.picks.iter().filter(|p| keys.contains(&p.key)).count();
            common as f64 >= SAME_SHARE * d.picks.len().min(picks.len()) as f64
        });
        if same {
            return;
        }
        for p in &picks {
            *self.used.entry(p.key.clone()).or_default() += 1;
        }
        self.out.push(Draft { id: format!("{id}@{}", self.t.day), kind, picks });
    }

    fn daily(&mut self, plan: &Plan) {
        let t = self.t;
        let chance = t.chance("daily");
        let familiar: Vec<Pick> =
            t.songs.iter().filter(|s| t.usable(s)).map(|s| self.song(s, t.love(s))).filter(|p| p.weight > 0.0).collect();
        let fresh: Vec<Pick> = match self.net {
            Some(_) => {
                let seeds = plan.seeds();
                let advised = self.advised(&plan.radios(), seeds.iter().map(|s| s.0.as_str()));
                advised.iter().filter_map(|(t, w)| self.remote(t, *w, true)).collect()
            }
            // Без сети новое — ещё не игранное из своей фонотеки у любимых исполнителей.
            None => {
                let near: HashSet<String> = plan.seeds().into_iter().map(|s| s.0).collect();
                let new = t.songs.iter().filter(|s| t.usable(s) && !s.heard() && s.fav_at.is_none());
                new.filter(|s| near.contains(&s.key.1)).map(|s| self.song(s, 1.0)).collect()
            }
        };
        let mut taken = Taken::default();
        let mut picks = choose(&familiar, SIZE * 7 / 10, CAP, &mut taken, &chance);
        // Не больше 30 % нового и в коротком миксе.
        let share = picks.len() * 3 / 7;
        picks.extend(choose(&fresh, share, CAP_NEW, &mut taken, &chance));
        picks.extend(choose(&familiar, SIZE - picks.len(), CAP, &mut taken, &chance));
        if let Some(picks) = settle(picks) {
            self.push("daily".into(), MixKind::Daily, spread(picks, None, &chance));
        }
    }

    /// Треки исполнителя: знакомые, ещё не игранные из фонотеки, популярные из сети.
    fn own_pool(&self, artist: &str) -> Vec<Pick> {
        let t = self.t;
        let mut pool: Vec<Pick> = t
            .songs
            .iter()
            .filter(|s| s.key.1 == artist && t.usable(s))
            .map(|s| self.song(s, if s.heard() || s.fav_at.is_some() { 1.0 + t.love(s) } else { 0.6 }))
            .collect();
        if let Some(n) = self.net.and_then(|n| n.artists.get(artist)) {
            // Каталог отдаёт и песни под другим именем (Mika Nakashima — Nana): это всё ещё он.
            pool.extend(n.own.iter().filter_map(|(d, w)| self.remote(d, 0.7 * w, false)));
        }
        pool
    }

    /// Соседи по сеансам и жанру.
    fn near_pool(&self, seeds: &HashSet<usize>, artist: &str) -> Vec<Pick> {
        self.t.neighbours(seeds, artist).into_iter().map(|(i, w)| self.song(&self.t.songs[i], w)).collect()
    }

    /// Похожее на песни `songs` и популярное у исполнителей, похожих на этого. Без сети пусто.
    fn similar_pool(&self, songs: &[usize], artist: &str) -> Vec<Pick> {
        let advised = self.advised(songs, [artist]);
        advised.iter().filter_map(|(t, w)| self.remote(t, *w, false)).filter(|p| p.key.1 != artist).collect()
    }

    fn artist(&mut self, key: &str, name: &str, songs: &[usize]) {
        let chance = self.t.chance(&format!("artist:{key}"));
        let seeds = (0..self.t.songs.len()).filter(|i| self.t.songs[*i].key.1 == key).collect();
        let (own, near, similar) = (self.own_pool(key), self.near_pool(&seeds, key), self.similar_pool(songs, key));
        let mut taken = Taken::default();
        let mut picks = choose(&own, OWN, usize::MAX, &mut taken, &chance);
        let own_keys: HashSet<TrackKey> = own.iter().map(|p| p.key.clone()).collect();
        // Без самого исполнителя это не его микс.
        if picks.len() < 3 {
            return;
        }
        let neighbours = if similar.is_empty() { SIZE - OWN } else { NEIGHBOURS };
        picks.extend(choose(&near, neighbours, CAP_RELATED, &mut taken, &chance));
        picks.extend(choose(&similar, SIZE.saturating_sub(picks.len()), CAP_RELATED, &mut taken, &chance));
        picks.extend(choose(&own, OWN_ALONE.saturating_sub(picks.len()), usize::MAX, &mut taken, &chance));
        let Some(picks) = settle(picks) else { return };
        if picks.iter().filter(|p| own_keys.contains(&p.key)).count() < 3 {
            return;
        }
        // Микс исполнителя начинает он сам.
        let mut rest = picks;
        let own = (0..rest.len()).filter(|i| rest[*i].key.1 == key);
        let list = match own.min_by(|a, b| chance.unit_of(&rest[*a].key).total_cmp(&chance.unit_of(&rest[*b].key))) {
            Some(first) => {
                let lead = rest.remove(first);
                std::iter::once(lead).chain(spread(rest, Some(key.to_owned()), &chance)).collect()
            }
            None => spread(rest, None, &chance),
        };
        self.push(format!("artist:{key}"), MixKind::Artist { name: name.to_owned() }, list);
    }

    fn track(&mut self, seed: usize) {
        let s = &self.t.songs[seed];
        let id = format!("song:{}:{}", s.key.1, s.key.0);
        let chance = self.t.chance(&id);
        let first = self.song(s, 1.0);
        let keys = s.forms.iter().chain([&s.key]).cloned().collect();
        let mut taken = Taken { keys, artists: HashMap::from([(s.key.1.clone(), 1)]) };
        let mut picks = vec![first.clone()];
        picks.extend(choose(&self.own_pool(&s.key.1), 3, CAP, &mut taken, &chance));
        let similar = self.similar_pool(&[seed], &s.key.1);
        let near = self.near_pool(&HashSet::from([seed]), &s.key.1);
        // Сначала похожее на саму песню, потом немного того, что играло рядом. Чего не хватило — из обоих, поэтому
        // без сети микс весь из соседей.
        for (pool, most) in [(&similar, SIZE - NEIGHBOURS - picks.len()), (&near, NEIGHBOURS), (&similar, SIZE), (&near, SIZE)] {
            let room = most.min(SIZE - picks.len());
            picks.extend(choose(pool, room, CAP_RELATED, &mut taken, &chance));
        }
        let Some(picks) = settle(picks) else { return };
        let mut list = vec![first];
        list.extend(spread(picks.into_iter().skip(1).collect(), Some(s.key.1.clone()), &chance));
        self.push(id, MixKind::Track { title: s.title.clone(), artist: s.artist.clone() }, list);
    }

    fn genre(&mut self, name: &str) {
        let t = self.t;
        let low = name.to_lowercase();
        let pool: Vec<Pick> = t
            .songs
            .iter()
            .filter(|s| t.usable(s) && s.genre.to_lowercase() == low)
            .map(|s| self.song(s, 0.2 + t.love(s)))
            .collect();
        let chance = t.chance(&format!("genre:{low}"));
        let picks = choose(&pool, SIZE, CAP, &mut Taken::default(), &chance);
        let artists: HashSet<&str> = picks.iter().map(|p| p.key.1.as_str()).collect();
        // Горстка треков — это ещё не жанр.
        if picks.len() >= SIZE / 2 && artists.len() >= 4 {
            self.push(format!("genre:{low}"), MixKind::Genre { name: name.to_owned() }, spread(picks, None, &chance));
        }
    }

    /// Микс времени суток — только если в это время действительно слушают другое.
    fn part(&mut self, part: DayPart) {
        let t = self.t;
        let mut here: HashMap<usize, (usize, f64)> = HashMap::new();
        let (mut artists_in, mut artists_out): (HashMap<&str, usize>, HashMap<&str, usize>) = Default::default();
        let (mut n_in, mut n_out) = (0usize, 0usize);
        let mut days = HashSet::new();
        for p in t.plays.iter().filter(|p| p.weight > 0.0) {
            let age = days_ago(t.now, p.at);
            if age >= 90.0 {
                continue;
            }
            let artist = t.songs[p.song].key.1.as_str();
            if part_at(p.at, t.tz) == part {
                let e = here.entry(p.song).or_default();
                e.0 += 1;
                e.1 += p.weight * decay(age, 30.0);
                *artists_in.entry(artist).or_default() += 1;
                n_in += 1;
                days.insert(local_day(p.at, t.tz));
            } else {
                *artists_out.entry(artist).or_default() += 1;
                n_out += 1;
            }
        }
        if n_in < 20 || n_out < 20 || days.len() < 3 {
            return;
        }
        // Расстояние между распределениями исполнителей: 0 — одно и то же, 1 — ничего общего.
        // На малых числах оно велико и у случайной выборки, поэтому порог растёт с числом исполнителей.
        let all: HashSet<&str> = artists_in.keys().chain(artists_out.keys()).copied().collect();
        let share = |m: &HashMap<&str, usize>, a: &str, n: usize| m.get(a).copied().unwrap_or(0) as f64 / n as f64;
        let gap: f64 =
            all.iter().map(|a| (share(&artists_in, a, n_in) - share(&artists_out, a, n_out)).abs()).sum::<f64>() / 2.0;
        let k = all.len() as f64;
        let noise = 0.4 * ((k / n_in as f64).sqrt() + (k / n_out as f64).sqrt());
        if gap < (0.2 + noise).min(0.85) {
            return;
        }
        let mut pool: Vec<(usize, Pick)> = here
            .iter()
            .filter(|(i, _)| t.usable(&t.songs[**i]))
            .map(|(i, (n, w))| {
                let s = &t.songs[*i];
                // Песня, которую слушают именно сейчас, важнее той, что играет всегда.
                (*i, self.song(s, w.sqrt() * (0.2 + *n as f64 / f64::from(s.plays.max(1)))))
            })
            .collect();
        pool.sort_by_key(|p| p.0);
        let pool: Vec<Pick> = pool.into_iter().map(|p| p.1).collect();
        let chance = t.chance(part_code(part));
        if let Some(picks) = settle(choose(&pool, SIZE, CAP, &mut Taken::default(), &chance)) {
            self.push(format!("part:{}", part_code(part)), MixKind::PartOfDay { part }, spread(picks, None, &chance));
        }
    }

    fn discover(&mut self, plan: &Plan) {
        if self.net.is_none() {
            return;
        }
        let t = self.t;
        let heard: HashSet<&str> = t.songs.iter().filter(|s| s.heard()).map(|s| s.key.1.as_str()).collect();
        let mut pool = Vec::new();
        let seeds = plan.seeds();
        for (d, w) in self.advised(&plan.radios(), seeds.iter().map(|s| s.0.as_str())) {
            let key = song_key(d.title(), d.artist());
            let forms = song_forms(d.title(), d.artist());
            // Нет ни в истории, ни в избранном, ни в фонотеке.
            if t.find(&key, &forms).is_none() && self.welcomes(&d, &forms) {
                let w = if heard.contains(key.1.as_str()) { 0.4 * w } else { w };
                pool.push(self.pick(Item::Remote(d), &key, &forms, w));
            }
        }
        let chance = t.chance("discover");
        let picks = choose(&pool, SIZE, CAP_RELATED, &mut Taken::default(), &chance);
        if picks.len() >= MIN_NET {
            self.push("discover".into(), MixKind::Discover, spread(picks, None, &chance));
        }
    }

    fn rewind(&mut self) {
        let t = self.t;
        let pool: Vec<Pick> = t
            .songs
            .iter()
            .filter(|s| t.usable(s) && s.plays >= 3 && days_ago(t.now, s.last_at) > 60.0)
            .map(|s| self.song(s, f64::from(s.plays).sqrt()))
            .collect();
        let chance = t.chance("rewind");
        if let Some(picks) = settle(choose(&pool, SIZE, CAP, &mut Taken::default(), &chance)) {
            self.push("rewind".into(), MixKind::Rewind, spread(picks, None, &chance));
        }
    }
}

/// Все миксы в порядке показа. Без сети (`net: None`) — только из истории и фонотеки.
pub fn assemble(taste: &Taste, plan: &Plan, net: Option<&Net>, part: DayPart) -> Vec<Draft> {
    if !taste.enough() {
        return Vec::new();
    }
    let mut b = Builder { t: taste, net, versions: taste.versions(), used: HashMap::new(), out: Vec::new() };
    b.daily(plan);
    b.part(part);
    for ((key, name), (_, songs)) in plan.artists.iter().zip(&plan.artist_songs) {
        b.artist(key, name, songs);
    }
    for seed in &plan.tracks {
        b.track(*seed);
    }
    b.discover(plan);
    if let Some(g) = &plan.genre {
        b.genre(g);
    }
    b.rewind();
    b.out
}

#[cfg(test)]
#[path = "pick_tests.rs"]
mod tests;
