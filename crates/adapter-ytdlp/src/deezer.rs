//! Сервис `deezer`: каталог (поиск, плейлисты и альбомы по ссылке) — публичный API api.deezer.com
//! без ключа; звук — с YouTube через yt-dlp (подбор по исполнителю, названию и длительности).
//!
//! Deezer сообщает об ошибках кодом 200 и объектом `error` в теле; код 800 — «нет данных».

use std::time::Duration;

use serde_json::{Value, json};

use crate::logic::{self, PLAYLIST_CAP};
use crate::rpc::{GENERAL, NOT_FOUND, RpcError, UNKNOWN_SERVICE};

const API: &str = "https://api.deezer.com";
const NO_DATA: i64 = 800;
/// Сколько записей Deezer отдаёт за одну страницу плейлиста или альбома.
const PAGE: usize = 100;
/// Текст ошибки `-32602` для ссылки, которую мы не разбираем.
pub const NOT_PLAYLIST: &str = "Ссылка не похожа на плейлист или альбом Deezer";
const HOSTS: [&str; 3] = ["deezer.com", "www.deezer.com", "m.deezer.com"];
/// Короткие ссылки «Поделиться» (открываются переадресацией на www.deezer.com).
const SHORT_HOSTS: [&str; 2] = ["link.deezer.com", "deezer.page.link"];

// ---------- сеть

pub(crate) fn agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_global(Some(Duration::from_secs(30)))
        .user_agent(concat!("ZeroDB-ytdlp/", env!("CARGO_PKG_VERSION")))
        .http_status_as_error(false)
        .build();
    ureq::Agent::new_with_config(config)
}

fn net_err(e: impl std::fmt::Display) -> RpcError {
    RpcError::new(GENERAL, format!("Deezer не ответил: {}", logic::clip(&e.to_string(), 300)))
}

/// GET к API → JSON. Ошибка Deezer `no data` → `NOT_FOUND`, остальные → общая ошибка.
fn get(path: &str, query: &[(&str, &str)]) -> Result<Value, RpcError> {
    let mut req = agent().get(format!("{API}{path}"));
    for (k, v) in query {
        req = req.query(*k, *v);
    }
    let mut resp = req.call().map_err(net_err)?;
    let status = resp.status().as_u16();
    if status == 404 {
        return Err(RpcError::new(NOT_FOUND, "Deezer: не найдено"));
    }
    if !(200..300).contains(&status) {
        return Err(RpcError::new(GENERAL, format!("Deezer ответил HTTP {status}")));
    }
    let body = resp.body_mut().read_to_string().map_err(net_err)?;
    let v: Value = serde_json::from_str(&body).map_err(|_| RpcError::new(GENERAL, "Deezer прислал непонятный ответ"))?;
    check_error(&v)?;
    Ok(v)
}

/// Конверт ошибки Deezer → ошибка протокола.
pub fn check_error(v: &Value) -> Result<(), RpcError> {
    let Some(err) = v.get("error").filter(|e| e.is_object()) else {
        return Ok(());
    };
    let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code == NO_DATA {
        return Err(RpcError::new(NOT_FOUND, "Deezer: не найдено"));
    }
    let msg = err.get("message").and_then(Value::as_str).unwrap_or("");
    let text = if code == 4 {
        "Deezer: слишком много запросов, попробуйте через несколько секунд".to_owned()
    } else {
        format!("Deezer: ошибка {code} {msg}").trim().to_owned()
    };
    Err(RpcError::new(GENERAL, text))
}

/// Короткая ссылка «Поделиться» → полная (по переадресации).
fn expand_short(url: &str) -> Result<String, RpcError> {
    use ureq::ResponseExt;
    let resp = agent().get(url).call().map_err(net_err)?;
    Ok(resp.get_uri().to_string())
}

// ---------- поиск и треки

/// `adapter.search`: до `limit` треков каталога Deezer.
pub fn search(query: &str, limit: i64) -> Result<Value, RpcError> {
    let limit = limit.to_string();
    let v = match get("/search/track", &[("q", query), ("limit", &limit)]) {
        Err(e) if e.code == NOT_FOUND => return Ok(json!({"tracks": []})),
        other => other?,
    };
    Ok(json!({"tracks": tracks_of(&v, None)}))
}

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}

/// Обложка: самая крупная из тех, что дал Deezer.
fn cover_of(album: &Value) -> Option<String> {
    ["cover_xl", "cover_big", "cover_medium", "cover"]
        .iter()
        .find_map(|k| str_of(album, k))
        .map(str::to_owned)
}

/// id трека Deezer: число или строка.
fn id_of(v: &Value) -> Option<String> {
    match v.get("id")? {
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

/// Трек Deezer → Track протокола. `album` — альбом-владелец, если у треков его нет (страница альбома).
pub fn to_track(t: &Value, album: Option<&Value>) -> Option<Value> {
    if t.get("type").and_then(Value::as_str).is_some_and(|ty| ty != "track") {
        return None;
    }
    let id = id_of(t)?;
    let title = str_of(t, "title")?.to_owned();
    let artist = t.get("artist").and_then(|a| str_of(a, "name")).unwrap_or("").to_owned();
    let alb = t.get("album").filter(|a| a.is_object()).or(album);
    let duration_ms = t.get("duration").and_then(Value::as_u64).filter(|d| *d > 0).map(|d| d * 1000);
    let page = str_of(t, "link")
        .map(str::to_owned)
        .unwrap_or_else(|| format!("https://www.deezer.com/track/{id}"));
    Some(json!({
        "id": id,
        "title": title,
        "artist": artist,
        "album": alb.and_then(|a| str_of(a, "title")),
        "duration_ms": duration_ms,
        "cover_url": alb.and_then(cover_of),
        "page_url": page,
        "downloadable": true,
    }))
}

/// Треки из `{"data":[...]}`.
fn tracks_of(v: &Value, album: Option<&Value>) -> Vec<Value> {
    v.get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| to_track(t, album))
        .collect()
}

/// Что нужно для подбора на YouTube.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackInfo {
    pub artist: String,
    pub title: String,
    /// Название без пометок версии (`title_short`), для поискового запроса.
    pub title_short: String,
    pub duration_s: f64,
}

pub fn track_info_from(v: &Value) -> Option<TrackInfo> {
    let title = str_of(v, "title")?.to_owned();
    Some(TrackInfo {
        artist: v.get("artist").and_then(|a| str_of(a, "name")).unwrap_or("").to_owned(),
        title_short: str_of(v, "title_short").map(str::to_owned).unwrap_or_else(|| title.clone()),
        title,
        duration_s: v.get("duration").and_then(Value::as_f64).unwrap_or(0.0),
    })
}

/// Сведения о треке по id (для `adapter.resolve`).
pub fn track_info(id: &str) -> Result<TrackInfo, RpcError> {
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return Err(RpcError::new(NOT_FOUND, "неверный id трека Deezer"));
    }
    track_info_from(&get(&format!("/track/{id}"), &[])?)
        .ok_or_else(|| RpcError::new(NOT_FOUND, "Deezer: у трека нет названия"))
}

// ---------- плейлисты и альбомы

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Collection {
    Playlist(String),
    Album(String),
}

fn digits(s: &str) -> Option<String> {
    (!s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.to_owned())
}

/// Ссылка → плейлист или альбом. `Ok(None)` — короткая ссылка, её нужно раскрыть.
/// `https://www.deezer.com/[ru/]playlist/123`, `…/album/456`; голое число — плейлист.
pub fn classify_ref(s: &str) -> Result<Option<Collection>, RpcError> {
    let bad = || RpcError::new(UNKNOWN_SERVICE, NOT_PLAYLIST);
    let s = s.trim();
    if let Some(id) = digits(s) {
        return Ok(Some(Collection::Playlist(id)));
    }
    let rest = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://")).unwrap_or(s);
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.to_ascii_lowercase();
    if SHORT_HOSTS.contains(&host.as_str()) && !path.is_empty() {
        return Ok(None);
    }
    if !HOSTS.contains(&host.as_str()) {
        return Err(bad());
    }
    let segs: Vec<&str> = path.split('/').filter(|x| !x.is_empty()).collect();
    // необязательный код языка: /ru/playlist/…
    let segs = match segs.as_slice() {
        [lang, rest @ ..] if lang.len() == 2 && lang.bytes().all(|b| b.is_ascii_alphabetic()) => rest,
        all => all,
    };
    match segs {
        ["playlist", id] => digits(id).map(|i| Some(Collection::Playlist(i))).ok_or_else(bad),
        ["album", id] => digits(id).map(|i| Some(Collection::Album(i))).ok_or_else(bad),
        _ => Err(bad()),
    }
}

/// `adapter.playlist`: плейлист или альбом Deezer → `{title, tracks}`.
pub fn playlist(id_or_url: &str) -> Result<Value, RpcError> {
    let coll = match classify_ref(id_or_url)? {
        Some(c) => c,
        None => {
            let trimmed = id_or_url.trim();
            let url = if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
                trimmed.to_owned()
            } else {
                format!("https://{trimmed}")
            };
            classify_ref(&expand_short(&url)?)?
                .ok_or_else(|| RpcError::new(UNKNOWN_SERVICE, NOT_PLAYLIST))?
        }
    };
    let (kind, id) = match &coll {
        Collection::Playlist(id) => ("playlist", id),
        Collection::Album(id) => ("album", id),
    };
    let head = get(&format!("/{kind}/{id}"), &[])?;
    let title = str_of(&head, "title").unwrap_or("Плейлист").to_owned();
    // у треков на странице альбома нет поля album: подставляем сам альбом
    let owner = matches!(coll, Collection::Album(_)).then_some(&head);
    let mut tracks = Vec::new();
    let mut index = 0usize;
    while tracks.len() < PLAYLIST_CAP {
        let (i, l) = (index.to_string(), PAGE.to_string());
        let page = get(&format!("/{kind}/{id}/tracks"), &[("index", &i), ("limit", &l)])?;
        let n = page.get("data").and_then(Value::as_array).map_or(0, Vec::len);
        tracks.extend(tracks_of(&page, owner));
        index += n;
        if n == 0 || page.get("next").and_then(Value::as_str).is_none() {
            break;
        }
    }
    tracks.truncate(PLAYLIST_CAP);
    Ok(json!({"title": title, "tracks": tracks}))
}

// ---------- подбор на YouTube

/// Пометки версий: кандидат с такой пометкой, которой нет у трека Deezer, — скорее всего не тот.
const VERSION_WORDS: [&str; 14] = [
    "live", "cover", "karaoke", "remix", "instrumental", "sped up", "slowed", "nightcore", "8d", "reverb",
    "acoustic", "минус", "кавер", "lyrics video",
];

fn norm(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn has_word(hay: &str, word: &str) -> bool {
    format!(" {hay} ").contains(&format!(" {word} "))
}

/// Допуск по длительности: 8 с плюс 3 %.
fn tolerance(duration_s: f64) -> f64 {
    8.0 + duration_s * 0.03
}

/// Запрос для поиска на YouTube.
pub fn youtube_query(t: &TrackInfo) -> String {
    if t.artist.is_empty() {
        t.title_short.clone()
    } else {
        format!("{} - {}", t.artist, t.title_short)
    }
}

/// Та же песня: название содержит искомое, исполнитель совпадает или входит в список исполнителей.
pub fn same_song(t: &TrackInfo, title: &str, artist: &str) -> bool {
    let (want_title, want_artist) = (norm(&t.title_short), norm(&t.artist));
    let (title, artist) = (norm(title), norm(artist));
    !want_title.is_empty()
        && !want_artist.is_empty()
        && !artist.is_empty()
        && has_word(&title, &want_title)
        && (has_word(&artist, &want_artist) || has_word(&want_artist, &artist))
}

/// Лучший кандидат из выдачи `ytsearch` (записи `--flat-playlist`): id видео или `None`.
pub fn pick_candidate(t: &TrackInfo, entries: &[Value]) -> Option<String> {
    let want_title = norm(&t.title);
    let want_short = norm(&t.title_short);
    let want_artist = norm(&t.artist);
    let mut best: Option<(f64, String)> = None;
    for e in entries {
        let Some(id) = str_of(e, "id") else { continue };
        if e.get("ie_key").and_then(Value::as_str).is_some_and(|k| k != "Youtube") {
            continue;
        }
        let title = norm(str_of(e, "title").unwrap_or(""));
        let channel_raw = str_of(e, "channel").or(str_of(e, "uploader")).unwrap_or("");
        let channel = norm(channel_raw);
        let mut score = 0.0;
        if t.duration_s > 0.0 {
            let Some(d) = e.get("duration").and_then(Value::as_f64) else { continue };
            let diff = (d - t.duration_s).abs();
            if diff > tolerance(t.duration_s) {
                continue;
            }
            score += diff;
        }
        if VERSION_WORDS.iter().any(|w| has_word(&title, w) && !has_word(&want_title, w)) {
            score += 30.0;
        }
        if channel_raw.ends_with(" - Topic") || (!want_artist.is_empty() && channel == want_artist) {
            score -= 6.0;
        }
        if !want_short.is_empty() && title.contains(&want_short) {
            score -= 3.0;
        } else {
            score += 4.0;
        }
        if best.as_ref().is_none_or(|(s, _)| score < *s) {
            best = Some((score, id.to_owned()));
        }
    }
    best.map(|(_, id)| id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(title: &str, short: &str, artist: &str, dur: f64) -> TrackInfo {
        TrackInfo { artist: artist.into(), title: title.into(), title_short: short.into(), duration_s: dur }
    }

    #[test]
    fn search_item_to_track() {
        let t = json!({"id": 3135556, "type": "track", "title": "Harder, Better, Faster, Stronger",
            "link": "https://www.deezer.com/track/3135556", "duration": 224,
            "artist": {"name": "Daft Punk"},
            "album": {"title": "Discovery", "cover_medium": "m.jpg", "cover_xl": "xl.jpg"}});
        let r = to_track(&t, None).unwrap();
        assert_eq!(r["id"], "3135556");
        assert_eq!(r["artist"], "Daft Punk");
        assert_eq!(r["album"], "Discovery");
        assert_eq!(r["duration_ms"], 224_000);
        assert_eq!(r["cover_url"], "xl.jpg");
        assert_eq!(r["downloadable"], true);
    }

    #[test]
    fn album_tracks_take_owner_album() {
        let owner = json!({"title": "Discovery", "cover_big": "b.jpg"});
        let page = json!({"data": [{"id": 1, "title": "One More Time", "duration": 320, "artist": {"name": "Daft Punk"}},
                                   {"id": 2, "title": ""}]});
        let tracks = tracks_of(&page, Some(&owner));
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0]["album"], "Discovery");
        assert_eq!(tracks[0]["cover_url"], "b.jpg");
        assert_eq!(tracks[0]["page_url"], "https://www.deezer.com/track/1");
    }

    #[test]
    fn error_envelopes() {
        assert_eq!(check_error(&json!({"error": {"code": 800, "message": "no data"}})).unwrap_err().code, NOT_FOUND);
        assert!(check_error(&json!({"error": {"code": 4, "message": "Quota limit exceeded"}}))
            .unwrap_err()
            .message
            .contains("слишком много"));
        assert!(check_error(&json!({"data": []})).is_ok());
    }

    #[test]
    fn classify_refs() {
        let pl = |s: &str| Collection::Playlist(s.into());
        assert_eq!(classify_ref("https://www.deezer.com/ru/playlist/908622995").unwrap(), Some(pl("908622995")));
        assert_eq!(classify_ref("deezer.com/playlist/1?utm=x").unwrap(), Some(pl("1")));
        assert_eq!(classify_ref("1234").unwrap(), Some(pl("1234")));
        assert_eq!(
            classify_ref("https://www.deezer.com/en/album/302127").unwrap(),
            Some(Collection::Album("302127".into()))
        );
        assert_eq!(classify_ref("https://link.deezer.com/s/30abc").unwrap(), None);
        for bad in ["", "https://www.deezer.com/track/1", "https://example.com/playlist/1", "https://www.deezer.com/playlist/x"] {
            assert_eq!(classify_ref(bad).unwrap_err().code, UNKNOWN_SERVICE, "{bad}");
        }
    }

    #[test]
    fn picks_matching_duration_and_skips_versions() {
        let t = info("Harder, Better, Faster, Stronger", "Harder, Better, Faster, Stronger", "Daft Punk", 224.0);
        let entries = vec![
            json!({"id": "live1", "title": "Daft Punk - Harder Better Faster Stronger (Live)", "channel": "x", "duration": 226.0}),
            json!({"id": "long", "title": "Daft Punk - Harder, Better, Faster, Stronger (Official Video)", "channel": "Daft Punk", "duration": 300.0}),
            json!({"id": "topic", "title": "Harder, Better, Faster, Stronger", "channel": "Daft Punk - Topic", "duration": 225.0}),
            json!({"id": "chan", "ie_key": "YoutubeTab", "title": "Daft Punk", "duration": 224.0}),
        ];
        assert_eq!(pick_candidate(&t, &entries).as_deref(), Some("topic"));
    }

    #[test]
    fn remix_wanted_is_not_penalised_and_nothing_fits_gives_none() {
        let t = info("Song (Remix)", "Song", "A", 200.0);
        let entries = vec![json!({"id": "r", "title": "A - Song (Remix)", "channel": "A", "duration": 201.0})];
        assert_eq!(pick_candidate(&t, &entries).as_deref(), Some("r"));
        let far = vec![json!({"id": "f", "title": "A - Song", "duration": 260.0})];
        assert_eq!(pick_candidate(&t, &far), None);
        // без длительности у трека Deezer — берём по названию
        let t0 = info("Song", "Song", "A", 0.0);
        assert_eq!(pick_candidate(&t0, &far).as_deref(), Some("f"));
    }

    #[test]
    fn query_and_info() {
        let v = json!({"title": "Song (Remastered 2011)", "title_short": "Song", "duration": 180, "artist": {"name": "A"}});
        let t = track_info_from(&v).unwrap();
        assert_eq!(youtube_query(&t), "A - Song");
        assert_eq!(t.duration_s, 180.0);
    }
}
