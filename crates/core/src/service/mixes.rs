//! Миксы «Главной»: подборки по тому, что слушает пользователь. Правила отбора — в `mixes/pick.rs`
//! (чистые функции), здесь — загрузка данных, сеть в рабочем потоке, кеш и воспроизведение.
//!
//! Набор собирается раз в сутки: сначала из истории и фонотеки (сразу на экран), затем рабочий поток
//! добавляет похожее на любимые песни (радио песни YouTube Music) и на любимых исполнителей (Deezer), и набор уходит на экран ещё раз.
//!
//! Набор — от аккаунта (ADR 0005): со входом он собирается только из общего — истории, избранного и реакций к началу дня, по
//! правилам, одинаковым на всех устройствах, поэтому неважно, какое из них этим займётся. Готовый лежит в аккаунте (`mix.set.*`,
//! микс времени суток — `mix.part.*`), и показывают все именно его. Кто видит историю заметно полнее, чем та, по которой набор
//! собран (телефон долго был без сети), собирает заново. Отдаём только после обмена, начатого позже сборки.
//! Без входа набор свой, с непрослушанными файлами фонотеки и жанрами.
//!
//! Кеш лежит в `kv_settings` (`home.mixes`; ни в синхронизацию, ни в резервную копию `home.*` не входит). Треки
//! из сети хранятся описанием: временные записи поиска не переживают перезапуск.

pub(super) mod pick;

use std::collections::{HashMap, HashSet};
use std::thread;

use core_model::i18n::tr;
use core_model::*;
use metadata::{Deezer, DzArtist, DzRanked, DzSound, DzTrack, Http, YtMusic, YtTrack};
use providers::covers::CoverStore;
use providers::local::UNKNOWN_ARTIST;
use storage::{MixTrackRow, normalize};

use super::home::HomeMsg;
use super::radio::Rng;
use super::{Core, Msg, unix_ms};
use super::advice::song_forms;
use super::shared::{MIX_PART, MIX_SET};
use super::song_radio::{Landmark, SongRadios};
use crate::online::{NetTrack, fetch_covers};
use pick::{Draft, Item, MIN_LISTENS, MIN_LOCAL, MIN_NET, Net, Plan, SeedNet, Taste, first_genre, main_artist, part_at, pick_related};

/// Ключ `kv_settings` с набором миксов (JSON).
const MIXES_KEY: &str = "home.mixes";
/// Прослушиваний, по которым судим о вкусе: хватает на пару лет, а разбор — десятки миллисекунд.
const HISTORY_LIMIT: u32 = 20_000;
const FAVORITES_LIMIT: u32 = 3_000;
/// Треков фонотеки на исполнителя и на жанр.
const ARTIST_TRACKS: u32 = 200;
const GENRE_TRACKS: u32 = 300;
/// Сеть: популярных треков самого исполнителя; похожих в ответе, из них берём; треков каждого.
const OWN_TOP: u32 = 12;
const RELATED_LIMIT: u32 = 20;
const RELATED_NEAREST: usize = 14;
const RELATED_TAKE: usize = 8;
const RELATED_TOP: u32 = 5;
/// Песен в ответе поиска, среди которых ищем нужную.
const FOUND_SONGS: usize = 5;
/// Номер правил подбора. Поднять при их смене: сегодняшний набор соберётся заново, а не завтра.
const RULES: u32 = 2;
/// Набор пересобирается, если история полнее хотя бы на столько записей и на такую долю.
const FULLER: u64 = 5;
const FULLER_PART: u64 = 50;
const COVERS: usize = 4;
const LABEL_ARTISTS: usize = 3;

/// Каталог исполнителей: Deezer; тесты подставляют свой ([`super::SourcesOptions::mix_catalog`]).
pub trait MixCatalog: Send + Sync {
    fn search_artist(&self, name: &str) -> Result<Vec<DzArtist>, String>;
    fn artist_top(&self, id: u64, limit: u32) -> Result<Vec<DzTrack>, String>;
    fn artist_related(&self, id: u64, limit: u32) -> Result<Vec<DzArtist>, String>;

    // Дальше — только для «Моей волны» (`service/wave.rs`): без них она обходится своей фонотекой.

    /// «Радио» исполнителя: он сам и похожие.
    fn artist_radio(&self, _id: u64, _limit: u32) -> Result<Vec<DzRanked>, String> {
        Ok(Vec::new())
    }
    fn artist_top_ranked(&self, _id: u64, _limit: u32) -> Result<Vec<DzRanked>, String> {
        Ok(Vec::new())
    }
    /// Хит-парад.
    fn chart(&self, _limit: u32) -> Result<Vec<DzRanked>, String> {
        Ok(Vec::new())
    }
    fn find_track(&self, _title: &str, _artist: &str) -> Result<Vec<DzTrack>, String> {
        Ok(Vec::new())
    }
    /// Громкость и темп трека; `None` — такого трека нет.
    fn track_sound(&self, _id: u64) -> Result<Option<DzSound>, String> {
        Ok(None)
    }

    // Радио песни (`service/song_radio.rs`): без него подбор идёт по похожим исполнителям.

    /// Песни YouTube Music по запросу.
    fn find_song(&self, _query: &str) -> Result<Vec<YtTrack>, String> {
        Ok(Vec::new())
    }
    /// Похожее на песню, ближайшее первым.
    fn song_radio(&self, _video_id: &str) -> Result<Vec<YtTrack>, String> {
        Ok(Vec::new())
    }
}

/// Настоящий каталог: похожие исполнители из Deezer, радио песни из YouTube Music.
pub(super) struct NetCatalog {
    deezer: Deezer,
    ytmusic: YtMusic,
}

impl NetCatalog {
    pub fn new(http: Http) -> Self {
        Self { deezer: Deezer::new(http.clone()), ytmusic: YtMusic::new(http) }
    }
}

impl MixCatalog for NetCatalog {
    fn search_artist(&self, name: &str) -> Result<Vec<DzArtist>, String> {
        self.deezer.search_artist(name).map_err(|e| e.to_string())
    }
    fn artist_top(&self, id: u64, limit: u32) -> Result<Vec<DzTrack>, String> {
        self.deezer.artist_top(id, limit).map_err(|e| e.to_string())
    }
    fn artist_related(&self, id: u64, limit: u32) -> Result<Vec<DzArtist>, String> {
        self.deezer.artist_related(id, limit).map_err(|e| e.to_string())
    }
    fn artist_radio(&self, id: u64, limit: u32) -> Result<Vec<DzRanked>, String> {
        self.deezer.artist_radio(id, limit).map_err(|e| e.to_string())
    }
    fn artist_top_ranked(&self, id: u64, limit: u32) -> Result<Vec<DzRanked>, String> {
        self.deezer.artist_top_ranked(id, limit).map_err(|e| e.to_string())
    }
    fn chart(&self, limit: u32) -> Result<Vec<DzRanked>, String> {
        self.deezer.chart(limit).map_err(|e| e.to_string())
    }
    fn find_track(&self, title: &str, artist: &str) -> Result<Vec<DzTrack>, String> {
        self.deezer.search_track(title, artist).map_err(|e| e.to_string())
    }
    fn track_sound(&self, id: u64) -> Result<Option<DzSound>, String> {
        self.deezer.track_sound(id).map_err(|e| e.to_string())
    }
    fn find_song(&self, query: &str) -> Result<Vec<YtTrack>, String> {
        self.ytmusic.search_songs(query, FOUND_SONGS).map_err(|e| e.to_string())
    }
    fn song_radio(&self, video_id: &str) -> Result<Vec<YtTrack>, String> {
        self.ytmusic.song_radio(video_id).map_err(|e| e.to_string())
    }
}

/// Трек микса в кеше: запись фонотеки или описание трека из сети.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub(super) enum StoredItem {
    #[serde(rename = "r")]
    Record(i64),
    #[serde(rename = "n")]
    Remote { track: NetTrack, cover: Option<String> },
}

/// `MixKind` в кеше: контракт с экраном от формата хранения не зависит.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
enum StoredKind {
    Daily,
    Artist { name: String },
    Track { title: String, artist: String },
    Genre { name: String },
    Morning,
    Day,
    Evening,
    Night,
    Discover,
    Rewind,
}

impl From<&MixKind> for StoredKind {
    fn from(k: &MixKind) -> Self {
        match k.clone() {
            MixKind::Daily => Self::Daily,
            MixKind::Artist { name } => Self::Artist { name },
            MixKind::Track { title, artist } => Self::Track { title, artist },
            MixKind::Genre { name } => Self::Genre { name },
            MixKind::PartOfDay { part: DayPart::Morning } => Self::Morning,
            MixKind::PartOfDay { part: DayPart::Day } => Self::Day,
            MixKind::PartOfDay { part: DayPart::Evening } => Self::Evening,
            MixKind::PartOfDay { part: DayPart::Night } => Self::Night,
            MixKind::Discover => Self::Discover,
            MixKind::Rewind => Self::Rewind,
        }
    }
}

impl StoredKind {
    fn kind(&self) -> MixKind {
        match self.clone() {
            Self::Daily => MixKind::Daily,
            Self::Artist { name } => MixKind::Artist { name },
            Self::Track { title, artist } => MixKind::Track { title, artist },
            Self::Genre { name } => MixKind::Genre { name },
            Self::Morning => MixKind::PartOfDay { part: DayPart::Morning },
            Self::Day => MixKind::PartOfDay { part: DayPart::Day },
            Self::Evening => MixKind::PartOfDay { part: DayPart::Evening },
            Self::Night => MixKind::PartOfDay { part: DayPart::Night },
            Self::Discover => MixKind::Discover,
            Self::Rewind => MixKind::Rewind,
        }
    }

    fn part(&self) -> Option<DayPart> {
        match self.kind() {
            MixKind::PartOfDay { part } => Some(part),
            _ => None,
        }
    }

    /// Место в порядке показа.
    fn rank(&self) -> u8 {
        match self {
            Self::Daily => 0,
            Self::Morning | Self::Day | Self::Evening | Self::Night => 1,
            Self::Artist { .. } => 2,
            Self::Track { .. } => 3,
            Self::Discover => 4,
            Self::Genre { .. } => 5,
            Self::Rewind => 6,
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub(super) struct StoredMix {
    id: String,
    kind: StoredKind,
    items: Vec<StoredItem>,
    /// Места треков, самые заметные сначала: по ним обложки и подпись.
    lead: Vec<usize>,
}

impl From<Draft> for StoredMix {
    fn from(d: Draft) -> Self {
        let lead = d.lead();
        let items = d
            .picks
            .into_iter()
            .map(|p| match p.item {
                Item::Record(id) => StoredItem::Record(id.0),
                Item::Remote(track) => StoredItem::Remote { track, cover: None },
            })
            .collect();
        Self { id: d.id, kind: (&d.kind).into(), items, lead }
    }
}

/// Набор миксов на локальный день.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
struct MixSet {
    /// По каким правилам собран ([`RULES`]); у наборов прежних версий — 0.
    #[serde(default)]
    rules: u32,
    day: i64,
    /// Часть суток, для которой собран (или не набрался) её микс: код `part_index`.
    part: u8,
    /// Момент сборки: сетевая часть, даже поздняя, судит по той же истории — набор за день не меняется.
    at_ms: i64,
    tz: i32,
    /// Сеть уже ответила.
    net: bool,
    mixes: Vec<StoredMix>,
    /// Момент общего набора, который здесь показан (отдан или принят); 0 — набор пока только свой.
    #[serde(default)]
    shared: i64,
    /// То же о миксе времени суток и когда он собран.
    #[serde(default)]
    part_shared: i64,
    #[serde(default)]
    part_at: i64,
    /// По какому объёму истории аккаунта собран; без входа — 0.
    #[serde(default)]
    basis: u64,
}

/// Микс для других устройств. Треки — как в переносе музыки: найти их у себя может каждое.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
struct SharedMix {
    id: String,
    kind: Vec<String>,
    tracks: Vec<cloud::SharedTrack>,
    lead: Vec<usize>,
}

/// `mix.set.*`: миксы дня без микса времени суток.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
struct SharedSet {
    day: i64,
    mixes: Vec<SharedMix>,
    /// Объём истории, по которой собран; у прежних версий нет.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    basis: Option<u64>,
}

/// `mix.part.*`; `mix: None` — для этого времени микс не набрался.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
struct SharedPart {
    day: i64,
    part: String,
    mix: Option<SharedMix>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    basis: Option<u64>,
}

/// Имена — как у `DayPart` телефона.
const PARTS: [(&str, StoredKind); 4] =
    [("Morning", StoredKind::Morning), ("Day", StoredKind::Day), ("Evening", StoredKind::Evening), ("Night", StoredKind::Night)];

impl StoredKind {
    fn encode(&self) -> Vec<String> {
        let list = |parts: &[&str]| parts.iter().map(|p| (*p).to_owned()).collect();
        match self {
            Self::Daily => list(&["daily"]),
            Self::Artist { name } => list(&["artist", name]),
            Self::Track { title, artist } => list(&["song", title, artist]),
            Self::Genre { name } => list(&["genre", name]),
            Self::Discover => list(&["discover"]),
            Self::Rewind => list(&["rewind"]),
            part => list(&["part", PARTS.iter().find(|p| p.1 == *part).map_or("", |p| p.0)]),
        }
    }

    fn decode(parts: &[String]) -> Option<Self> {
        let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
        Some(match parts[..] {
            ["daily"] => Self::Daily,
            ["artist", name] => Self::Artist { name: name.into() },
            ["song", title, artist] => Self::Track { title: title.into(), artist: artist.into() },
            ["genre", name] => Self::Genre { name: name.into() },
            ["discover"] => Self::Discover,
            ["rewind"] => Self::Rewind,
            ["part", part] => PARTS.iter().find(|p| p.0 == part)?.1.clone(),
            _ => return None,
        })
    }
}

fn part_index(p: DayPart) -> u8 {
    match p {
        DayPart::Morning => 0,
        DayPart::Day => 1,
        DayPart::Evening => 2,
        DayPart::Night => 3,
    }
}

/// Состояние миксов в ядре.
#[derive(Default)]
pub(super) struct MixRuntime {
    /// Кеш из базы уже прочитан.
    loaded: bool,
    set: Option<MixSet>,
    /// Открытые сегодня миксы и места треков, которые показал экран: их состав сеть уже не меняет,
    /// а `PlayMix::start` указывает на строку именно того списка.
    shown: HashMap<String, Vec<usize>>,
    busy: bool,
    /// Сеть нужна, но адаптер с Deezer ещё не ответил: начнём, как появится.
    waiting: bool,
}

/// Ответ рабочего потока: полный набор с треками из сети.
pub(super) struct MixesMsg {
    at_ms: i64,
    result: Result<Vec<StoredMix>, String>,
}

/// Трек микса, который можно сыграть сейчас.
enum Live<'a> {
    Record(&'a MixTrackRow),
    Remote(&'a NetTrack, Option<&'a String>),
}

/// Сетевой набор заменяет местный. Микс времени суток от сети не зависит и остаётся текущим, а миксы
/// из `pinned` (их уже открывали) — какими были.
fn merge(old: &[StoredMix], new: Vec<StoredMix>, pinned: &HashSet<&String>) -> Vec<StoredMix> {
    let keep = |m: &&StoredMix| m.kind.part().is_some() || pinned.contains(&m.id);
    let kept: Vec<StoredMix> = old.iter().filter(keep).cloned().collect();
    let mut out: Vec<StoredMix> = new.into_iter().filter(|m| m.kind.part().is_none()).collect();
    for k in kept {
        match out.iter_mut().find(|m| m.id == k.id) {
            Some(m) => *m = k,
            None => out.push(k),
        }
    }
    out.sort_by_key(|m| m.kind.rank());
    out
}

/// Спрашивает каталог об исполнителях: их популярные треки и популярные треки похожих.
/// Ошибка — если большинство исполнителей осталось без ответа (попробуем при следующем открытии).
fn fetch_artists(
    cat: &dyn MixCatalog,
    seeds: &[(String, String)],
    day: i64,
) -> Result<HashMap<String, SeedNet>, String> {
    let ranked = |list: Vec<DzTrack>| -> Vec<(NetTrack, f64)> {
        list.into_iter().enumerate().map(|(i, t)| (t.into(), 1.0 / (1.0 + 0.15 * i as f64))).collect()
    };
    let mut tops: HashMap<u64, Vec<(NetTrack, f64)>> = HashMap::new();
    let mut net = HashMap::new();
    let (mut failed, mut in_a_row, mut last) = (0, 0, String::new());
    for (key, name) in seeds {
        let found = cat.search_artist(name).and_then(|found| {
            // Только точное имя: треки однофамильца или трибьюта хуже, чем ничего.
            let Some(a) = found.iter().find(|a| normalize(&a.name) == *key) else { return Ok(None) };
            Ok(Some((a.id, cat.artist_top(a.id, OWN_TOP)?, cat.artist_related(a.id, RELATED_LIMIT)?)))
        });
        let (id, own, related) = match found {
            Ok(Some(f)) => f,
            Ok(None) => {
                in_a_row = 0;
                continue;
            }
            Err(e) => {
                failed += 1;
                in_a_row += 1;
                last = e;
                // Сети нет: не ждать тайм-аут на каждом исполнителе.
                if in_a_row >= 2 {
                    return Err(last);
                }
                continue;
            }
        };
        in_a_row = 0;
        let near: Vec<u64> = related.iter().map(|a| a.id).filter(|r| *r != id).take(RELATED_NEAREST).collect();
        let near = pick_related(day, &near, RELATED_TAKE);
        let mut seed = SeedNet { own: ranked(own), related: Vec::new() };
        for r in near {
            if let std::collections::hash_map::Entry::Vacant(e) = tops.entry(r) {
                match cat.artist_top(r, RELATED_TOP) {
                    Ok(list) => {
                        e.insert(ranked(list));
                    }
                    Err(e) => log::info!("миксы: популярные треки исполнителя {r}: {e}"),
                }
            }
            seed.related.extend(tops.get(&r).cloned().unwrap_or_default());
        }
        net.insert(key.clone(), seed);
    }
    if failed * 2 > seeds.len() { Err(last) } else { Ok(net) }
}

/// Спрашивает обо всём, что нужно плану. Хватает ответа одного из двух: не ответил YouTube Music — остаётся Deezer,
/// не ответил Deezer — радио хотя бы половины песен.
fn fetch_net(
    cat: &dyn MixCatalog,
    radios: &SongRadios,
    seeds: &[(String, String)],
    songs: &[Landmark],
    day: i64,
) -> Result<Net, String> {
    let (artists, alike) = thread::scope(|s| {
        let alike = s.spawn(|| radios.around_all(cat, songs));
        let artists = fetch_artists(cat, seeds, day);
        (artists, alike.join().unwrap_or_else(|_| Err("поток радио песен упал".to_owned())))
    });
    let radios = alike.unwrap_or_else(|e| {
        log::info!("миксы: YouTube Music не ответил, подбираем по Deezer: {e}");
        HashMap::new()
    });
    let artists = match artists {
        Ok(a) => a,
        Err(e) if radios.values().filter(|r| !r.is_empty()).count() * 2 >= songs.len().max(1) => {
            log::info!("миксы: Deezer не ответил, подбираем по песням: {e}");
            HashMap::new()
        }
        Err(e) => return Err(e),
    };
    let radios = radios.into_iter().map(|(k, list)| (k, list.into_iter().map(NetTrack::from).collect())).collect();
    Ok(Net { artists, radios })
}

impl Core {
    /// Открыта «Главная»: показать миксы, при смене суток — собрать новые.
    pub(super) fn mixes_open(&mut self, tz_offset_min: i32) {
        self.mixes_open_at(unix_ms(), tz_offset_min);
    }

    fn mixes_open_at(&mut self, now: i64, tz: i32) {
        if !self.mixes.loaded {
            self.mixes.loaded = true;
            let json = self.db.get_setting(MIXES_KEY).ok().flatten();
            self.mixes.set = json.and_then(|j| serde_json::from_str(&j).ok()).filter(|s: &MixSet| s.rules == RULES);
        }
        let part = part_at(now, tz);
        let mut taste = None;
        let day = local_day(now, tz);
        let basis = self.mix_basis(day, tz);
        let there = self.shared_read::<SharedSet>(MIX_SET).is_some_and(|(_, s)| s.day == day && !fuller(basis, s.basis));
        match self.mixes.set.as_mut().filter(|s| s.day == day && !fuller(basis, Some(s.basis))) {
            Some(set) if set.part == part_index(part) => {}
            // Началось другое время суток: меняется только его микс.
            Some(_) => self.mixes_change_part(now, tz, part),
            // Сегодняшний набор уже собран на другом устройстве.
            None if there => {
                self.mixes.shown.clear();
                self.mixes.set = Some(MixSet {
                    rules: RULES,
                    day,
                    part: part_index(part),
                    at_ms: now,
                    tz,
                    net: true,
                    mixes: Vec::new(),
                    shared: 0,
                    part_shared: 0,
                    part_at: now,
                    basis,
                });
                self.mixes_share();
                self.mixes_change_part(now, tz, part);
            }
            None => {
                self.mixes.shown.clear();
                self.mixes.set = None;
                if let Some((t, plan)) = self.mix_taste(now, tz)
                    && t.enough()
                {
                    let mixes = pick::assemble(&t, &plan, None, part).into_iter().map(StoredMix::from).collect();
                    self.mixes.set = Some(MixSet { rules: RULES, day, part: part_index(part), at_ms: now, tz, net: false, mixes, shared: 0, part_shared: 0, part_at: now, basis });
                    self.mixes_save();
                    self.sync.remote_changed();
                    taste = Some((t, plan));
                }
            }
        }
        self.mixes_share();
        self.mixes_emit();
        self.mixes_fetch(taste);
    }

    /// Сколько знает об истории аккаунта к началу дня это устройство; без входа — 0.
    fn mix_basis(&self, day: i64, tz: i32) -> u64 {
        if self.account.user_id().is_none() {
            return 0;
        }
        let read = self.db.mix_basis(local_day_start_ms(day, tz) - 1);
        read.inspect_err(|e| log::warn!("объём истории не прочитан: {e}")).unwrap_or(0)
    }

    /// Сверяет набор с общим: чужой принимает, свой отдаёт. `true` — набор на экране поменялся.
    pub(super) fn mixes_share(&mut self) -> bool {
        let Some(set) = &self.mixes.set else { return false };
        let basis = set.basis;
        let (day, tz, own, own_part, part_at) = (set.day, set.tz, set.shared, set.part_shared, set.part_at);
        let synced = self.sync.synced_from();
        let may_give = |own: i64, made: i64| own == 0 && synced > 0 && synced >= made;
        let part = PARTS[usize::from(set.part.min(3))].0;
        let whole = set.net || !self.online_metadata;
        let give = whole && may_give(own, set.at_ms) && set.mixes.iter().any(|m| m.kind.part().is_none());
        let (mut changed, mut touched) = (false, false);

        match self.shared_read::<SharedSet>(MIX_SET).filter(|(at, s)| s.day == day && (*at == own || !fuller(basis, s.basis))) {
            Some((at, _)) if at == own => {}
            Some((at, theirs)) => {
                let mut mixes: Vec<StoredMix> = theirs.mixes.iter().filter_map(|m| self.mix_from_shared(m)).collect();
                if let Some(set) = &mut self.mixes.set {
                    mixes.extend(set.mixes.drain(..).filter(|m| m.kind.part().is_some()));
                    mixes.sort_by_key(|m| m.kind.rank());
                    // Новый момент: ответ сети о прежнем наборе уже не нужен.
                    let at_ms = unix_ms().max(set.at_ms + 1);
                    (set.mixes, set.shared, set.net, set.at_ms) = (mixes, at, true, at_ms);
                    set.basis = set.basis.max(theirs.basis.unwrap_or(0));
                }
                changed = true;
            }
            None if give => {
                let mixes = self.mixes.set.iter().flat_map(|s| &s.mixes).filter(|m| m.kind.part().is_none());
                let doc = SharedSet { day, mixes: mixes.map(|m| self.mix_to_shared(m)).collect(), basis: Some(basis) };
                let at = self.shared_write(MIX_SET, &doc);
                self.mixes.set.iter_mut().for_each(|s| s.shared = at);
                self.mixes_use_library();
                (changed, touched) = (true, true);
            }
            None => {}
        }

        match self.shared_read::<SharedPart>(MIX_PART).filter(|(_, p)| p.day == day && p.part == part).filter(|(at, p)| *at == own_part || !fuller(basis, p.basis)) {
            Some((at, _)) if at == own_part => {}
            Some((at, theirs)) => {
                let mix = theirs.mix.as_ref().and_then(|m| self.mix_from_shared(m));
                if let Some(set) = &mut self.mixes.set {
                    set.mixes.retain(|m| m.kind.part().is_none());
                    set.mixes.extend(mix);
                    set.mixes.sort_by_key(|m| m.kind.rank());
                    set.part_shared = at;
                }
                changed = true;
            }
            None if may_give(own_part, part_at) && part_at_now(tz) == part => {
                let mix = self.mixes.set.iter().flat_map(|s| &s.mixes).find(|m| m.kind.part().is_some());
                let doc = SharedPart { day, part: part.into(), mix: mix.map(|m| self.mix_to_shared(m)), basis: Some(basis) };
                let at = self.shared_write(MIX_PART, &doc);
                self.mixes.set.iter_mut().for_each(|s| s.part_shared = at);
                touched = true;
            }
            None => {}
        }

        if changed {
            self.mix_covers_fetch();
            self.mixes_reopen();
        }
        if changed || touched {
            self.mixes_save();
        }
        changed
    }

    fn mix_to_shared(&self, mix: &StoredMix) -> SharedMix {
        let track = |item: &StoredItem| match item {
            StoredItem::Record(id) => self.shared_track(RecordingId(*id), None),
            StoredItem::Remote { track, .. } => Some(self.shared_net_track(track)),
        };
        let (tracks, lead) = keep_known(mix.items.iter().map(track), &mix.lead);
        SharedMix { id: mix.id.clone(), kind: mix.kind.encode(), tracks, lead }
    }

    fn mix_from_shared(&mut self, mix: &SharedMix) -> Option<StoredMix> {
        let kind = StoredKind::decode(&mix.kind)?;
        let (items, lead) = keep_known(mix.tracks.iter().map(|t| self.shared_item(t)), &mix.lead);
        Some(StoredMix { id: mix.id.clone(), kind, items, lead })
    }

    /// Обложки принятых миксов — в рабочем потоке.
    fn mix_covers_fetch(&self) {
        let missing = self.mixes.set.iter().flat_map(|s| &s.mixes).flat_map(|m| &m.items).filter_map(|i| match i {
            StoredItem::Remote { track, cover: None } => track.remote().cover_url,
            _ => None,
        });
        let urls: Vec<String> = missing.collect();
        if urls.is_empty() || !self.online_metadata {
            return;
        }
        let (http, memo, tx, dir) =
            (self.online_http.clone(), self.online_memo.clone(), self.self_tx.clone(), self.covers_dir.clone());
        let spawned = thread::Builder::new().name("mix-covers".into()).spawn(move || {
            let covers = fetch_covers(&http, CoverStore::new(&dir).ok().as_ref(), &memo, urls);
            let _ = tx.send(Msg::Home(HomeMsg::MixCovers(covers)));
        });
        if let Err(e) = spawned {
            log::warn!("поток обложек миксов не запущен: {e}");
        }
    }

    pub(super) fn finish_mix_covers(&mut self, covers: &HashMap<String, CoverKey>) {
        let mut changed = false;
        for item in self.mixes.set.iter_mut().flat_map(|s| &mut s.mixes).flat_map(|m| &mut m.items) {
            if let StoredItem::Remote { track, cover: cover @ None } = item {
                *cover = track.remote().cover_url.and_then(|u| covers.get(&u)).map(|k| k.0.clone());
                changed |= cover.is_some();
            }
        }
        if changed {
            self.mixes_save();
            self.mixes_emit();
            self.mixes_reopen();
        }
    }

    /// Состав или обложки сменились: строки открытых страниц приходят заново.
    fn mixes_reopen(&mut self) {
        let shown: Vec<String> = std::mem::take(&mut self.mixes.shown).into_keys().collect();
        for id in shown {
            if self.mixes.set.as_ref().is_some_and(|s| s.mixes.iter().any(|m| m.id == id)) {
                self.mix_open(&id);
            }
        }
    }

    /// Историю очистили: миксы по ней больше не показываем.
    pub(super) fn mixes_forget(&mut self) {
        self.mixes = MixRuntime { loaded: true, busy: self.mixes.busy, ..Default::default() };
        self.save_setting(MIXES_KEY, "");
        // Общий набор составлен по той же истории. На других устройствах сегодняшний остаётся до завтра.
        if self.shared_read::<SharedSet>(MIX_SET).is_some() {
            self.shared_write(MIX_SET, &SharedSet { day: 0, mixes: Vec::new(), basis: None });
        }
    }

    /// Появился или пропал источник: если сетевая часть ждала адаптер с Deezer — начать.
    pub(super) fn mixes_sources_changed(&mut self) {
        if self.mixes.waiting {
            self.mixes_fetch(None);
        }
    }

    fn mixes_change_part(&mut self, now: i64, tz: i32, part: DayPart) {
        let taste = self.mix_taste(now, tz);
        let Some(set) = &mut self.mixes.set else { return };
        set.mixes.retain(|m| m.kind.part().is_none());
        set.part = part_index(part);
        (set.part_shared, set.part_at) = (0, now);
        if let Some((t, plan)) = taste {
            // Сборка целиком: микс времени суток сверяется с остальными, чтобы не повторить их.
            let fresh = pick::assemble(&t, &plan, None, part).into_iter().map(StoredMix::from);
            set.mixes.extend(fresh.filter(|m| m.kind.part().is_some()));
            set.mixes.sort_by_key(|m| m.kind.rank());
        }
        self.mixes_save();
        self.sync.remote_changed();
    }

    fn mixes_save(&self) {
        if let Some(set) = &self.mixes.set {
            match serde_json::to_string(set) {
                Ok(json) => self.save_setting(MIXES_KEY, &json),
                Err(e) => log::warn!("миксы не сохранены: {e}"),
            }
        }
    }

    /// Вкус и план миксов по нему: у аккаунта — на начало дня и только по общему, без входа — на момент `now` и с фонотекой.
    fn mix_taste(&self, now: i64, tz: i32) -> Option<(Taste, Plan)> {
        if self.account.user_id().is_some() {
            let taste = self.mix_taste_shared(local_day_start_ms(local_day(now, tz), tz), tz, now);
            // Аккаунт только начинают наполнять: ждать завтрашнего дня незачем.
            return taste.filter(|t| t.0.enough()).or_else(|| self.mix_taste_shared(now, tz, now));
        }
        self.mix_taste_own(now, tz)
    }

    /// `until` — до какого момента история в счёт; `now` задаёт день.
    fn mix_taste_shared(&self, until: i64, tz: i32, now: i64) -> Option<(Taste, Plan)> {
        let load = || -> storage::Result<(Taste, Plan)> {
            let last = until - i64::from(until < now);
            let listens = self.db.mix_listens(last, HISTORY_LIMIT)?;
            let mut ids: Vec<RecordingId> = listens.iter().map(|l| l.recording_id).collect();
            ids.extend(self.db.mix_favorites(last, FAVORITES_LIMIT)?);
            ids.sort_unstable_by_key(|r| r.0);
            ids.dedup();
            let mut rows = self.db.mix_tracks(&ids)?;
            for r in &mut rows {
                // Что из этого есть чем сыграть и под каким жанром, у каждого устройства своё.
                r.candidate_id = r.candidate_id.or(Some(CandidateId(0))).filter(|_| !r.title.trim().is_empty());
                r.genre.clear();
                r.favorite_at_ms = r.favorite_at_ms.filter(|at| *at <= last);
            }
            let mut taste = Taste::new(until, tz, &listens, rows);
            taste.unwanted = self.reactions.unwanted(last);
            taste.disliked = self.reactions.disliked_forms();
            let plan = if taste.enough() { taste.plan() } else { Plan::default() };
            Ok((taste, plan))
        };
        load().inspect_err(|e| log::warn!("миксы не собраны: {e}")).ok()
    }

    fn mix_taste_own(&self, now: i64, tz: i32) -> Option<(Taste, Plan)> {
        let load = || -> storage::Result<(Taste, Plan)> {
            let listens = self.db.mix_listens(now, HISTORY_LIMIT)?;
            if listens.len() < MIN_LISTENS {
                return Ok((Taste::new(now, tz, &[], Vec::new()), Plan::default()));
            }
            let mut ids: Vec<RecordingId> = listens.iter().map(|l| l.recording_id).collect();
            ids.extend(self.db.mix_favorites(now, FAVORITES_LIMIT)?);
            ids.sort_unstable_by_key(|r| r.0);
            ids.dedup();
            let mut taste = Taste::new(now, tz, &listens, self.db.mix_tracks(&ids)?);
            if !taste.enough() {
                return Ok((taste, Plan::default()));
            }
            taste.unwanted = self.reactions.unwanted(now);
            taste.disliked = self.reactions.disliked_forms();
            let plan = taste.plan();
            for (key, _) in plan.seeds() {
                for row in self.db.mix_artist_tracks(&key, ARTIST_TRACKS)? {
                    if normalize(main_artist(&row.artist)) == key {
                        taste.add(row);
                    }
                }
            }
            if let Some(genre) = &plan.genre {
                let seed = u32::try_from(local_day(now, tz)).unwrap_or(0);
                for row in self.db.mix_genre_tracks(genre, seed, GENRE_TRACKS)? {
                    if first_genre(&row.genre).to_lowercase() == genre.to_lowercase() {
                        taste.add(row);
                    }
                }
            }
            Ok((taste, plan))
        };
        load().inspect_err(|e| log::warn!("миксы не собраны: {e}")).ok()
    }

    /// Сетевая часть сегодняшнего набора в рабочем потоке, если её ещё нет и сеть разрешена.
    fn mixes_fetch(&mut self, taste: Option<(Taste, Plan)>) {
        self.mixes.waiting = false;
        let Some(set) = self.mixes.set.as_ref().filter(|s| !s.net) else { return };
        if self.mixes.busy || !self.online_metadata {
            return;
        }
        if !self.deezer_provider().2 {
            self.mixes.waiting = true;
            return;
        }
        let (at_ms, tz, day) = (set.at_ms, set.tz, set.day);
        let Some((taste, plan)) = taste.or_else(|| self.mix_taste(at_ms, tz)) else { return };
        let seeds = plan.seeds();
        if seeds.is_empty() {
            return;
        }
        // Найденное в YouTube Music играет через свой сервис адаптера: без него спрашивать незачем.
        let songs: Vec<Landmark> = if self.ytmusic_provider().2 {
            let song = |(id, song)| Landmark { video: self.song_video(id), ..song };
            taste.landmarks(&plan).into_iter().map(song).collect()
        } else {
            Vec::new()
        };
        let radios = self.song_radios.clone();
        let (http, memo, tx, dir) =
            (self.online_http.clone(), self.online_memo.clone(), self.self_tx.clone(), self.covers_dir.clone());
        let catalog = self.mix_catalog.clone();
        self.mixes.busy = true;
        let spawned = thread::Builder::new().name("home-mixes".into()).spawn(move || {
            let net = NetCatalog::new(http.clone());
            let catalog: &dyn MixCatalog = catalog.as_deref().unwrap_or(&net);
            let result = fetch_net(catalog, &radios, &seeds, &songs, day).map(|net| {
                let drafts = pick::assemble(&taste, &plan, Some(&net), part_at(at_ms, tz));
                let mut mixes: Vec<StoredMix> = drafts.into_iter().map(StoredMix::from).collect();
                // Обложки — только тех треков, что попали в миксы.
                let mut remote: Vec<(&NetTrack, &mut Option<String>)> = Vec::new();
                for item in mixes.iter_mut().flat_map(|m| &mut m.items) {
                    if let StoredItem::Remote { track, cover } = item {
                        remote.push((track, cover));
                    }
                }
                let urls = remote.iter().filter_map(|(t, _)| t.remote().cover_url).collect();
                let covers = fetch_covers(&http, CoverStore::new(&dir).ok().as_ref(), &memo, urls);
                for (track, cover) in remote {
                    *cover = track.remote().cover_url.and_then(|u| covers.get(&u)).map(|k| k.0.clone());
                }
                mixes
            });
            let _ = tx.send(Msg::Home(HomeMsg::Mixes(MixesMsg { at_ms, result })));
        });
        if let Err(e) = spawned {
            self.mixes.busy = false;
            log::warn!("поток миксов не запущен: {e}");
        }
    }

    /// Ответ рабочего потока. Ошибка сети оставляет местный набор: повторим при следующем открытии.
    pub(super) fn finish_mixes(&mut self, msg: MixesMsg) {
        self.mixes.busy = false;
        // Пока ходили в сеть, набор сменился (наступили новые сутки или очистили историю).
        if self.mixes.set.as_ref().is_none_or(|s| s.at_ms != msg.at_ms) {
            return self.mixes_fetch(None);
        }
        let mut fresh = match msg.result {
            Ok(m) => m,
            Err(e) => return log::info!("миксы: сеть недоступна, остаёмся с местными: {e}"),
        };
        // Аккаунту набор уходит таким, как собран; своими файлами треки заменятся после этого.
        if self.account.user_id().is_none() {
            fresh.iter_mut().for_each(|m| self.mix_use_library(m, m.kind == StoredKind::Discover));
        }
        fresh.retain(|m| m.items.len() >= if m.kind == StoredKind::Discover { MIN_NET } else { MIN_LOCAL });
        // Набор аккаунта должен быть целым и одинаковым: открытый микс обновляется вместе с остальными.
        let ours = self.account.user_id().is_some();
        if let Some(set) = &mut self.mixes.set {
            let pinned = if ours { HashSet::new() } else { self.mixes.shown.keys().collect() };
            set.mixes = merge(&set.mixes, fresh, &pinned);
            set.net = true;
        }
        self.mixes_save();
        if !self.mixes_share() && ours {
            self.mixes_reopen();
        }
        self.mixes_emit();
    }

    fn mixes_use_library(&mut self) {
        let Some(mut set) = self.mixes.set.take() else { return };
        set.mixes.iter_mut().for_each(|m| self.mix_use_library(m, false));
        self.mixes.set = Some(set);
    }

    /// Треки из сети, которые есть в фонотеке, играют своим файлом; `discover` — «Открытиям» они не нужны.
    fn mix_use_library(&self, mix: &mut StoredMix, discover: bool) {
        let mut drop = HashSet::new();
        for (i, item) in mix.items.iter_mut().enumerate() {
            if let StoredItem::Remote { track, .. } = item
                && let Some(own) = self.library_match(track.title(), track.artist())
            {
                if discover {
                    drop.insert(i);
                } else {
                    *item = StoredItem::Record(own.0);
                }
            }
        }
        if drop.is_empty() {
            return;
        }
        // Места сдвигаются: пересчитываем и `lead`.
        let moved: HashMap<usize, usize> =
            (0..mix.items.len()).filter(|i| !drop.contains(i)).enumerate().map(|(new, old)| (old, new)).collect();
        mix.lead = mix.lead.iter().filter_map(|i| moved.get(i).copied()).collect();
        let mut i = 0;
        mix.items.retain(|_| {
            i += 1;
            !drop.contains(&(i - 1))
        });
    }

    /// Записи фонотеки, упомянутые в миксах (удалённых нет).
    fn mix_rows<'a>(&self, mixes: impl IntoIterator<Item = &'a StoredMix>) -> HashMap<i64, MixTrackRow> {
        let ids: HashSet<i64> = mixes
            .into_iter()
            .flat_map(|m| &m.items)
            .filter_map(|i| if let StoredItem::Record(id) = i { Some(*id) } else { None })
            .collect();
        let ids: Vec<RecordingId> = ids.into_iter().map(RecordingId).collect();
        let rows = self.db.mix_tracks(&ids).inspect_err(|e| log::warn!("треки миксов не прочитаны: {e}")).unwrap_or_default();
        rows.into_iter().map(|r| (r.recording_id.0, r)).collect()
    }

    /// Файл фонотеки с этой песней, под каким бы написанием её ни дала сеть.
    pub(super) fn library_match(&self, title: &str, artist: &str) -> Option<RecordingId> {
        let find = |title: &str, artist: &str| self.db.radio_local_match(title, artist).ok().flatten().map(|r| r.recording_id);
        let main = main_artist(artist);
        find(title, artist).or_else(|| {
            song_forms(title, artist).iter().find_map(|(form, _)| {
                find(form, artist).or_else(|| if main == artist { None } else { find(form, main) })
            })
        })
    }

    /// Видео YouTube, которым сохранена запись.
    pub(super) fn song_video(&self, id: RecordingId) -> Option<String> {
        let rows = self.db.candidate_rows_for_recording(id).ok()?;
        rows.into_iter()
            .find(|r| r.provider_key.ends_with("/ytmusic") || r.provider_key.ends_with("/youtube"))
            .map(|r| r.external_id)
    }

    /// Какие сетевые треки можно играть: сервис есть или адаптер ещё проверяется после запуска.
    fn mix_remote_ok(&self) -> impl Fn(&NetTrack) -> bool + use<> {
        let checking = self.adapters.checking();
        let (deezer, ytmusic) = (self.deezer_provider().2, self.ytmusic_provider().2);
        move |t| checking || if matches!(t, NetTrack::Deezer(_)) { deezer } else { ytmusic }
    }

    pub(super) fn mixes_emit(&self) {
        let mut items = Vec::new();
        if let Some(set) = &self.mixes.set {
            let rows = self.mix_rows(&set.mixes);
            let remote_ok = self.mix_remote_ok();
            for m in &set.mixes {
                let live = live_items(m, &rows, &remote_ok);
                if live.len() >= MIN_LOCAL {
                    items.push(summary(m, &live));
                }
            }
        }
        self.emit(CoreEvent::Home(HomeEvent::Mixes { items }));
    }

    /// Микс сегодняшнего набора; неизвестный или вчерашний — понятная ошибка.
    fn mix_find(&self, id: &str) -> Option<StoredMix> {
        let mix = self.mixes.set.as_ref().and_then(|s| s.mixes.iter().find(|m| m.id == id)).cloned();
        if mix.is_none() {
            self.error(tr("Этот микс уже обновился. Откройте «Главную» ещё раз"));
        }
        mix
    }

    /// Временная запись для трека из сети (или своя, если его уже сохраняли).
    fn mix_register(&mut self, track: &NetTrack, cover: Option<&String>) -> Option<(SearchRecordingRow, String)> {
        let (pid, name, _) = self.net_provider(track);
        let track = track.remote();
        let covers = track.cover_url.clone().zip(cover.map(|c| CoverKey(c.clone()))).into_iter().collect();
        let row = self.remote.register_tracks(&self.db, vec![track], &pid, &name, covers).pop()?;
        Some((row, name))
    }

    pub(super) fn mix_open(&mut self, id: &str) {
        let Some(mix) = self.mix_find(id) else { return };
        let rows = self.mix_rows([&mix]);
        let live = live_items(&mix, &rows, &self.mix_remote_ok());
        let info = summary(&mix, &live);
        let mut tracks = Vec::with_capacity(live.len());
        let mut shown = Vec::with_capacity(live.len());
        for (pos, item) in live {
            tracks.push(match item {
                Live::Record(r) => MixTrack {
                    recording_id: r.recording_id,
                    title: r.title.clone(),
                    artist: r.artist.clone(),
                    album: r.album.clone(),
                    duration_ms: r.duration_ms.map(u64::from),
                    cover_key: r.cover_key.clone(),
                    is_favorite: r.favorite_at_ms.is_some(),
                    source: r.source.clone().unwrap_or_default(),
                },
                Live::Remote(track, cover) => {
                    let Some((r, source)) = self.mix_register(track, cover) else { continue };
                    MixTrack {
                        recording_id: r.recording_id,
                        title: r.title,
                        artist: r.artist,
                        album: r.album,
                        duration_ms: r.duration_ms.map(u64::from),
                        cover_key: r.cover_key,
                        is_favorite: r.is_favorite,
                        source,
                    }
                }
            });
            shown.push(pos);
        }
        self.mixes.shown.insert(mix.id, shown);
        let mix = Mix { track_count: tracks.len() as u32, ..info };
        self.emit(CoreEvent::Home(HomeEvent::MixOpened { mix, tracks }));
    }

    /// Записи микса для очереди или плейлиста: место в миксе, запись, копия. Пусто — ошибка уже показана.
    fn mix_recordings(&mut self, id: &str) -> Vec<(usize, RecordingId, Option<CandidateId>)> {
        let Some(mix) = self.mix_find(id) else { return Vec::new() };
        let rows = self.mix_rows([&mix]);
        let mut out = Vec::new();
        for (pos, item) in live_items(&mix, &rows, &self.mix_remote_ok()) {
            match item {
                Live::Record(r) => out.push((pos, r.recording_id, r.candidate_id)),
                Live::Remote(track, cover) => {
                    out.extend(self.mix_register(track, cover).map(|(r, _)| (pos, r.recording_id, None)));
                }
            }
        }
        if out.is_empty() {
            self.error(tr("В этом миксе не осталось треков, которые можно сыграть"));
        } else {
            self.mixes.shown.entry(mix.id).or_insert_with(|| out.iter().map(|t| t.0).collect());
        }
        out
    }

    pub(super) fn mix_play(&mut self, id: &str, start: Option<usize>, shuffle: bool) {
        let tracks = self.mix_recordings(id);
        // `start` — строка показанного списка; если тот трек с тех пор удалили, начинаем со следующего.
        let start = start.and_then(|i| self.mixes.shown.get(id)?.get(i).copied());
        let mut list = Vec::with_capacity(tracks.len());
        for (pos, recording, candidate) in tracks {
            if let Some((recording, candidate)) = self.promote_for_queue(recording, candidate) {
                list.push((pos, recording, candidate));
            }
        }
        if list.is_empty() {
            return;
        }
        // Как и у плейлиста: сессия радио заканчивается, прежняя музыка останавливается.
        self.handle_ui(UiCommand::ClearQueue { keep_active: false });
        let entries: Vec<(usize, QueueEntryId)> =
            list.into_iter().map(|(pos, r, c)| (pos, self.queue.append(r, c))).collect();
        let first = match start {
            Some(at) => entries.iter().position(|e| e.0 >= at).unwrap_or(0),
            None if shuffle => Rng::from_clock().below(entries.len()),
            None => 0,
        };
        let first = entries[first].1;
        // Перемешивание ставит активный трек первым: так доиграют все остальные, а не только хвост.
        self.queue.set_active(Some(first));
        self.queue.set_shuffle(shuffle);
        self.queue.set_active(None);
        self.queue_reset();
        self.play_entry(first);
        self.playback_changed();
    }

    pub(super) fn mix_save(&mut self, id: &str, name: &str) {
        let recordings: Vec<_> = self.mix_recordings(id).into_iter().map(|(_, r, c)| (r, c)).collect();
        if !recordings.is_empty() {
            self.handle_playlist(PlaylistCommand::Create { name: name.to_owned(), recordings });
        }
    }
}

/// История `mine` заметно полнее той, по которой собран набор.
fn fuller(mine: u64, theirs: Option<u64>) -> bool {
    let theirs = theirs.unwrap_or(0);
    mine >= theirs + FULLER.max(theirs / FULLER_PART)
}

/// Известные треки и места самых заметных среди них.
fn keep_known<T>(items: impl Iterator<Item = Option<T>>, lead: &[usize]) -> (Vec<T>, Vec<usize>) {
    let mut places = HashMap::new();
    let mut out = Vec::new();
    for (i, item) in items.enumerate() {
        if let Some(item) = item {
            places.insert(i, out.len());
            out.push(item);
        }
    }
    (out, lead.iter().filter_map(|i| places.get(i).copied()).collect())
}

/// Имя текущего времени суток.
fn part_at_now(tz: i32) -> &'static str {
    PARTS[usize::from(part_index(part_at(unix_ms(), tz)))].0
}

/// Треки микса, которые можно сыграть сейчас, и их места в миксе.
fn live_items<'a>(
    mix: &'a StoredMix,
    rows: &'a HashMap<i64, MixTrackRow>,
    remote_ok: &dyn Fn(&NetTrack) -> bool,
) -> Vec<(usize, Live<'a>)> {
    let live = |item: &'a StoredItem| match item {
        StoredItem::Record(id) => rows.get(id).filter(|r| r.candidate_id.is_some()).map(Live::Record),
        StoredItem::Remote { track, cover } => remote_ok(track).then_some(Live::Remote(track, cover.as_ref())),
    };
    mix.items.iter().enumerate().filter_map(|(i, item)| live(item).map(|l| (i, l))).collect()
}

/// Карточка микса: разные обложки и исполнители, самые заметные сначала.
fn summary(mix: &StoredMix, live: &[(usize, Live<'_>)]) -> Mix {
    let by_pos: HashMap<usize, &Live> = live.iter().map(|(i, l)| (*i, l)).collect();
    let mut covers: Vec<CoverKey> = Vec::new();
    let mut artists: Vec<String> = Vec::new();
    for item in mix.lead.iter().filter_map(|i| by_pos.get(i)) {
        let (artist, cover) = match item {
            Live::Record(r) => (r.artist.as_str(), r.cover_key.clone()),
            Live::Remote(t, c) => (t.artist(), c.map(|c| CoverKey(c.clone()))),
        };
        if let Some(c) = cover.filter(|c| covers.len() < COVERS && !covers.contains(c)) {
            covers.push(c);
        }
        let artist = main_artist(artist);
        if artist != UNKNOWN_ARTIST && !artist.is_empty() && !artists.iter().any(|a| normalize(a) == normalize(artist)) {
            artists.push(artist.to_owned());
        }
    }
    // Имя исполнителя уже в названии микса: в подписи — остальные, если они есть.
    if let StoredKind::Artist { name } = &mix.kind
        && artists.len() > 1
    {
        artists.retain(|a| normalize(a) != normalize(name));
    }
    artists.truncate(LABEL_ARTISTS);
    Mix { id: mix.id.clone(), kind: mix.kind.kind(), covers, artists, track_count: live.len() as u32 }
}

#[cfg(test)]
#[path = "mixes/tests.rs"]
mod tests;
