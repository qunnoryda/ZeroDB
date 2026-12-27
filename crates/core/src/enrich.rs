//! Обогащение метаданных из сети.
//!
//! Структура:
//! - [`MetadataSource`] — сетевые запросы (примитивы). Боевая реализация [`HttpSource`] оборачивает
//!   клиенты крейта `metadata`; в тестах подставляется фейк. Кеш и стратегия живут в ядре.
//! - [`find_lyrics`] и [`find_cover`] — конвейеры: сначала кеш (снимок `metadata_cache`, который
//!   актор подготовил заранее), затем сеть. Результаты сети возвращаются как [`CachePut`].
//! - [`Enricher`] — выделенный поток. Принимает задания из двух очередей (срочная для текущего трека,
//!   фоновая — по одному заданию), выполняет их и отдаёт [`EnrichResult`] актору через `sink`.
//!   Поток не владеет базой: все чтения и записи делает актор.
//! - Эпоха (`epoch`): при выключении настройки или её переключении актор увеличивает эпоху.
//!   Задания старой эпохи worker пропускает, а результаты старой эпохи актор не применяет к записям.

use core_model::i18n::trf;
use std::cmp::{Ordering, Reverse};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use core_model::{CoverKey, RecordingId};
use metadata::deezer::DzTrack;
use metadata::itunes::ItTrack;
use metadata::lrclib::parse_lrc;
use metadata::musicbrainz::MbRecording;
use metadata::{
    Candidate, CoverArtArchive, DOUBTFUL_THRESHOLD, Deezer, Genius, GeniusSong, Http, Itunes, LyricsOvh, Lrclib,
    MatchResult, MusicBrainz, NeSong, Netease, TrackQuery, Verdict, evaluate, match_score, normalize,
};
use providers::covers::CoverStore;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Срок годности ответа сервиса и текста песни: 30 дней.
pub const CACHE_TTL_MS: i64 = 30 * 24 * 3600 * 1000;

pub const SVC_MUSICBRAINZ: &str = "musicbrainz";
pub const SVC_DEEZER: &str = "deezer";
pub const SVC_ITUNES: &str = "itunes";
pub const SVC_LRCLIB: &str = "lrclib";
pub const SVC_GENIUS: &str = "genius";
pub const SVC_NETEASE: &str = "netease";
pub const SVC_LYRICS_OVH: &str = "lyrics_ovh";
/// Cover Art Archive: ответ по релизу MusicBrainz — ключ сохранённой обложки или «нет обложки».
pub const SVC_CAA: &str = "caa";

/// Имена источников для `metadata_origin`; совпадают с вариантами `MetadataOrigin`.
pub const SOURCE_CAA: &str = "CoverArtArchive";
pub const SOURCE_DEEZER: &str = "DeezerPublic";
pub const SOURCE_ITUNES: &str = "ITunesSearch";
pub const SOURCE_LRCLIB: &str = "LRCLIB";
pub const SOURCE_MUSICBRAINZ: &str = "MusicBrainz";
/// Текст и обложка из Genius (не входит в `MetadataOrigin`: строка пишется как есть).
pub const SOURCE_GENIUS: &str = "Genius";
/// Текст из NetEase Cloud Music (синхронизированный LRC или обычный текст).
pub const SOURCE_NETEASE: &str = "NetEase";
/// Текст из lyrics.ovh (только обычный текст).
pub const SOURCE_LYRICS_OVH: &str = "lyrics.ovh";
/// Текст, который пользователь вставил сам («Вставить свой текст…»). Автопоиск его не заменяет,
/// пока срок кеша не вышел (см. `service::lyrics`).
pub const SOURCE_MANUAL: &str = "свой текст";

/// Минимальный счёт совпадения с Genius. У Genius нет длительности, поэтому идеальное
/// название и исполнитель дают не больше 0.8; 0.75 отсекает слабые совпадения.
const GENIUS_MIN_SCORE: f32 = 0.75;
/// Сколько вариантов запроса максимум отдаём в сеть за одно задание.
const MAX_VARIANTS: usize = 6;
/// Сколько лучших вариантов запроса текста опрашиваем параллельно (каждый — по всем источникам).
const LYRICS_VARIANTS: usize = 3;
/// Срок ожидания ответов источников текста. Ответ позже срока игнорируется.
pub const LYRICS_DEADLINE: Duration = Duration::from_secs(8);
/// Сколько заданий обогащения выполняется одновременно.
pub const ENRICH_WORKERS: usize = 4;

/// Снимок свежих ответов из кеша: (сервис, ключ) → JSON.
pub type Snapshot = HashMap<(String, String), String>;

/// Ответ сервиса, который нужно записать в `metadata_cache`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachePut {
    pub service: &'static str,
    pub key: String,
    pub body: String,
}

/// Варианты пар (название, исполнитель) для сетевых запросов, от точного к менее точному.
/// Не больше [`MAX_VARIANTS`].
///
/// Подпись «Неизвестный исполнитель» — не имя, в запросы она не идёт. Из названия убираем шум
/// YouTube/SoundCloud (см. [`strip_noise_brackets`]), хвост « | …», «feat./ft. X»; исполнителю
/// срезаем « - Topic». Если исполнителя нет, а название похоже на «A - B», пробуем обе пары
/// (сначала «A — исполнитель», затем «B — исполнитель»). Если исполнитель есть, а в названии
/// тоже есть « - », это может быть «Исполнитель - Название» от загрузчика: берём обе пары
/// из названия, затем очищенное название с исходным исполнителем.
pub fn title_artist_variants(title: &str, artist: &str) -> Vec<(String, String)> {
    let raw = title.trim();
    let base = strip_noise_brackets(cut_pipe(raw));
    let base = base.trim();
    let whole = clean_piece(base);
    let artist = clean_artist(artist);
    let split = split_dash(base)
        .map(|(l, r)| (clean_piece(l), clean_piece(r)))
        .filter(|(l, r)| !l.is_empty() && !r.is_empty());

    let mut out: Vec<(String, String)> = Vec::new();
    if artist.is_empty() {
        match split {
            Some((l, r)) => {
                push_variant(&mut out, &r, &l);
                push_variant(&mut out, &l, &r);
            }
            None => push_variant(&mut out, &whole, ""),
        }
    } else {
        if let Some((l, r)) = &split {
            push_variant(&mut out, l, r);
            push_variant(&mut out, r, l);
        }
        push_variant(&mut out, &whole, &artist);
        if out.is_empty() {
            // Название состояло только из шума: отдаём как есть, лучше, чем ничего.
            push_variant(&mut out, raw, &artist);
        }
    }
    out.truncate(MAX_VARIANTS);
    out
}

fn push_variant(out: &mut Vec<(String, String)>, title: &str, artist: &str) {
    if !title.is_empty() && !out.iter().any(|(t, a)| t == title && a == artist) {
        out.push((title.to_owned(), artist.to_owned()));
    }
}

/// Исполнитель для запроса: без подписи «Неизвестный исполнитель», без « - Topic» и обрамления.
fn clean_artist(artist: &str) -> String {
    let a = artist.trim();
    if a == providers::local::UNKNOWN_ARTIST {
        return String::new();
    }
    let a = a.strip_suffix(" - Topic").or_else(|| a.strip_suffix(" – Topic")).unwrap_or(a);
    // Имена аккаунтов SoundCloud: «lil_peep», «artist.official», «ArtistOfficial», «ArtistVEVO».
    let spaced = a.replace(['_'], " ");
    clean_piece(strip_account_suffix(spaced.trim()))
}

/// Срезает приписки аккаунта в конце имени: «official», «VEVO», «(Official)» — слитно или
/// через пробел/точку/дефис. Имя целиком из приписки не трогаем.
fn strip_account_suffix(a: &str) -> &str {
    let lower = a.to_ascii_lowercase();
    for suffix in ["(official)", "[official]", "official", "vevo"] {
        if lower.len() > suffix.len() && lower.ends_with(suffix) {
            let head = a[..a.len() - suffix.len()].trim_end_matches([' ', '.', '-', '|']);
            if !head.is_empty() {
                return head;
            }
        }
    }
    a
}

/// Отрезает хвост « | …» (часто «| Official Video» или название канала).
fn cut_pipe(s: &str) -> &str {
    s.split('|').next().unwrap_or(s)
}

/// Слова, по которым скобки считаются шумом и удаляются целиком (без учёта регистра).
const NOISE_PHRASES: &[&str] = &[
    "official video",
    "official music video",
    "official audio",
    "official lyric video",
    "lyric video",
    "lyrics",
    "lyric",
    "audio",
    "visualizer",
    "visualiser",
    "original version",
    "original mix",
    "remastered",
    "remaster",
    "hd",
    "hq",
    "explicit",
    "feat",
    "ft",
    "featuring",
    // типичное для SoundCloud и YouTube
    "prod",
    "free download",
    "free dl",
    "out now",
    "premiere",
    "official",
    "music video",
    "mv",
    "4k",
    // переделки загрузчиков: текст и обложка у них от оригинала
    "slowed",
    "sped up",
    "speed up",
    "reverb",
    "bass boosted",
    "8d",
    "nightcore",
    "unreleased",
    "leak",
    "snippet",
];

/// Удаляет скобочные группы `(…)` и `[…]`, содержащие шумовую фразу из [`NOISE_PHRASES`].
/// Остальные скобки не трогаем: «(Live)» и «[Remix]» нужны для проверки версии.
fn strip_noise_brackets(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open) = rest.find(['(', '[']) {
        out.push_str(&rest[..open]);
        let close_ch = if rest.as_bytes()[open] == b'(' { ')' } else { ']' };
        let after = &rest[open + 1..];
        let Some(close) = after.find(close_ch) else {
            // Незакрытая скобка: хвост оставляем как есть.
            out.push_str(&rest[open..]);
            return out;
        };
        if !is_noise_group(&after[..close]) {
            out.push_str(&rest[open..=open + close + 1]);
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out
}

/// Совпадает ли содержимое скобок с шумовой фразой по целым словам.
fn is_noise_group(inner: &str) -> bool {
    let words: Vec<String> = inner
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect();
    let padded = format!(" {} ", words.join(" "));
    NOISE_PHRASES.iter().any(|p| padded.contains(&format!(" {p} ")))
}

/// Делит по первому « - », « – » или « — » (любой из них). Пустые части не отбрасывает.
fn split_dash(s: &str) -> Option<(&str, &str)> {
    [" - ", " – ", " — "]
        .iter()
        .filter_map(|sep| s.find(sep).map(|at| (at, sep.len())))
        .min_by_key(|(at, _)| *at)
        .map(|(at, len)| (s[..at].trim(), s[at + len..].trim()))
}

/// Отрезает « feat.»/« ft.»/« featuring » и всё после них (исполнитель-гость не нужен), затем
/// убирает обрамление и лишние пробелы.
fn clean_piece(s: &str) -> String {
    let lower = s.to_ascii_lowercase();
    let cut = [" feat.", " feat ", " ft.", " ft ", " featuring ", " w/ "]
        .iter()
        .filter_map(|p| lower.find(p))
        .min()
        .unwrap_or(s.len());
    let head = s[..cut].split_whitespace().collect::<Vec<_>>().join(" ");
    trim_edges(&head).to_owned()
}

/// Срезает пробелы, кавычки и символы-пиктограммы (эмодзи, ♪, ★) по краям. Буквы любого
/// алфавита, цифры и ASCII-знаки препинания остаются.
fn trim_edges(s: &str) -> &str {
    const QUOTES: &[char] = &['"', '\'', '`', '“', '”', '„', '«', '»', '‘', '’'];
    s.trim_matches(|c: char| {
        c.is_whitespace() || QUOTES.contains(&c) || (!c.is_alphanumeric() && !c.is_ascii() && !matches!(c, '¡' | '¿'))
    })
}

/// Запрос текста песни.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LyricsQuery {
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration_ms: Option<u64>,
}

/// Текст песни в виде, пригодном для кеша и таблицы `lyrics`.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LyricsSummary {
    pub plain: Option<String>,
    /// Сырой LRC.
    pub synced: Option<String>,
    pub instrumental: bool,
    /// Источник, если это не LRCLIB (`SOURCE_GENIUS`, `SOURCE_NETEASE`, `SOURCE_LYRICS_OVH`); `None` значит LRCLIB.
    #[serde(default)]
    pub source: Option<String>,
}

/// Ответ одного источника текста вместе с записью, которую он вернул. По ней проверяется
/// совпадение с запросом (название, исполнитель, длительность). Кешируется целиком.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LyricsCandidate {
    pub title: String,
    pub artist: String,
    pub duration_ms: Option<u64>,
    pub summary: LyricsSummary,
}

impl LyricsCandidate {
    /// Кандидат без собственных метаданных: источник отвечает ровно на запрос.
    fn of_query(q: &LyricsQuery, summary: LyricsSummary) -> Self {
        Self { title: q.title.clone(), artist: q.artist.clone(), duration_ms: None, summary }
    }
}

/// Сетевые примитивы обогащения. Методы берут `&self`: один источник делится между потоками
/// (параллельный опрос источников текста). Состояние — только клиенты и общие лимиты запросов.
pub trait MetadataSource: Send + Sync {
    /// LRCLIB: только текст. Боевая реализация отдаёт и запись (см. [`MetadataSource::lyrics_lrclib`]).
    fn lyrics(&self, q: &LyricsQuery) -> anyhow::Result<Option<LyricsSummary>>;
    /// LRCLIB с записью (название, исполнитель, длительность) для проверки совпадения.
    /// По умолчанию: текст из [`MetadataSource::lyrics`], совпадение считается по самому запросу.
    fn lyrics_lrclib(&self, q: &LyricsQuery) -> anyhow::Result<Option<LyricsCandidate>> {
        Ok(self.lyrics(q)?.map(|summary| LyricsCandidate::of_query(q, summary)))
    }
    /// NetEase Cloud Music: поиск песни, выбор лучшего совпадения и текст. По умолчанию — пусто.
    fn lyrics_netease(&self, _q: &LyricsQuery) -> anyhow::Result<Option<LyricsCandidate>> {
        Ok(None)
    }
    /// lyrics.ovh: текст по исполнителю и названию. По умолчанию — пусто.
    fn lyrics_ovh(&self, _q: &LyricsQuery) -> anyhow::Result<Option<LyricsCandidate>> {
        Ok(None)
    }
    fn mb_search(&self, title: &str, artist: &str, duration_ms: Option<u64>) -> anyhow::Result<Vec<MbRecording>>;
    fn caa_front(&self, release_mbid: &str) -> anyhow::Result<Option<Vec<u8>>>;
    fn dz_by_isrc(&self, isrc: &str) -> anyhow::Result<Option<DzTrack>>;
    fn dz_search(&self, title: &str, artist: &str) -> anyhow::Result<Vec<DzTrack>>;
    fn itunes_search(&self, title: &str, artist: &str) -> anyhow::Result<Vec<ItTrack>>;
    /// Поиск песни в Genius (до 5 результатов).
    fn genius_search(&self, title: &str, artist: &str) -> anyhow::Result<Vec<GeniusSong>>;
    /// Текст песни со страницы Genius (обычный, без таймкодов).
    fn genius_lyrics(&self, url: &str) -> anyhow::Result<Option<String>>;
    /// Скачивает изображение по URL из ответа сервиса.
    fn download(&self, url: &str) -> anyhow::Result<Option<Vec<u8>>>;
    /// Адрес обложки по ссылке на страницу трека (oEmbed SoundCloud/YouTube).
    fn page_thumbnail(&self, _page_url: &str) -> anyhow::Result<Option<String>> {
        Ok(None)
    }
}

/// Боевая реализация поверх клиентов крейта `metadata` (с общими лимитами запросов).
pub struct HttpSource {
    http: Http,
    mb: MusicBrainz,
    caa: CoverArtArchive,
    dz: Deezer,
    it: Itunes,
    lr: Lrclib,
    ge: Genius,
    ne: Netease,
    ovh: LyricsOvh,
}

impl HttpSource {
    pub fn new() -> Self {
        let http = Http::new();
        Self {
            mb: MusicBrainz::new(http.clone()),
            caa: CoverArtArchive::new(http.clone()),
            dz: Deezer::new(http.clone()),
            it: Itunes::new(http.clone()),
            lr: Lrclib::new(http.clone()),
            ge: Genius::new(http.clone()),
            ne: Netease::new(http.clone()),
            ovh: LyricsOvh::new(http.clone()),
            http,
        }
    }
}

impl Default for HttpSource {
    fn default() -> Self {
        Self::new()
    }
}

impl MetadataSource for HttpSource {
    fn lyrics(&self, q: &LyricsQuery) -> anyhow::Result<Option<LyricsSummary>> {
        Ok(self.lyrics_lrclib(q)?.map(|c| c.summary))
    }
    fn lyrics_lrclib(&self, q: &LyricsQuery) -> anyhow::Result<Option<LyricsCandidate>> {
        let hit = self.lr.hit(&q.title, &q.artist, q.album.as_deref(), q.duration_ms)?;
        Ok(hit.and_then(|h| {
            let text = h.lyrics?;
            Some(LyricsCandidate {
                title: h.track_name,
                artist: h.artist_name,
                duration_ms: h.duration_ms,
                summary: LyricsSummary { plain: text.plain, synced: text.synced, instrumental: text.instrumental, source: None },
            })
        }))
    }
    fn lyrics_netease(&self, q: &LyricsQuery) -> anyhow::Result<Option<LyricsCandidate>> {
        let songs = self.ne.search_songs(&q.title, &q.artist)?;
        let Some(song) = pick_netease(&songs, q) else {
            return Ok(None);
        };
        let Some(lyric) = self.ne.lyric(song.id)? else {
            return Ok(None);
        };
        Ok(Some(LyricsCandidate {
            title: song.name.clone(),
            artist: song.artist.clone(),
            duration_ms: song.duration_ms,
            summary: LyricsSummary {
                plain: lyric.plain,
                synced: lyric.synced,
                instrumental: lyric.instrumental,
                source: Some(SOURCE_NETEASE.to_owned()),
            },
        }))
    }
    fn lyrics_ovh(&self, q: &LyricsQuery) -> anyhow::Result<Option<LyricsCandidate>> {
        // Сервис не отдаёт метаданных: кандидат совпадает с запросом (сверять не с чем).
        Ok(self.ovh.lyrics(&q.title, &q.artist)?.map(|plain| LyricsCandidate {
            title: q.title.clone(),
            artist: q.artist.clone(),
            duration_ms: None,
            summary: LyricsSummary { plain: Some(plain), synced: None, instrumental: false, source: Some(SOURCE_LYRICS_OVH.to_owned()) },
        }))
    }
    fn mb_search(&self, title: &str, artist: &str, duration_ms: Option<u64>) -> anyhow::Result<Vec<MbRecording>> {
        Ok(self.mb.search_recordings(title, artist, duration_ms)?)
    }
    fn caa_front(&self, release_mbid: &str) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(self.caa.front_cover(release_mbid, 500)?)
    }
    fn dz_by_isrc(&self, isrc: &str) -> anyhow::Result<Option<DzTrack>> {
        Ok(self.dz.track_by_isrc(isrc)?)
    }
    fn dz_search(&self, title: &str, artist: &str) -> anyhow::Result<Vec<DzTrack>> {
        Ok(self.dz.search_track(title, artist)?)
    }
    fn itunes_search(&self, title: &str, artist: &str) -> anyhow::Result<Vec<ItTrack>> {
        Ok(self.it.search_song(title, artist)?)
    }
    fn genius_search(&self, title: &str, artist: &str) -> anyhow::Result<Vec<GeniusSong>> {
        Ok(self.ge.search_song(title, artist)?)
    }
    fn genius_lyrics(&self, url: &str) -> anyhow::Result<Option<String>> {
        Ok(self.ge.lyrics(url)?)
    }
    fn download(&self, url: &str) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(self.http.get_image(url)?)
    }
    fn page_thumbnail(&self, page_url: &str) -> anyhow::Result<Option<String>> {
        Ok(metadata::oembed::thumbnail(&self.http, page_url)?)
    }
}

// ----------------------------------------------------------------------------
// Ключи кеша
// ----------------------------------------------------------------------------

fn mb_key(q: &TrackQuery) -> String {
    let dur = q.duration_ms.map_or_else(|| "-".to_owned(), |d| d.to_string());
    format!("search|{}|{}|{dur}", normalize(&q.title), normalize(&q.artist))
}

fn dz_isrc_key(isrc: &str) -> String {
    format!("isrc|{}", isrc.to_ascii_uppercase())
}

fn dz_search_key(q: &TrackQuery) -> String {
    format!("search|{}|{}", normalize(&q.title), normalize(&q.artist))
}

fn itunes_key(q: &TrackQuery) -> String {
    format!("search|{}", normalize(&format!("{} {}", q.artist, q.title)))
}

fn lyrics_key(q: &LyricsQuery) -> String {
    let secs = q.duration_ms.map_or_else(|| "-".to_owned(), |ms| ((ms + 500) / 1000).to_string());
    format!(
        "words|{}|{}|{}|{secs}",
        normalize(&q.title),
        normalize(&q.artist),
        q.album.as_deref().map(normalize).unwrap_or_default()
    )
}

/// Поиск Genius по названию и исполнителю (общий для обложки и текста).
fn genius_search_key(title: &str, artist: &str) -> String {
    format!("search|{}|{}", normalize(title), normalize(artist))
}

/// Текст песни Genius по названию и исполнителю (адрес страницы берётся из поиска).
fn genius_lyrics_key(q: &LyricsQuery) -> String {
    format!("lyrics|{}|{}", normalize(&q.title), normalize(&q.artist))
}

/// Ответ NetEase (поиск, выбор песни и текст) по названию, исполнителю и длительности.
fn netease_key(q: &LyricsQuery) -> String {
    let secs = q.duration_ms.map_or_else(|| "-".to_owned(), |ms| ((ms + 500) / 1000).to_string());
    format!("words|{}|{}|{secs}", normalize(&q.title), normalize(&q.artist))
}

/// Ответ lyrics.ovh по названию и исполнителю.
fn ovh_key(q: &LyricsQuery) -> String {
    format!("lyrics|{}|{}", normalize(&q.title), normalize(&q.artist))
}

/// Ключи, которые актор должен прочитать из кеша перед запуском конвейера обложки.
pub fn cover_cache_keys(q: &TrackQuery) -> Vec<(&'static str, String)> {
    let mut keys = vec![
        (SVC_MUSICBRAINZ, mb_key(q)),
        (SVC_DEEZER, dz_search_key(q)),
        (SVC_ITUNES, itunes_key(q)),
        (SVC_GENIUS, genius_search_key(&q.title, &q.artist)),
    ];
    if let Some(isrc) = q.isrc.as_deref().filter(|s| !s.is_empty()) {
        keys.push((SVC_DEEZER, dz_isrc_key(isrc)));
    }
    keys
}

/// Ключ ответа Cover Art Archive по релизу (передняя обложка 500 px).
fn caa_key(release_mbid: &str) -> String {
    format!("front500|{}", release_mbid.to_ascii_lowercase())
}

/// Ключи Cover Art Archive для релизов из уже закешированных ответов MusicBrainz в снимке.
/// Релиз становится известен только по ответу MusicBrainz, поэтому актор читает эти ключи
/// вторым проходом, после [`cover_cache_keys`].
pub fn caa_cache_keys(snapshot: &Snapshot) -> Vec<(&'static str, String)> {
    let mut keys: Vec<(&'static str, String)> = Vec::new();
    for ((service, _), body) in snapshot {
        if service != SVC_MUSICBRAINZ {
            continue;
        }
        let Ok(recs) = serde_json::from_str::<Vec<MbRecording>>(body) else { continue };
        for release in recs.iter().filter_map(|r| r.releases.first()) {
            let key = (SVC_CAA, caa_key(&release.id));
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
    }
    keys
}

/// Ключ кеша текста песни (LRCLIB).
pub fn lyrics_cache_key(q: &LyricsQuery) -> (&'static str, String) {
    (SVC_LRCLIB, lyrics_key(q))
}

/// Все ключи кеша, которые нужны конвейеру текста: LRCLIB, Genius (поиск и текст), NetEase, lyrics.ovh.
pub fn lyrics_cache_keys(q: &LyricsQuery) -> Vec<(&'static str, String)> {
    vec![
        (SVC_LRCLIB, lyrics_key(q)),
        (SVC_GENIUS, genius_search_key(&q.title, &q.artist)),
        (SVC_GENIUS, genius_lyrics_key(q)),
        (SVC_NETEASE, netease_key(q)),
        (SVC_LYRICS_OVH, ovh_key(q)),
    ]
}

// ----------------------------------------------------------------------------
// Конвейеры
// ----------------------------------------------------------------------------

/// Контекст одного задания: снимок кеша, память о релизах/URL обложек и накопленные записи для кеша.
struct Ctx<'a> {
    snapshot: &'a Snapshot,
    caa: &'a CaaMemo,
    urls: &'a UrlCoverMemo,
    puts: Vec<CachePut>,
}

/// Закешированный ответ Cover Art Archive: обложка уже лежит в `CoverStore` под этим ключом.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CaaHit {
    cover_key: String,
    accent_rgb: u32,
}

/// Сколько релизов помнит обработчик между заданиями; при переполнении память очищается.
const CAA_MEMO_LIMIT: usize = 4096;

/// Ответы Cover Art Archive по релизам за время работы обработчика. Треки одного альбома
/// обогащаются подряд, а их задания получают снимок кеша ещё до первого ответа, поэтому без
/// этой памяти одна и та же обложка скачивалась бы для каждого трека.
/// Общая для всех потоков обогащения; запрос в сеть за обложкой идёт под `fetching`, чтобы два
/// потока не скачивали обложку одного релиза одновременно.
#[derive(Default)]
pub struct CaaMemo {
    answers: Mutex<HashMap<String, Option<CaaHit>>>,
    fetching: Mutex<()>,
}

impl CaaMemo {
    fn get(&self, release_mbid: &str) -> Option<Option<CaaHit>> {
        self.answers.lock().unwrap_or_else(PoisonError::into_inner).get(&release_mbid.to_ascii_lowercase()).cloned()
    }

    fn put(&self, release_mbid: &str, answer: Option<CaaHit>) {
        let mut answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        if answers.len() >= CAA_MEMO_LIMIT {
            answers.clear();
        }
        answers.insert(release_mbid.to_ascii_lowercase(), answer);
    }
}

/// Сколько URL обложек помнит обработчик между заданиями; при переполнении память очищается.
const URL_COVER_LIMIT: usize = 256;

/// Ответы загрузки обложек по URL (Deezer, iTunes, Genius, oEmbed) за время работы обработчика.
/// Общая для всех потоков обогащения; загрузка идёт под `fetching`, чтобы два потока не
/// скачивали одну картинку одновременно.
#[derive(Default)]
struct UrlCoverMemo {
    answers: Mutex<HashMap<String, Option<CaaHit>>>,
    fetching: Mutex<()>,
}

impl UrlCoverMemo {
    fn get(&self, url: &str) -> Option<Option<CaaHit>> {
        self.answers.lock().unwrap_or_else(PoisonError::into_inner).get(url).cloned()
    }

    fn put(&self, url: &str, answer: Option<CaaHit>) {
        let mut answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        if answers.len() >= URL_COVER_LIMIT {
            answers.clear();
        }
        answers.insert(url.to_owned(), answer);
    }
}

/// Скачивает и сохраняет обложку по URL через память обработчика: повторный URL одного альбома
/// не скачивается и не хешируется заново. «Нет картинки» (`Ok(None)`) запоминается, ошибка сети
/// и не принятый файл — нет (как в [`caa_cover`]).
fn url_cover(
    src: &dyn MetadataSource,
    store: &CoverStore,
    urls: &UrlCoverMemo,
    step: &str,
    url: &str,
    source: &'static str,
) -> Option<StoredCover> {
    let from_memory = |hit: Option<Option<CaaHit>>| -> Option<Option<StoredCover>> {
        match hit {
            Some(None) => Some(None),
            Some(Some(hit)) if store.contains(&CoverKey(hit.cover_key.clone())) => {
                Some(Some(StoredCover { cover_key: hit.cover_key, accent_rgb: hit.accent_rgb, source }))
            }
            _ => None,
        }
    };
    if let Some(answer) = from_memory(urls.get(url)) {
        return answer;
    }
    // Другой поток мог как раз скачивать этот URL: ждём его и смотрим память снова.
    let _guard = urls.fetching.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(answer) = from_memory(urls.get(url)) {
        return answer;
    }
    let bytes = attempt(step, src.download(url))?;
    let had_bytes = bytes.is_some();
    let stored = store_image(store, bytes, source);
    let answer = match (had_bytes, &stored) {
        (false, _) => None,
        (true, Some(c)) => Some(CaaHit { cover_key: c.cover_key.clone(), accent_rgb: c.accent_rgb }),
        // Картинка пришла, но не принята (битая, слишком большая) — не запоминаем, как ошибку сети.
        (true, None) => return None,
    };
    urls.put(url, answer);
    stored
}

/// Передняя обложка релиза: память обработчика → снимок кеша → сеть.
/// Ответ сети (в том числе «нет обложки») запоминается и уходит в `puts`; ошибка сети — нет.
/// Закешированная обложка используется, только если её миниатюры ещё лежат на диске.
fn caa_cover(
    src: &dyn MetadataSource,
    store: &CoverStore,
    release_mbid: &str,
    ctx: &mut Ctx<'_>,
) -> Option<StoredCover> {
    let known = |ctx: &Ctx<'_>| {
        ctx.caa.get(release_mbid).or_else(|| {
            ctx.snapshot
                .get(&(SVC_CAA.to_owned(), caa_key(release_mbid)))
                .and_then(|body| serde_json::from_str::<Option<CaaHit>>(body).ok())
        })
    };
    let from_memory = |ctx: &Ctx<'_>, hit: Option<Option<CaaHit>>| -> Option<Option<StoredCover>> {
        match hit {
            Some(None) => Some(None),
            Some(Some(hit)) if store.contains(&CoverKey(hit.cover_key.clone())) => {
                ctx.caa.put(release_mbid, Some(hit.clone()));
                Some(Some(StoredCover { cover_key: hit.cover_key, accent_rgb: hit.accent_rgb, source: SOURCE_CAA }))
            }
            _ => None,
        }
    };
    if let Some(answer) = from_memory(ctx, known(ctx)) {
        return answer;
    }
    // Другой поток мог как раз скачивать этот релиз: ждём его и смотрим память снова.
    let _guard = ctx.caa.fetching.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(answer) = from_memory(ctx, ctx.caa.get(release_mbid)) {
        return answer;
    }
    let bytes = attempt("CoverArtArchive", src.caa_front(release_mbid))?;
    let had_bytes = bytes.is_some();
    let stored = store_image(store, bytes, SOURCE_CAA);
    let answer = match (had_bytes, &stored) {
        (false, _) => None,
        (true, Some(c)) => Some(CaaHit { cover_key: c.cover_key.clone(), accent_rgb: c.accent_rgb }),
        // Картинка пришла, но не принята (битая, слишком большая) — не запоминаем, как ошибку сети.
        (true, None) => return None,
    };
    ctx.caa.put(release_mbid, answer.clone());
    if let Ok(body) = serde_json::to_string(&answer) {
        ctx.puts.push(CachePut { service: SVC_CAA, key: caa_key(release_mbid), body });
    }
    stored
}

/// Кеш-обёртка: снимок → иначе сеть; результат сети (даже пустой) попадает в `puts`.
/// Ошибка сети не кешируется.
fn cached<T>(
    ctx: &mut Ctx<'_>,
    service: &'static str,
    key: String,
    fetch: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T>
where
    T: Serialize + DeserializeOwned,
{
    if let Some(body) = ctx.snapshot.get(&(service.to_owned(), key.clone()))
        && let Ok(value) = serde_json::from_str::<T>(body)
    {
        return Ok(value);
    }
    let value = fetch()?;
    ctx.puts.push(CachePut { service, key, body: serde_json::to_string(&value)? });
    Ok(value)
}

/// Ошибку одного шага логируем и идём дальше: сбой Deezer не должен мешать iTunes.
fn attempt<T>(step: &str, result: anyhow::Result<T>) -> Option<T> {
    match result {
        Ok(v) => Some(v),
        Err(e) => {
            log::warn!("обогащение ({step}): {e:#}");
            None
        }
    }
}

/// Лучший кандидат по `evaluate` (наибольший счёт).
fn best_match<'a, T>(
    items: &'a [T],
    q: &TrackQuery,
    to_candidate: impl Fn(&T) -> Candidate,
) -> Option<(&'a T, MatchResult)> {
    items
        .iter()
        .map(|it| (it, evaluate(q, &to_candidate(it))))
        .max_by(|a, b| a.1.score.partial_cmp(&b.1.score).unwrap_or(Ordering::Equal))
}

/// Обложка, принятая в хранилище миниатюр.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredCover {
    pub cover_key: String,
    pub accent_rgb: u32,
    pub source: &'static str,
}

/// Что именно нужно от конвейера: обложка и/или определение названия и исполнителя.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Want {
    pub cover: bool,
    pub identity: bool,
}

/// Название и исполнитель, которые источник подтвердил уверенным совпадением (вердикт Auto).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub title: String,
    pub artist: String,
    /// Имя источника для `metadata_origin` (`MusicBrainz`, `DeezerPublic`, `ITunesSearch`).
    pub source: &'static str,
}

fn identity(title: &str, artist: &str, source: &'static str) -> Option<Identity> {
    let (title, artist) = (title.trim(), artist.trim());
    (!title.is_empty() && !artist.is_empty()).then(|| Identity { title: title.to_owned(), artist: artist.to_owned(), source })
}

/// Результат конвейера обложки.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CoverFound {
    /// Обложка из сети (None — ни один источник не дал уверенного совпадения или картинки).
    pub cover: Option<StoredCover>,
    /// MBID записи MusicBrainz при уверенном совпадении.
    pub mb_recording_id: Option<String>,
    /// ISRC, полученный от источника при уверенном совпадении.
    pub isrc: Option<String>,
    /// Название и исполнитель из первого уверенного совпадения (только если запрошено `Want::identity`).
    pub identity: Option<Identity>,
    pub cache: Vec<CachePut>,
}

impl CoverFound {
    /// Дополняет результат по следующему варианту запроса: первые найденные значения сохраняются.
    fn absorb(&mut self, attempt: CoverFound) {
        if self.cover.is_none() {
            self.cover = attempt.cover;
        }
        if self.mb_recording_id.is_none() {
            self.mb_recording_id = attempt.mb_recording_id;
        }
        if self.isrc.is_none() {
            self.isrc = attempt.isrc;
        }
        if self.identity.is_none() {
            self.identity = attempt.identity;
        }
    }
}

fn store_image(store: &CoverStore, bytes: Option<Vec<u8>>, source: &'static str) -> Option<StoredCover> {
    let bytes = bytes?;
    match store.store(&bytes) {
        Ok((key, accent)) => Some(StoredCover { cover_key: key.0, accent_rgb: accent, source }),
        Err(e) => {
            log::warn!("обложка из {source} не принята: {e:#}");
            None
        }
    }
}

/// Стратегия: MusicBrainz → CAA; затем Deezer (ISRC или поиск) → cover_xl; затем iTunes → 600;
/// последним Genius (song_art_image_url, только при уверенном совпадении по счёту).
/// Берётся только совпадение с вердиктом `Auto`; сомнительное (0.65–0.85) не применяется.
pub fn find_cover(
    src: &dyn MetadataSource,
    store: &CoverStore,
    q: &TrackQuery,
    want: Want,
    snapshot: &Snapshot,
) -> CoverFound {
    find_cover_with(src, store, q, want, snapshot, &CaaMemo::default())
}

/// [`find_cover`] с памятью обработчика об ответах Cover Art Archive.
pub fn find_cover_with(
    src: &dyn MetadataSource,
    store: &CoverStore,
    q: &TrackQuery,
    want: Want,
    snapshot: &Snapshot,
    caa: &CaaMemo,
) -> CoverFound {
    let urls = UrlCoverMemo::default();
    find_cover_memos(src, store, q, want, snapshot, caa, &urls)
}

fn find_cover_memos(
    src: &dyn MetadataSource,
    store: &CoverStore,
    q: &TrackQuery,
    want: Want,
    snapshot: &Snapshot,
    caa: &CaaMemo,
    urls: &UrlCoverMemo,
) -> CoverFound {
    let mut ctx = Ctx { snapshot, caa, urls, puts: Vec::new() };
    let mut out = CoverFound::default();
    let cover = cover_steps(src, store, q, want, &mut ctx, &mut out);
    out.cover = cover;
    out.cache = ctx.puts;
    out
}

/// Определение названия и исполнителя имеет смысл только с известным исполнителем в запросе.
/// Дальше источников идём, пока не нужна обложка или пока не найдено определение.
fn cover_steps(
    src: &dyn MetadataSource,
    store: &CoverStore,
    q: &TrackQuery,
    want: Want,
    ctx: &mut Ctx<'_>,
    out: &mut CoverFound,
) -> Option<StoredCover> {
    let identify = want.identity && !q.artist.trim().is_empty();
    let done = |out: &CoverFound| !want.cover && (!identify || out.identity.is_some());

    // 1. MusicBrainz → релиз → Cover Art Archive (front 500).
    let mbs = attempt(
        "MusicBrainz",
        cached(ctx, SVC_MUSICBRAINZ, mb_key(q), || src.mb_search(&q.title, &q.artist, q.duration_ms)),
    )
    .unwrap_or_default();
    if let Some((rec, res)) = best_match(&mbs, q, |m| Candidate::from(m))
        && res.verdict == Verdict::Auto
    {
        out.mb_recording_id = Some(rec.id.clone());
        if identify && out.identity.is_none() {
            out.identity = identity(&rec.title, &rec.artist_credit, SOURCE_MUSICBRAINZ);
        }
        if want.cover
            && let Some(release) = rec.releases.first()
            && let Some(c) = caa_cover(src, store, &release.id, ctx) {
                return Some(c);
            }
    }
    if done(out) {
        return None;
    }

    // 2. Deezer: точный ISRC, иначе поиск; cover_xl → big → medium.
    let mut dz_pick: Option<DzTrack> = None;
    if let Some(isrc) = q.isrc.as_deref().filter(|s| !s.is_empty()) {
        let by_isrc = attempt(
            "Deezer ISRC",
            cached(ctx, SVC_DEEZER, dz_isrc_key(isrc), || src.dz_by_isrc(isrc)),
        )
        .flatten();
        if let Some(t) = by_isrc
            && evaluate(q, &Candidate::from(&t)).verdict == Verdict::Auto
        {
            dz_pick = Some(t);
        }
    }
    if dz_pick.is_none() {
        let list = attempt(
            "Deezer search",
            cached(ctx, SVC_DEEZER, dz_search_key(q), || src.dz_search(&q.title, &q.artist)),
        )
        .unwrap_or_default();
        dz_pick = best_match(&list, q, |t| Candidate::from(t))
            .filter(|(_, r)| r.verdict == Verdict::Auto)
            .map(|(t, _)| t.clone());
    }
    if let Some(t) = dz_pick {
        out.isrc = t.isrc.clone();
        if identify && out.identity.is_none() {
            out.identity = identity(&t.title, &t.artist, SOURCE_DEEZER);
        }
        if want.cover
            && let Some(url) = t.cover_xl.or(t.cover_big).or(t.cover_medium)
            && let Some(c) = url_cover(src, store, ctx.urls, "Deezer cover", &url, SOURCE_DEEZER)
        {
            return Some(c);
        }
    }
    if done(out) {
        return None;
    }

    // 3. iTunes: artwork 600. Совпадение берём только с вердиктом Auto (и для названия, и для обложки).
    let its = attempt(
        "iTunes",
        cached(ctx, SVC_ITUNES, itunes_key(q), || src.itunes_search(&q.title, &q.artist)),
    )
    .unwrap_or_default();
    if let Some((it, res)) = best_match(&its, q, |t| Candidate::from(t))
        && res.verdict == Verdict::Auto
    {
        if identify && out.identity.is_none() {
            out.identity = identity(&it.track_name, &it.artist_name, SOURCE_ITUNES);
        }
        if want.cover
            && let Some(url) = it.artwork_600()
            && let Some(c) = url_cover(src, store, ctx.urls, "iTunes artwork", &url, SOURCE_ITUNES)
        {
            return Some(c);
        }
    }

    // 4. Genius (крайний случай): картинка песни, только при уверенном по названию и исполнителю совпадении.
    if want.cover && !q.artist.trim().is_empty() {
        let hits = attempt(
            "Genius",
            cached(ctx, SVC_GENIUS, genius_search_key(&q.title, &q.artist), || src.genius_search(&q.title, &q.artist)),
        )
        .unwrap_or_default();
        if let Some(url) = pick_genius(&hits, &q.title, &q.artist).and_then(|s| s.song_art_image_url.clone())
            && let Some(c) = url_cover(src, store, ctx.urls, "Genius cover", &url, SOURCE_GENIUS)
        {
            return Some(c);
        }
    }
    None
}

/// Источники текста, которые опрашиваются параллельно. Порядок объявления — приоритет
/// (LRCLIB, Genius, NetEase, lyrics.ovh): `Ord` выведен по нему.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LyricsKind {
    Lrclib,
    Genius,
    NetEase,
    LyricsOvh,
}

const LYRICS_KINDS: [LyricsKind; 4] = [LyricsKind::Lrclib, LyricsKind::Genius, LyricsKind::NetEase, LyricsKind::LyricsOvh];

/// Ответ одного источника, уже без ошибки, с вариантом запроса, который он обслуживал.
#[derive(Debug)]
struct Found {
    kind: LyricsKind,
    query: LyricsQuery,
    cand: LyricsCandidate,
}

/// Ответ потока: источник, его вариант запроса, результат сети и записи для кеша.
struct Answer {
    kind: LyricsKind,
    query: LyricsQuery,
    result: Result<Option<LyricsCandidate>, String>,
    puts: Vec<CachePut>,
}

/// Одна стадия конвейера текста: кеш или сеть для источника `kind`.
fn fetch_lyrics(
    kind: LyricsKind,
    src: &dyn MetadataSource,
    q: &LyricsQuery,
    ctx: &mut Ctx<'_>,
) -> anyhow::Result<Option<LyricsCandidate>> {
    match kind {
        LyricsKind::Lrclib => cached(ctx, SVC_LRCLIB, lyrics_key(q), || src.lyrics_lrclib(q)),
        LyricsKind::Genius => genius_candidate(ctx, src, q),
        LyricsKind::NetEase => cached(ctx, SVC_NETEASE, netease_key(q), || src.lyrics_netease(q)),
        LyricsKind::LyricsOvh => cached(ctx, SVC_LYRICS_OVH, ovh_key(q), || src.lyrics_ovh(q)),
    }
}

/// Genius: поиск, уверенное совпадение по названию и исполнителю, затем текст со страницы песни.
fn genius_candidate(ctx: &mut Ctx<'_>, src: &dyn MetadataSource, q: &LyricsQuery) -> anyhow::Result<Option<LyricsCandidate>> {
    // Без исполнителя совпадение по названию не проверить: лучше не искать.
    if q.artist.trim().is_empty() {
        return Ok(None);
    }
    let hits = cached(ctx, SVC_GENIUS, genius_search_key(&q.title, &q.artist), || {
        src.genius_search(&q.title, &q.artist)
    })?;
    let Some(song) = pick_genius(&hits, &q.title, &q.artist) else {
        return Ok(None);
    };
    let Some(url) = song.url.clone() else {
        return Ok(None);
    };
    let text = cached(ctx, SVC_GENIUS, genius_lyrics_key(q), || src.genius_lyrics(&url))?;
    Ok(text.map(|plain| LyricsCandidate {
        title: song.title.clone().unwrap_or_default(),
        artist: song.artist.clone().unwrap_or_default(),
        duration_ms: None,
        summary: LyricsSummary { plain: Some(plain), synced: None, instrumental: false, source: Some(SOURCE_GENIUS.to_owned()) },
    }))
}

/// Счёт совпадения кандидата с запросом (название, исполнитель, длительность если известна).
fn lyrics_score(q: &LyricsQuery, title: &str, artist: &str, duration_ms: Option<u64>) -> f32 {
    let want = TrackQuery { title: q.title.clone(), artist: q.artist.clone(), duration_ms: q.duration_ms, isrc: None };
    let got = Candidate { title: title.to_owned(), artist: artist.to_owned(), duration_ms, isrc: None };
    match_score(&want, &got)
}

/// Порог счёта: без длительности источника — [`GENIUS_MIN_SCORE`] (0.75); с длительностью —
/// [`DOUBTFUL_THRESHOLD`] (0.65), потому что по длительности счёт уже подтверждён.
fn lyrics_threshold(duration_ms: Option<u64>) -> f32 {
    if duration_ms.is_some() { DOUBTFUL_THRESHOLD } else { GENIUS_MIN_SCORE }
}

fn lyrics_match_ok(q: &LyricsQuery, cand: &LyricsCandidate) -> bool {
    let score = lyrics_score(q, &cand.title, &cand.artist, cand.duration_ms);
    score >= lyrics_threshold(cand.duration_ms)
}

/// Лучшая песня NetEase по счёту (с учётом порога). Песни ниже порога не запрашиваем.
fn pick_netease<'a>(songs: &'a [NeSong], q: &LyricsQuery) -> Option<&'a NeSong> {
    songs
        .iter()
        .filter_map(|s| {
            let score = lyrics_score(q, &s.name, &s.artist, s.duration_ms);
            (score >= lyrics_threshold(s.duration_ms)).then_some((s, score))
        })
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(Ordering::Equal))
        .map(|(s, _)| s)
}

/// Насколько последняя строка текста со словами может быть дальше от конца трека, чем у лучшего построчного.
const WORDS_SLACK_MS: u64 = 5_000;

/// Выбор текста из ответов источников (чистая функция). Сначала отбрасываются слабые совпадения.
/// Затем: синхронизированный текст (LRCLIB, NetEase) выигрывает у обычного; среди синхронных
/// берётся ближайший по последней метке времени к длительности трека, при равенстве — приоритет
/// источника. Текст со словами по времени берётся вместо чуть более близкого построчного
/// (см. [`WORDS_SLACK_MS`]). Обычный текст: приоритет источника (LRCLIB, Genius, NetEase, lyrics.ovh), при
/// одном источнике — более длинный текст. Инструментал — только если текста нет ни у кого.
fn choose_lyrics(found: Vec<Found>) -> Option<LyricsSummary> {
    let ok: Vec<Found> = found.into_iter().filter(|f| lyrics_match_ok(&f.query, &f.cand)).collect();

    let mut synced: Vec<(u64, &Found)> = ok
        .iter()
        .filter_map(|f| {
            let text = f.cand.summary.synced.as_deref()?.trim();
            // Последняя строка со словами: пустая метка в самом конце есть не у всех источников.
            let last = parse_lrc(text).into_iter().rfind(|(_, t)| !t.is_empty())?.0;
            Some((last, f))
        })
        .collect();
    let away = |last: u64, f: &Found| f.query.duration_ms.or(f.cand.duration_ms).map_or(0, |t| last.abs_diff(t));
    synced.sort_by_key(|&(last, f)| (away(last, f), f.kind));
    let limit = synced.first().map_or(0, |&(last, f)| away(last, f) + WORDS_SLACK_MS);
    let by_words = synced.iter().find(|&&(last, f)| {
        away(last, f) <= limit && metadata::words::has_words(f.cand.summary.synced.as_deref().unwrap_or_default())
    });
    if let Some((_, f)) = by_words.or(synced.first()) {
        return Some(f.cand.summary.clone());
    }

    let plain = ok
        .iter()
        .filter(|f| f.cand.summary.plain.as_deref().is_some_and(|t| !t.trim().is_empty()))
        .min_by_key(|f| (f.kind, Reverse(f.cand.summary.plain.as_deref().map_or(0, str::len))));
    if let Some(f) = plain {
        return Some(f.cand.summary.clone());
    }

    ok.iter().filter(|f| f.cand.summary.instrumental).min_by_key(|f| f.kind).map(|f| f.cand.summary.clone())
}

/// Проверяет, можно ли разрешить пару `(q, kind)` без сети — по снимку кеша или локально.
/// Возвращает `None`, если нужен сетевой запрос (включая Genius, когда поиск есть, а текста нет).
fn cached_lyrics(kind: LyricsKind, q: &LyricsQuery, snapshot: &Snapshot) -> Option<Option<LyricsCandidate>> {
    fn get_json<T: DeserializeOwned>(snapshot: &Snapshot, service: &str, key: String) -> Option<T> {
        let body = snapshot.get(&(service.to_owned(), key))?;
        serde_json::from_str::<T>(body).ok()
    }
    match kind {
        LyricsKind::Lrclib => get_json(snapshot, SVC_LRCLIB, lyrics_key(q)),
        LyricsKind::NetEase => get_json(snapshot, SVC_NETEASE, netease_key(q)),
        LyricsKind::LyricsOvh => get_json(snapshot, SVC_LYRICS_OVH, ovh_key(q)),
        LyricsKind::Genius => {
            if q.artist.trim().is_empty() {
                return Some(None);
            }
            let hits: Vec<GeniusSong> = get_json(snapshot, SVC_GENIUS, genius_search_key(&q.title, &q.artist))?;
            let Some(song) = pick_genius(&hits, &q.title, &q.artist) else {
                return Some(None);
            };
            if song.url.is_none() {
                return Some(None);
            }
            let text: Option<String> = get_json(snapshot, SVC_GENIUS, genius_lyrics_key(q))?;
            Some(text.map(|plain| LyricsCandidate {
                title: song.title.clone().unwrap_or_default(),
                artist: song.artist.clone().unwrap_or_default(),
                duration_ms: None,
                summary: LyricsSummary { plain: Some(plain), synced: None, instrumental: false, source: Some(SOURCE_GENIUS.to_owned()) },
            }))
        }
    }
}

/// Параллельный опрос источников текста. Опрашиваются первые [`LYRICS_VARIANTS`] вариантов
/// запроса, каждый — по всем источникам [`LYRICS_KINDS`]. Попадания в кеш и локальные отсечения
/// проверяются до запуска потоков; потоки спавнятся только для промахов.
/// Ждём до `deadline`: ответы позже срока игнорируются (поток доработает, в кеш не попадёт).
/// Возвращает выбор (см. [`choose_lyrics`]) и записи для кеша.
///
/// Ошибка или таймаут источника без найденного текста даёт `Err`: тогда «текста нет» не
/// кешируется. Если текст найден, ошибки других источников не мешают.
fn run_lyrics(
    src: &Arc<dyn MetadataSource>,
    queries: &[LyricsQuery],
    snapshot: &Snapshot,
    deadline: Duration,
    only: Option<LyricsKind>,
) -> (Result<Option<LyricsSummary>, String>, Vec<CachePut>) {
    let variants: Vec<LyricsQuery> = queries.iter().take(LYRICS_VARIANTS).cloned().collect();
    if variants.is_empty() {
        return (Ok(None), Vec::new());
    }
    let mut found: Vec<Found> = Vec::new();
    let mut pending: Vec<(LyricsQuery, LyricsKind)> = Vec::new();
    for q in &variants {
        for kind in LYRICS_KINDS.into_iter().filter(|k| only.is_none_or(|o| o == *k)) {
            if let Some(hit) = cached_lyrics(kind, q, snapshot) {
                if let Some(cand) = hit {
                    found.push(Found { kind, query: q.clone(), cand });
                }
            } else {
                pending.push((q.clone(), kind));
            }
        }
    }
    if pending.is_empty() {
        return match choose_lyrics(found) {
            Some(summary) => (Ok(Some(summary)), Vec::new()),
            None => (Ok(None), Vec::new()),
        };
    }

    let snap = Arc::new(snapshot.clone());
    let (tx, rx) = mpsc::channel::<Answer>();
    let mut expected = 0usize;
    let mut errors: Vec<String> = Vec::new();

    for (q, kind) in pending {
        let (src, snap, tx) = (Arc::clone(src), Arc::clone(&snap), tx.clone());
        let spawned = thread::Builder::new().name(format!("lyrics-{kind:?}")).spawn(move || {
            let caa = CaaMemo::default();
            let urls = UrlCoverMemo::default();
            let mut ctx = Ctx { snapshot: &snap, caa: &caa, urls: &urls, puts: Vec::new() };
            let result = fetch_lyrics(kind, src.as_ref(), &q, &mut ctx).map_err(|e| format!("{e:#}"));
            // Получатель мог уйти по сроку: тогда ответ просто не нужен.
            let _ = tx.send(Answer { kind, query: q, result, puts: ctx.puts });
        });
        match spawned {
            Ok(_) => expected += 1,
            Err(e) => errors.push(format!("{kind:?}: {e}")),
        }
    }
    drop(tx);

    let until = Instant::now() + deadline;
    let mut cache: Vec<CachePut> = Vec::new();
    let mut received = 0usize;
    while received < expected {
        let left = until.saturating_duration_since(Instant::now());
        let Ok(answer) = rx.recv_timeout(left) else {
            break;
        };
        received += 1;
        cache.extend(answer.puts);
        match answer.result {
            Ok(Some(cand)) => found.push(Found { kind: answer.kind, query: answer.query, cand }),
            Ok(None) => {}
            Err(e) => errors.push(format!("{:?}: {e}", answer.kind)),
        }
    }
    if received < expected {
        errors.push(trf("{} источн. не ответили за {} с", &[&(expected - received), &deadline.as_secs()]));
    }

    match choose_lyrics(found) {
        Some(summary) => (Ok(Some(summary)), cache),
        None if errors.is_empty() => (Ok(None), cache),
        None => (Err(errors.join("; ")), cache),
    }
}

/// Лучшее попадание Genius с адресом и счётом не ниже [`GENIUS_MIN_SCORE`].
/// Длительности у Genius нет, поэтому счёт считаем по названию и исполнителю (`match_score`).
fn pick_genius<'a>(hits: &'a [GeniusSong], title: &str, artist: &str) -> Option<&'a GeniusSong> {
    let want = TrackQuery { title: title.to_owned(), artist: artist.to_owned(), ..Default::default() };
    hits.iter()
        .filter(|s| s.url.is_some())
        .map(|s| {
            let cand = Candidate {
                title: s.title.clone().unwrap_or_default(),
                artist: s.artist.clone().unwrap_or_default(),
                duration_ms: None,
                isrc: None,
            };
            (s, match_score(&want, &cand))
        })
        .filter(|(_, score)| *score >= GENIUS_MIN_SCORE)
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(Ordering::Equal))
        .map(|(s, _)| s)
}

// ----------------------------------------------------------------------------
// Очередь заданий и поток
// ----------------------------------------------------------------------------

#[derive(Debug)]
pub enum JobKind {
    /// `queries` — варианты запроса по порядку (см. `title_artist_variants`); берётся первый найденный.
    /// `only` — опрашивать один источник (ручной поиск «Искать в …»); None — все.
    /// `forced` — поиск запустил пользователь: найденное заменяет прежний текст, даже если оно проще.
    Lyrics { recording_id: RecordingId, queries: Vec<LyricsQuery>, snapshot: Snapshot, only: Option<LyricsKind>, forced: bool },
    /// `background` — номер фонового прохода (None для срочного задания). `want` — что искать.
    /// `page_url` — страница трека на SoundCloud/YouTube: если каталоги обложки не дали, берём
    /// обложку страницы (oEmbed) как временную.
    Cover {
        recording_id: RecordingId,
        queries: Vec<TrackQuery>,
        snapshot: Snapshot,
        background: Option<u64>,
        want: Want,
        page_url: Option<String>,
    },
}

#[derive(Debug)]
pub struct Job {
    pub epoch: u64,
    pub kind: JobKind,
}

#[derive(Debug)]
pub enum EnrichResult {
    Lyrics {
        epoch: u64,
        recording_id: RecordingId,
        outcome: Result<Option<LyricsSummary>, String>,
        cache: Vec<CachePut>,
        /// Поиск запустил пользователь («Обновить», «Искать в …»).
        forced: bool,
    },
    Cover {
        epoch: u64,
        recording_id: RecordingId,
        background: Option<u64>,
        found: CoverFound,
    },
}

#[derive(Default)]
struct Queues {
    urgent: VecDeque<Job>,
    /// Пакетное обновление (плейлист): после срочных, раньше фонового прохода; не очищается
    /// перезапуском фонового прохода.
    batch: VecDeque<Job>,
    background: VecDeque<Job>,
    closed: bool,
}

struct Shared {
    queues: Mutex<Queues>,
    ready: Condvar,
    epoch: AtomicU64,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queues> {
        self.queues.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Ручка выделенного потока обогащения. Ядро владеет ею; поток завершается после `Drop`
/// (текущий сетевой запрос доработает, новые задания не берутся).
pub struct Enricher {
    shared: Arc<Shared>,
}

impl Enricher {
    /// Запускает поток. `sink` получает результаты (обычно пересылает их актору ядра).
    pub fn start(
        source: Box<dyn MetadataSource>,
        covers_dir: PathBuf,
        sink: Box<dyn Fn(EnrichResult) + Send>,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            queues: Mutex::new(Queues::default()),
            ready: Condvar::new(),
            epoch: AtomicU64::new(0),
        });
        // Несколько потоков: пока один ждёт ответа сервиса, другие работают. Ограничители частоты
        // запросов живут в общем источнике, поэтому лимиты сервисов соблюдаются для всех вместе.
        let source: Arc<dyn MetadataSource> = Arc::from(source);
        let sink: Arc<dyn Fn(EnrichResult) + Send + Sync> = Arc::new(SinkCell(Mutex::new(sink)).into_fn());
        let caa = Arc::new(CaaMemo::default());
        let urls = Arc::new(UrlCoverMemo::default());
        for i in 0..ENRICH_WORKERS {
            let worker = shared.clone();
            let (source, sink, covers_dir, caa, urls) =
                (source.clone(), sink.clone(), covers_dir.clone(), caa.clone(), urls.clone());
            thread::Builder::new()
                .name(format!("metadata-enrich-{i}"))
                .spawn(move || worker_loop(&worker, source, covers_dir, sink, &caa, &urls))?;
        }
        Ok(Self { shared })
    }

    /// Ставит задание в очередь. Срочные задания идут раньше фоновых; новое срочное задание
    /// о тексте заменяет ещё не начатые задания о тексте (нужен только текущий трек).
    pub fn submit(&self, job: Job, urgent: bool) {
        let mut q = self.shared.lock();
        if q.closed {
            return;
        }
        if urgent {
            if matches!(job.kind, JobKind::Lyrics { .. }) {
                q.urgent.retain(|j| !matches!(j.kind, JobKind::Lyrics { .. }));
            }
            q.urgent.push_back(job);
        } else {
            q.background.push_back(job);
        }
        drop(q);
        self.shared.ready.notify_one();
    }

    /// Ставит задание пакетного обновления (см. [`Queues::batch`]).
    pub fn submit_batch(&self, job: Job) {
        let mut q = self.shared.lock();
        if q.closed {
            return;
        }
        q.batch.push_back(job);
        drop(q);
        self.shared.ready.notify_one();
    }

    /// Устанавливает эпоху: задания прежней эпохи не выполняются. Фоновая и пакетная очереди очищаются.
    pub fn set_epoch(&self, epoch: u64) {
        self.shared.epoch.store(epoch, AtomicOrdering::SeqCst);
        let mut q = self.shared.lock();
        q.background.clear();
        q.batch.clear();
    }

    /// Снимает все ещё не начатые фоновые задания.
    pub fn clear_background(&self) {
        self.shared.lock().background.clear();
    }
}

impl Drop for Enricher {
    fn drop(&mut self) {
        self.shared.lock().closed = true;
        self.shared.ready.notify_all();
    }
}

/// Обёртка, делающая `Fn + Send` приёмник разделяемым между потоками.
struct SinkCell(Mutex<Box<dyn Fn(EnrichResult) + Send>>);

impl SinkCell {
    fn into_fn(self) -> impl Fn(EnrichResult) + Send + Sync {
        move |r| (self.0.lock().unwrap_or_else(PoisonError::into_inner))(r)
    }
}

fn worker_loop(
    shared: &Shared,
    source: Arc<dyn MetadataSource>,
    covers_dir: PathBuf,
    sink: Arc<dyn Fn(EnrichResult) + Send + Sync>,
    caa: &CaaMemo,
    urls: &UrlCoverMemo,
) {
    let store = match CoverStore::new(&covers_dir) {
        Ok(s) => s,
        Err(e) => {
            log::error!("обогащение отключено: {e:#}");
            return;
        }
    };
    loop {
        let job = {
            let mut q = shared.lock();
            loop {
                if q.closed {
                    return;
                }
                if let Some(j) = q.urgent.pop_front() {
                    break j;
                }
                if let Some(j) = q.batch.pop_front() {
                    break j;
                }
                if let Some(j) = q.background.pop_front() {
                    break j;
                }
                q = shared.ready.wait(q).unwrap_or_else(PoisonError::into_inner);
            }
        };
        if job.epoch != shared.epoch.load(AtomicOrdering::SeqCst) {
            continue;
        }
        let result = run_job(&source, &store, caa, urls, job);
        sink(result);
    }
}

fn run_job(
    source: &Arc<dyn MetadataSource>,
    store: &CoverStore,
    caa: &CaaMemo,
    urls: &UrlCoverMemo,
    job: Job,
) -> EnrichResult {
    let epoch = job.epoch;
    match job.kind {
        JobKind::Lyrics { recording_id, queries, snapshot, only, forced } => {
            let (outcome, cache) = run_lyrics(source, &queries, &snapshot, LYRICS_DEADLINE, only);
            EnrichResult::Lyrics { epoch, recording_id, outcome, cache, forced }
        }
        JobKind::Cover { recording_id, queries, snapshot, background, want, page_url } => {
            let mut found = CoverFound::default();
            let mut cache = Vec::new();
            for query in &queries {
                let mut attempt = find_cover_memos(source.as_ref(), store, query, want, &snapshot, caa, urls);
                cache.append(&mut attempt.cache);
                found.absorb(attempt);
                if found.cover.is_some() || (!want.cover && found.identity.is_some()) {
                    break;
                }
            }
            if want.cover && found.cover.is_none() && let Some(page) = page_url.as_deref() {
                found.cover = page_cover(source.as_ref(), store, urls, page);
            }
            found.cache = cache;
            EnrichResult::Cover { epoch, recording_id, background, found }
        }
    }
}

/// Обложка со страницы трека (SoundCloud/YouTube, oEmbed). Сохраняется как обложка из выдачи
/// поиска: позже её заменит найденная в каталогах.
fn page_cover(src: &dyn MetadataSource, store: &CoverStore, urls: &UrlCoverMemo, page_url: &str) -> Option<StoredCover> {
    let url = attempt("oEmbed", src.page_thumbnail(page_url)).flatten()?;
    url_cover(src, store, urls, "обложка страницы", &url, storage::SEARCH_COVER_SOURCE)
}

/// Свежесть записи кеша: моложе 30 дней относительно `now_ms`.
pub fn is_fresh(fetched_at_ms: i64, now_ms: i64) -> bool {
    now_ms.saturating_sub(fetched_at_ms) < CACHE_TTL_MS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttl_is_thirty_days() {
        let now = 1_000_000_000_000i64;
        assert!(is_fresh(now - CACHE_TTL_MS + 1, now));
        assert!(!is_fresh(now - CACHE_TTL_MS, now));
    }

    #[test]
    fn cover_keys_cover_all_services() {
        assert_eq!(
            title_artist_variants("Just Your Doll - Snow Strippers", providers::local::UNKNOWN_ARTIST),
            vec![
                ("Snow Strippers".to_owned(), "Just Your Doll".to_owned()),
                ("Just Your Doll".to_owned(), "Snow Strippers".to_owned()),
            ]
        );
        assert_eq!(title_artist_variants("Song", "Band"), vec![("Song".to_owned(), "Band".to_owned())]);
        assert_eq!(title_artist_variants("Song", ""), vec![("Song".to_owned(), String::new())]);
        let q = TrackQuery { title: "Song".into(), artist: "Band".into(), duration_ms: Some(1000), isrc: Some("usabc".into()) };
        let keys = cover_cache_keys(&q);
        assert!(keys.iter().any(|(s, _)| *s == SVC_MUSICBRAINZ));
        assert!(keys.iter().any(|(s, k)| *s == SVC_DEEZER && k == "isrc|USABC"));
        assert!(keys.iter().any(|(s, _)| *s == SVC_ITUNES));
        assert!(keys.iter().any(|(s, _)| *s == SVC_GENIUS));
    }

    fn has(v: &[(String, String)], t: &str, a: &str) -> bool {
        v.iter().any(|(x, y)| x == t && y == a)
    }

    #[test]
    fn variants_clean_soundcloud_accounts_and_remakes() {
        let v = title_artist_variants("Star Shopping (slowed + reverb)", "lil_peep_official");
        assert_eq!(v[0], ("Star Shopping".to_owned(), "lil peep".to_owned()), "{v:?}");
        let v = title_artist_variants("Song w/ Friend [prod. by X]", "ArtistVEVO");
        assert_eq!(v[0], ("Song".to_owned(), "Artist".to_owned()), "{v:?}");
        let v = title_artist_variants("Song", "Band.Official");
        assert_eq!(v[0], ("Song".to_owned(), "Band".to_owned()), "{v:?}");
        // имя целиком из приписки не трогаем
        assert_eq!(title_artist_variants("Song", "Official")[0].1, "Official");
    }

    #[test]
    fn variants_clean_uploader_titles() {
        let v = title_artist_variants("Get Lucky [Original Version] - Daft Punk", "DJ KB");
        assert!(has(&v, "Get Lucky", "Daft Punk"), "{v:?}");
        assert!(v.len() <= MAX_VARIANTS);

        let v = title_artist_variants("Around The World (Official Music Video Remastered)", "Daft Punk");
        assert_eq!(v[0], ("Around The World".to_owned(), "Daft Punk".to_owned()));
        assert_eq!(v.len(), 1);

        let v = title_artist_variants("Instant Crush (Official Video) ft. Julian Casablancas", "Daft Punk");
        assert_eq!(v[0], ("Instant Crush".to_owned(), "Daft Punk".to_owned()));
        assert_eq!(v.len(), 1);
    }

    #[test]
    fn variants_strip_topic_pipe_quotes_and_emoji() {
        assert_eq!(
            title_artist_variants("Song | Official Channel", "Band - Topic"),
            vec![("Song".to_owned(), "Band".to_owned())]
        );
        assert_eq!(
            title_artist_variants("\"Song\" 🔥", "Band"),
            vec![("Song".to_owned(), "Band".to_owned())]
        );
        assert_eq!(
            title_artist_variants("Song (Lyric Video) [HD]", "Band"),
            vec![("Song".to_owned(), "Band".to_owned())]
        );
    }

    #[test]
    fn variants_keep_version_brackets() {
        // «Live» нужен для проверки версии, его нельзя вырезать.
        assert_eq!(
            title_artist_variants("Song (Live)", "Band"),
            vec![("Song (Live)".to_owned(), "Band".to_owned())]
        );
    }

    #[test]
    fn variants_split_unknown_artist_both_ways() {
        assert_eq!(
            title_artist_variants("Just Your Doll - Snow Strippers", providers::local::UNKNOWN_ARTIST),
            vec![
                ("Snow Strippers".to_owned(), "Just Your Doll".to_owned()),
                ("Just Your Doll".to_owned(), "Snow Strippers".to_owned()),
            ]
        );
    }

    #[test]
    fn variants_are_deduplicated_and_short() {
        let v = title_artist_variants("A - B (Official Video) | x - B", "A");
        assert!(v.len() <= MAX_VARIANTS);
        let mut seen = std::collections::HashSet::new();
        assert!(v.iter().all(|p| seen.insert(p.clone())), "{v:?}");
    }

    fn genius(title: &str, artist: &str, url: Option<&str>) -> GeniusSong {
        GeniusSong {
            title: Some(title.to_owned()),
            artist: Some(artist.to_owned()),
            url: url.map(str::to_owned),
            ..Default::default()
        }
    }

    #[test]
    fn genius_pick_accepts_exact_and_rejects_weak() {
        let hits = vec![
            genius("Random Song", "Other", Some("https://genius.com/r")),
            genius("Get Lucky", "Daft Punk", None),
            genius("Get Lucky", "Daft Punk", Some("https://genius.com/g")),
        ];
        let best = pick_genius(&hits, "Get Lucky", "Daft Punk").unwrap();
        assert_eq!(best.url.as_deref(), Some("https://genius.com/g"));

        // Live-версия у Genius не должна подменять студийную запись.
        let live = vec![genius("Get Lucky (Live)", "Daft Punk", Some("https://genius.com/l"))];
        assert!(pick_genius(&live, "Get Lucky", "Daft Punk").is_none());
        assert!(pick_genius(&hits, "Something Else", "Nobody").is_none());
    }

    /// Фейк для кеша Cover Art Archive: MusicBrainz находит запись с релизом, CAA отдаёт картинку
    /// (или «нет обложки») и считает обращения.
    struct CaaFake {
        image: Option<Vec<u8>>,
        caa_calls: std::sync::atomic::AtomicUsize,
    }

    impl MetadataSource for CaaFake {
        fn lyrics(&self, _: &LyricsQuery) -> anyhow::Result<Option<LyricsSummary>> {
            Ok(None)
        }
        fn mb_search(&self, title: &str, artist: &str, duration_ms: Option<u64>) -> anyhow::Result<Vec<MbRecording>> {
            Ok(vec![MbRecording {
                id: "rec".into(),
                title: title.into(),
                artist_credit: artist.into(),
                length_ms: duration_ms,
                isrcs: Vec::new(),
                releases: vec![metadata::musicbrainz::MbRelease {
                    id: "REL-1".into(),
                    title: "Album".into(),
                    date: None,
                    release_group_id: None,
                }],
                score: 100,
            }])
        }
        fn caa_front(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
            self.caa_calls.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(self.image.clone())
        }
        fn dz_by_isrc(&self, _: &str) -> anyhow::Result<Option<DzTrack>> {
            Ok(None)
        }
        fn dz_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<DzTrack>> {
            Ok(Vec::new())
        }
        fn itunes_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<ItTrack>> {
            Ok(Vec::new())
        }
        fn genius_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<GeniusSong>> {
            Ok(Vec::new())
        }
        fn genius_lyrics(&self, _: &str) -> anyhow::Result<Option<String>> {
            Ok(None)
        }
        fn download(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
            Ok(None)
        }
    }

    fn png_bytes() -> Vec<u8> {
        let img = image::RgbImage::from_pixel(40, 40, image::Rgb([200, 30, 30]));
        let mut buf = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .unwrap();
        buf
    }

    /// Ответы, записанные прошлым запуском, превращаются в снимок, как это делает актор.
    fn snapshot_from(puts: &[CachePut]) -> Snapshot {
        puts.iter().map(|p| ((p.service.to_owned(), p.key.clone()), p.body.clone())).collect()
    }

    #[test]
    fn caa_answer_is_cached_by_release() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CoverStore::new(tmp.path()).unwrap();
        let q = TrackQuery { title: "Song".into(), artist: "Band".into(), duration_ms: Some(200_000), isrc: None };
        let want = Want { cover: true, identity: false };
        let src = CaaFake { image: Some(png_bytes()), caa_calls: Default::default() };

        let first = find_cover(&src, &store, &q, want, &Snapshot::new());
        let cover = first.cover.clone().expect("обложка из CAA");
        assert_eq!(cover.source, SOURCE_CAA);
        assert!(first.cache.iter().any(|p| p.service == SVC_CAA && p.key == "front500|rel-1"));

        // Следующий запуск: ключ CAA выводится из закешированного ответа MusicBrainz.
        let snap = snapshot_from(&first.cache);
        assert_eq!(caa_cache_keys(&snap), vec![(SVC_CAA, "front500|rel-1".to_owned())]);
        let again = find_cover(&src, &store, &q, want, &snap);
        assert_eq!(again.cover.map(|c| c.cover_key), Some(cover.cover_key.clone()));
        assert_eq!(src.caa_calls.load(AtomicOrdering::SeqCst), 1, "второй раз — из кеша");

        // Миниатюры удалены с диска — закешированный ответ не годится, идём в сеть.
        std::fs::remove_dir_all(tmp.path().join(&cover.cover_key[..2])).unwrap();
        let fresh_store = CoverStore::new(tmp.path()).unwrap();
        let refetched = find_cover(&src, &fresh_store, &q, want, &snap);
        assert!(refetched.cover.is_some());
        assert_eq!(src.caa_calls.load(AtomicOrdering::SeqCst), 2);
    }

    #[test]
    fn caa_negative_answer_is_remembered() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CoverStore::new(tmp.path()).unwrap();
        let q = TrackQuery { title: "Song".into(), artist: "Band".into(), duration_ms: Some(200_000), isrc: None };
        let want = Want { cover: true, identity: false };
        let src = CaaFake { image: None, caa_calls: Default::default() };

        let memo = CaaMemo::default();
        let first = find_cover_with(&src, &store, &q, want, &Snapshot::new(), &memo);
        assert!(first.cover.is_none());
        // Тот же обработчик (другой трек альбома) — из памяти.
        find_cover_with(&src, &store, &q, want, &Snapshot::new(), &memo);
        // Новый запуск — из снимка.
        find_cover(&src, &store, &q, want, &snapshot_from(&first.cache));
        assert_eq!(src.caa_calls.load(AtomicOrdering::SeqCst), 1);
    }

    #[test]
    fn url_cover_is_cached_and_negatives_remembered() {
        struct UrlFake {
            image: Vec<u8>,
            calls: std::sync::atomic::AtomicUsize,
        }
        impl MetadataSource for UrlFake {
            fn lyrics(&self, _: &LyricsQuery) -> anyhow::Result<Option<LyricsSummary>> {
                Ok(None)
            }
            fn mb_search(&self, _: &str, _: &str, _: Option<u64>) -> anyhow::Result<Vec<MbRecording>> {
                Ok(Vec::new())
            }
            fn caa_front(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
                Ok(None)
            }
            fn dz_by_isrc(&self, _: &str) -> anyhow::Result<Option<DzTrack>> {
                Ok(None)
            }
            fn dz_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<DzTrack>> {
                Ok(Vec::new())
            }
            fn itunes_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<ItTrack>> {
                Ok(Vec::new())
            }
            fn genius_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<GeniusSong>> {
                Ok(Vec::new())
            }
            fn genius_lyrics(&self, _: &str) -> anyhow::Result<Option<String>> {
                Ok(None)
            }
            fn download(&self, url: &str) -> anyhow::Result<Option<Vec<u8>>> {
                self.calls.fetch_add(1, AtomicOrdering::SeqCst);
                match url {
                    "https://example.com/ok.png" => Ok(Some(self.image.clone())),
                    "https://example.com/none.png" => Ok(None),
                    _ => Err(anyhow::anyhow!("сеть недоступна")),
                }
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let store = CoverStore::new(tmp.path()).unwrap();
        let src = UrlFake { image: png_bytes(), calls: Default::default() };
        let urls = UrlCoverMemo::default();

        // Повторный запрос того же URL не вызывает повторную загрузку и сохраняет новый source.
        let first = url_cover(&src, &store, &urls, "test", "https://example.com/ok.png", SOURCE_DEEZER).unwrap();
        let second = url_cover(&src, &store, &urls, "test", "https://example.com/ok.png", SOURCE_ITUNES).unwrap();
        assert_eq!(second.cover_key, first.cover_key);
        assert_eq!(second.source, SOURCE_ITUNES);
        assert_eq!(src.calls.load(AtomicOrdering::SeqCst), 1);

        // Удалённые с диска миниатюры — заново скачиваем.
        std::fs::remove_dir_all(tmp.path().join(&first.cover_key[..2])).unwrap();
        let fresh_store = CoverStore::new(tmp.path()).unwrap();
        assert!(url_cover(&src, &fresh_store, &urls, "test", "https://example.com/ok.png", SOURCE_DEEZER).is_some());
        assert_eq!(src.calls.load(AtomicOrdering::SeqCst), 2);

        // «Нет картинки» (Ok(None)) запоминается.
        assert!(url_cover(&src, &fresh_store, &urls, "test", "https://example.com/none.png", SOURCE_GENIUS).is_none());
        assert!(url_cover(&src, &fresh_store, &urls, "test", "https://example.com/none.png", SOURCE_GENIUS).is_none());
        assert_eq!(src.calls.load(AtomicOrdering::SeqCst), 3);

        // Ошибка сети не запоминается.
        assert!(url_cover(&src, &fresh_store, &urls, "test", "https://example.com/err.png", SOURCE_GENIUS).is_none());
        assert!(url_cover(&src, &fresh_store, &urls, "test", "https://example.com/err.png", SOURCE_GENIUS).is_none());
        assert_eq!(src.calls.load(AtomicOrdering::SeqCst), 5);
    }

    /// Фейк для проверки порядка LRCLIB → Genius. Сетевые методы, которые тут не нужны, пустые.
    #[derive(Default)]
    struct GeniusFake {
        lrclib: Option<LyricsSummary>,
        songs: Vec<GeniusSong>,
        text: Option<String>,
    }

    impl MetadataSource for GeniusFake {
        fn lyrics(&self, _: &LyricsQuery) -> anyhow::Result<Option<LyricsSummary>> {
            Ok(self.lrclib.clone())
        }
        fn mb_search(&self, _: &str, _: &str, _: Option<u64>) -> anyhow::Result<Vec<MbRecording>> {
            Ok(Vec::new())
        }
        fn caa_front(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
            Ok(None)
        }
        fn dz_by_isrc(&self, _: &str) -> anyhow::Result<Option<DzTrack>> {
            Ok(None)
        }
        fn dz_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<DzTrack>> {
            Ok(Vec::new())
        }
        fn itunes_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<ItTrack>> {
            Ok(Vec::new())
        }
        fn genius_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<GeniusSong>> {
            Ok(self.songs.clone())
        }
        fn genius_lyrics(&self, _: &str) -> anyhow::Result<Option<String>> {
            Ok(self.text.clone())
        }
        fn download(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
            Ok(None)
        }
    }

    fn lyrics_q() -> LyricsQuery {
        LyricsQuery { title: "Get Lucky".into(), artist: "Daft Punk".into(), album: None, duration_ms: None }
    }

    /// Запускает конвейер текста с боевым сроком для фейка (ответы мгновенные).
    fn run(src: impl MetadataSource + 'static, queries: &[LyricsQuery]) -> (Result<Option<LyricsSummary>, String>, Vec<CachePut>) {
        let src: Arc<dyn MetadataSource> = Arc::new(src);
        run_lyrics(&src, queries, &Snapshot::new(), LYRICS_DEADLINE, None)
    }

    #[test]
    fn lyrics_fall_back_to_genius_after_lrclib_miss() {
        let src = GeniusFake {
            songs: vec![genius("Get Lucky", "Daft Punk", Some("https://genius.com/g"))],
            text: Some("Like the sun".into()),
            ..Default::default()
        };
        let (outcome, cache) = run(src, &[lyrics_q()]);
        let found = outcome.unwrap().expect("Genius должен дать текст");
        assert_eq!(found.plain.as_deref(), Some("Like the sun"));
        assert_eq!(found.source.as_deref(), Some(SOURCE_GENIUS));
        assert!(cache.iter().any(|p| p.service == SVC_GENIUS));
    }

    #[test]
    fn lrclib_plain_beats_genius_plain() {
        let src = GeniusFake {
            lrclib: Some(LyricsSummary { plain: Some("from lrclib".into()), ..Default::default() }),
            songs: vec![genius("Get Lucky", "Daft Punk", Some("https://genius.com/g"))],
            text: Some("Like the sun".into()),
        };
        let (outcome, _) = run(src, &[lyrics_q()]);
        let found = outcome.unwrap().unwrap();
        assert_eq!(found.plain.as_deref(), Some("from lrclib"));
        assert_eq!(found.source, None);
    }

    #[test]
    fn no_match_anywhere_is_negative_not_error() {
        let (outcome, _) = run(GeniusFake::default(), &[lyrics_q()]);
        assert_eq!(outcome, Ok(None));
    }

    #[test]
    fn only_one_source_when_asked() {
        // и LRCLIB, и Genius отвечают; ручной поиск «Искать в Genius» должен взять только Genius
        let src = GeniusFake {
            lrclib: Some(LyricsSummary { plain: Some("from lrclib".into()), ..Default::default() }),
            songs: vec![genius("Get Lucky", "Daft Punk", Some("https://genius.com/g"))],
            text: Some("from genius".into()),
        };
        let src: Arc<dyn MetadataSource> = Arc::new(src);
        let (outcome, cache) = run_lyrics(&src, &[lyrics_q()], &Snapshot::new(), LYRICS_DEADLINE, Some(LyricsKind::Genius));
        let found = outcome.unwrap().expect("Genius должен дать текст");
        assert_eq!(found.plain.as_deref(), Some("from genius"));
        assert!(cache.iter().all(|p| p.service != SVC_LRCLIB), "LRCLIB не должен опрашиваться");
    }

    #[test]
    fn lyrics_cache_hit_skips_source_calls() {
        struct CountingFake {
            calls: std::sync::atomic::AtomicUsize,
        }
        impl MetadataSource for CountingFake {
            fn lyrics(&self, _: &LyricsQuery) -> anyhow::Result<Option<LyricsSummary>> {
                self.calls.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(None)
            }
            fn mb_search(&self, _: &str, _: &str, _: Option<u64>) -> anyhow::Result<Vec<MbRecording>> {
                Ok(Vec::new())
            }
            fn caa_front(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
                Ok(None)
            }
            fn dz_by_isrc(&self, _: &str) -> anyhow::Result<Option<DzTrack>> {
                Ok(None)
            }
            fn dz_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<DzTrack>> {
                Ok(Vec::new())
            }
            fn itunes_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<ItTrack>> {
                Ok(Vec::new())
            }
            fn genius_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<GeniusSong>> {
                self.calls.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(Vec::new())
            }
            fn genius_lyrics(&self, _: &str) -> anyhow::Result<Option<String>> {
                self.calls.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(None)
            }
            fn download(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
                Ok(None)
            }
        }

        let q = lyrics_q();
        let cached = Some(cand("Get Lucky", "Daft Punk", None, plain_of("from cache")));
        let snap: Snapshot = [((SVC_LRCLIB.to_owned(), lyrics_key(&q)), serde_json::to_string(&cached).unwrap())]
            .into_iter()
            .collect();
        let fake = Arc::new(CountingFake { calls: Default::default() });
        let src: Arc<dyn MetadataSource> = fake.clone();
        let (outcome, puts) = run_lyrics(&src, &[q], &snap, LYRICS_DEADLINE, Some(LyricsKind::Lrclib));
        assert_eq!(outcome.unwrap().unwrap().plain.as_deref(), Some("from cache"));
        assert!(puts.is_empty());
        assert_eq!(fake.calls.load(AtomicOrdering::SeqCst), 0);
    }

    fn cand(title: &str, artist: &str, duration_ms: Option<u64>, summary: LyricsSummary) -> LyricsCandidate {
        LyricsCandidate { title: title.into(), artist: artist.into(), duration_ms, summary }
    }

    fn plain_of(text: &str) -> LyricsSummary {
        LyricsSummary { plain: Some(text.into()), ..Default::default() }
    }

    fn synced_of(lrc: &str) -> LyricsSummary {
        LyricsSummary { synced: Some(lrc.into()), ..Default::default() }
    }

    fn found(kind: LyricsKind, q: &LyricsQuery, c: LyricsCandidate) -> Found {
        Found { kind, query: q.clone(), cand: c }
    }

    /// Запрос «Get Lucky — Daft Punk», длительность 248 с.
    fn lucky() -> LyricsQuery {
        LyricsQuery { title: "Get Lucky".into(), artist: "Daft Punk".into(), album: None, duration_ms: Some(248_000) }
    }

    #[test]
    fn chooser_prefers_synced_over_plain() {
        let q = lucky();
        let out = choose_lyrics(vec![
            found(LyricsKind::Lrclib, &q, cand("Get Lucky", "Daft Punk", None, plain_of("plain words"))),
            found(
                LyricsKind::NetEase,
                &q,
                cand("Get Lucky", "Daft Punk", Some(248_000), synced_of("[00:10.00] a\n[04:05.00] b")),
            ),
        ])
        .expect("текст выбран");
        assert_eq!(out.synced.as_deref(), Some("[00:10.00] a\n[04:05.00] b"));
        assert!(out.plain.is_none());
    }

    #[test]
    fn chooser_rejects_weak_match() {
        let q = lucky();
        let weak = cand("Completely Other Song", "Nobody", None, plain_of("wrong words"));
        assert_eq!(choose_lyrics(vec![found(LyricsKind::Lrclib, &q, weak.clone())]), None);

        let good = cand("Get Lucky", "Daft Punk", None, plain_of("right words"));
        let out = choose_lyrics(vec![
            found(LyricsKind::Lrclib, &q, weak),
            found(LyricsKind::LyricsOvh, &q, good),
        ])
        .unwrap();
        assert_eq!(out.plain.as_deref(), Some("right words"));
    }

    #[test]
    fn chooser_uses_duration_to_break_synced_tie() {
        let q = lucky();
        // Последняя метка LRCLIB — 2:00, NetEase — 4:05: трек 4:08, значит берём NetEase.
        let out = choose_lyrics(vec![
            found(
                LyricsKind::Lrclib,
                &q,
                cand("Get Lucky", "Daft Punk", None, synced_of("[00:10.00] a\n[02:00.00] b")),
            ),
            found(
                LyricsKind::NetEase,
                &q,
                cand("Get Lucky", "Daft Punk", Some(248_000), synced_of("[00:10.00] a\n[04:05.00] b")),
            ),
        ])
        .unwrap();
        assert_eq!(out.synced.as_deref(), Some("[00:10.00] a\n[04:05.00] b"));
    }

    #[test]
    fn chooser_prefers_words_when_as_good() {
        let q = lucky();
        let lines = || found(LyricsKind::Lrclib, &q, cand("Get Lucky", "Daft Punk", Some(248_000), synced_of("[00:10.00] a\n[04:03.00] b\n[04:07.00]")));
        let words = |last: &str| {
            let lrc = format!("[00:10.00]<00:10.00>a <00:11.00>b\n[{last}]c");
            found(LyricsKind::NetEase, &q, cand("Get Lucky", "Daft Punk", Some(248_000), synced_of(&lrc)))
        };
        let near = choose_lyrics(vec![lines(), words("04:00.00")]).unwrap();
        assert!(near.synced.unwrap().contains('<'));
        // Слова от другой версии песни (текст кончается на минуту раньше) не берём.
        let far = choose_lyrics(vec![lines(), words("03:00.00")]).unwrap();
        assert!(!far.synced.unwrap().contains('<'));
    }

    #[test]
    fn chooser_gives_instrumental_only_without_text() {
        let q = lucky();
        let instrumental = LyricsSummary { instrumental: true, ..Default::default() };
        let with_text = choose_lyrics(vec![
            found(LyricsKind::Lrclib, &q, cand("Get Lucky", "Daft Punk", None, instrumental.clone())),
            found(LyricsKind::Genius, &q, cand("Get Lucky", "Daft Punk", None, plain_of("words"))),
        ])
        .unwrap();
        assert!(!with_text.instrumental);
        assert_eq!(with_text.plain.as_deref(), Some("words"));

        let only = choose_lyrics(vec![found(LyricsKind::Lrclib, &q, cand("Get Lucky", "Daft Punk", None, instrumental))])
            .unwrap();
        assert!(only.instrumental);
        assert!(only.plain.is_none() && only.synced.is_none());
    }

    #[test]
    fn plain_choice_follows_source_priority() {
        let q = lucky();
        let out = choose_lyrics(vec![
            found(LyricsKind::LyricsOvh, &q, cand("Get Lucky", "Daft Punk", None, plain_of("ovh"))),
            found(LyricsKind::NetEase, &q, cand("Get Lucky", "Daft Punk", Some(248_000), plain_of("netease"))),
            found(LyricsKind::Genius, &q, cand("Get Lucky", "Daft Punk", None, plain_of("genius"))),
        ])
        .unwrap();
        assert_eq!(out.plain.as_deref(), Some("genius"));
    }

    #[test]
    fn netease_pick_skips_weak_songs() {
        let q = lucky();
        let songs = vec![
            NeSong { id: 1, name: "Get Lucky (Live)".into(), artist: "Daft Punk".into(), duration_ms: Some(248_000) },
            NeSong { id: 2, name: "Get Lucky".into(), artist: "Daft Punk".into(), duration_ms: Some(248_500) },
        ];
        assert_eq!(pick_netease(&songs, &q).map(|s| s.id), Some(2));
        assert!(pick_netease(&songs[..1], &q).is_none());
    }

    /// Фейк с задержками и заранее заданными ответами по каждому источнику.
    #[derive(Default)]
    struct DelayFake {
        lrclib: Option<(Duration, Option<LyricsCandidate>)>,
        netease: Option<(Duration, Option<LyricsCandidate>)>,
        ovh_fail: bool,
    }

    impl MetadataSource for DelayFake {
        fn lyrics(&self, _: &LyricsQuery) -> anyhow::Result<Option<LyricsSummary>> {
            Ok(None)
        }
        fn lyrics_lrclib(&self, _: &LyricsQuery) -> anyhow::Result<Option<LyricsCandidate>> {
            Ok(self.lrclib.clone().and_then(|(delay, c)| {
                std::thread::sleep(delay);
                c
            }))
        }
        fn lyrics_netease(&self, _: &LyricsQuery) -> anyhow::Result<Option<LyricsCandidate>> {
            Ok(self.netease.clone().and_then(|(delay, c)| {
                std::thread::sleep(delay);
                c
            }))
        }
        fn lyrics_ovh(&self, _: &LyricsQuery) -> anyhow::Result<Option<LyricsCandidate>> {
            if self.ovh_fail {
                return Err(anyhow::anyhow!("сеть недоступна"));
            }
            Ok(None)
        }
        fn mb_search(&self, _: &str, _: &str, _: Option<u64>) -> anyhow::Result<Vec<MbRecording>> {
            Ok(Vec::new())
        }
        fn caa_front(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
            Ok(None)
        }
        fn dz_by_isrc(&self, _: &str) -> anyhow::Result<Option<DzTrack>> {
            Ok(None)
        }
        fn dz_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<DzTrack>> {
            Ok(Vec::new())
        }
        fn itunes_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<ItTrack>> {
            Ok(Vec::new())
        }
        fn genius_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<GeniusSong>> {
            Ok(Vec::new())
        }
        fn genius_lyrics(&self, _: &str) -> anyhow::Result<Option<String>> {
            Ok(None)
        }
        fn download(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
            Ok(None)
        }
    }

    #[test]
    fn slow_source_is_ignored_after_deadline() {
        let fast = cand("Get Lucky", "Daft Punk", None, plain_of("fast words"));
        let slow = cand("Get Lucky", "Daft Punk", Some(248_000), synced_of("[04:05.00] late"));
        let src: Arc<dyn MetadataSource> = Arc::new(DelayFake {
            lrclib: Some((Duration::ZERO, Some(fast))),
            netease: Some((Duration::from_millis(800), Some(slow))),
            ovh_fail: false,
        });
        let started = Instant::now();
        let (outcome, _) = run_lyrics(&src, &[lucky()], &Snapshot::new(), Duration::from_millis(150), None);
        assert!(started.elapsed() < Duration::from_millis(700), "не дождались медленного источника");
        let found = outcome.unwrap().expect("быстрый LRCLIB должен победить");
        assert_eq!(found.plain.as_deref(), Some("fast words"));
        assert!(found.synced.is_none(), "опоздавший синхронный ответ не используется");
    }

    #[test]
    fn source_error_without_text_is_error_not_negative() {
        let src: Arc<dyn MetadataSource> = Arc::new(DelayFake { ovh_fail: true, ..Default::default() });
        let (outcome, _) = run_lyrics(&src, &[lucky()], &Snapshot::new(), LYRICS_DEADLINE, None);
        assert!(outcome.is_err(), "ошибка сети не должна стать «текста нет»");

        let ok_src = DelayFake { lrclib: Some((Duration::ZERO, None)), ..Default::default() };
        assert_eq!(run(ok_src, &[lucky()]).0, Ok(None));
    }

    /// Живой запрос: все источники текста параллельно для «Daft Punk — Get Lucky».
    /// Запуск: `cargo test -p phono-core -- --ignored lyrics_live_parallel --nocapture`.
    #[test]
    #[ignore = "живые запросы к LRCLIB, NetEase, Genius, lyrics.ovh"]
    fn lyrics_live_parallel() {
        let src: Arc<dyn MetadataSource> = Arc::new(HttpSource::new());
        let q = LyricsQuery { title: "Get Lucky".into(), artist: "Daft Punk".into(), album: None, duration_ms: Some(248_000) };
        let started = Instant::now();
        let (outcome, cache) = run_lyrics(&src, &[q], &Snapshot::new(), LYRICS_DEADLINE, None);
        let elapsed = started.elapsed();
        let mut answered: Vec<&str> = cache.iter().map(|p| p.service).collect();
        answered.sort_unstable();
        answered.dedup();
        println!("live: записанные ответы (сервисы) = {answered:?}, время = {elapsed:?}");
        let picked = outcome.expect("без ошибок").expect("текст выбран");
        println!(
            "live: выбран {} строк plain={} synced={} instrumental={}",
            picked.plain.as_deref().or(picked.synced.as_deref()).map_or(0, |t| t.lines().count()),
            picked.plain.is_some(),
            picked.synced.is_some(),
            picked.instrumental
        );
        println!("live: источник = {:?}", picked.source.as_deref().unwrap_or(SOURCE_LRCLIB));
    }
}
