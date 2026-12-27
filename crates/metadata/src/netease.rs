//! NetEase Cloud Music (music.163.com). Без ключа. Лимит: 2 запроса в секунду (см. `http.rs`).
//!
//! - [`Netease::search_songs`] — поиск `s=<исполнитель название>`, до 5 песен.
//! - [`Netease::lyric`] — текст песни: синхронизированный LRC, если в нём есть метки времени,
//!   иначе обычный текст. Пометка «纯音乐» (инструментал) даёт `instrumental = true`.
//!
//! Сервис требует браузерный `Referer`, иначе отвечает пустотой.

use serde::Deserialize;

use crate::error::Result;
use crate::http::{Http, Service};
use crate::lrclib::parse_lrc;
use crate::words::{without_credits, yrc_to_lrc};

const SEARCH_URL: &str = "https://music.163.com/api/search/get";
const LYRIC_URL: &str = "https://music.163.com/api/song/lyric/v1";
const REFERER: &str = "https://music.163.com/";
const SEARCH_LIMIT: &str = "5";
/// Текст инструментальных треков: «纯音乐，请欣赏» («чистая музыка, наслаждайтесь»).
const INSTRUMENTAL_MARK: &str = "纯音乐";

/// Песня из результатов поиска.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeSong {
    pub id: u64,
    pub name: String,
    /// Имена исполнителей через «/».
    pub artist: String,
    pub duration_ms: Option<u64>,
}

/// Текст песни. Ровно одно из полей `synced`/`plain` заполнено, либо `instrumental`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeLyric {
    /// Сырой LRC с метками времени.
    pub synced: Option<String>,
    /// Обычный текст без меток времени.
    pub plain: Option<String>,
    pub instrumental: bool,
}

#[derive(Clone)]
pub struct Netease {
    http: Http,
}

impl Netease {
    pub fn new(http: Http) -> Self {
        Self { http }
    }

    /// Поиск по строке «исполнитель название». Пустой список — ничего не нашли.
    pub fn search_songs(&self, title: &str, artist: &str) -> Result<Vec<NeSong>> {
        let q = format!("{artist} {title}");
        let params = [("s", q.trim()), ("type", "1"), ("limit", SEARCH_LIMIT)];
        match self.http.get_text_referer(Service::NetEase, SEARCH_URL, &params, REFERER)? {
            Some(body) => parse_search(&body),
            None => Ok(Vec::new()),
        }
    }

    /// Текст песни по идентификатору. `Ok(None)`, если текста нет.
    pub fn lyric(&self, id: u64) -> Result<Option<NeLyric>> {
        let id = id.to_string();
        let params = [("id", id.as_str()), ("lv", "1"), ("tv", "-1"), ("yv", "1")];
        match self.http.get_text_referer(Service::NetEase, LYRIC_URL, &params, REFERER)? {
            Some(body) => parse_lyric(&body),
            None => Ok(None),
        }
    }
}

// ----------------------------------------------------------------------------
// Разбор JSON
// ----------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct SearchEnvelope {
    #[serde(default)]
    result: Option<SearchResult>,
}

#[derive(Deserialize, Default)]
struct SearchResult {
    #[serde(default)]
    songs: Vec<RawSong>,
}

#[derive(Deserialize)]
struct RawSong {
    id: u64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    artists: Vec<RawArtist>,
    #[serde(default)]
    duration: Option<u64>,
}

#[derive(Deserialize)]
struct RawArtist {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize, Default)]
struct LyricEnvelope {
    #[serde(default)]
    lrc: Option<LyricBody>,
    /// Текст с временем каждого слова; есть не у всех песен.
    #[serde(default)]
    yrc: Option<LyricBody>,
}

#[derive(Deserialize, Default)]
struct LyricBody {
    #[serde(default)]
    lyric: Option<String>,
}

/// Разбор `/api/search/get`: `result.songs[]`.
pub fn parse_search(json: &str) -> Result<Vec<NeSong>> {
    let env: SearchEnvelope = serde_json::from_str(json)?;
    Ok(env
        .result
        .unwrap_or_default()
        .songs
        .into_iter()
        .map(|s| NeSong {
            id: s.id,
            name: s.name,
            artist: s.artists.into_iter().map(|a| a.name).filter(|n| !n.is_empty()).collect::<Vec<_>>().join("/"),
            duration_ms: s.duration.filter(|d| *d > 0),
        })
        .collect())
}

/// Разбор `/api/song/lyric/v1`: `yrc.lyric` (слова по времени), иначе `lrc.lyric`. `None`, если текста нет совсем.
pub fn parse_lyric(json: &str) -> Result<Option<NeLyric>> {
    let env: LyricEnvelope = serde_json::from_str(json)?;
    if let Some(words) = env.yrc.and_then(|y| y.lyric).and_then(|y| yrc_to_lrc(&y)) {
        return Ok(Some(NeLyric { synced: Some(words), plain: None, instrumental: false }));
    }
    let text = env.lrc.and_then(|l| l.lyric).unwrap_or_default();
    let text = without_credits(&text);
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }

    let timed = parse_lrc(text);
    let has_time = !timed.is_empty();
    // Содержательные строки: текст без меток времени (или тексты строк LRC).
    let contents: Vec<String> = if has_time {
        timed.into_iter().map(|(_, t)| t).filter(|t| !t.is_empty()).collect()
    } else {
        text.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_owned).collect()
    };
    if contents.is_empty() {
        return Ok(None);
    }
    if contents.iter().all(|c| c.contains(INSTRUMENTAL_MARK)) {
        return Ok(Some(NeLyric { synced: None, plain: None, instrumental: true }));
    }
    Ok(Some(if has_time {
        NeLyric { synced: Some(text.to_owned()), plain: None, instrumental: false }
    } else {
        NeLyric { synced: None, plain: Some(text.to_owned()), instrumental: false }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEARCH_JSON: &str = r#"{
        "result": {"songCount": 2, "songs": [
            {"id": 186016, "name": "Get Lucky", "duration": 248426,
             "artists": [{"id": 1, "name": "Daft Punk"}, {"id": 2, "name": "Pharrell Williams"}],
             "album": {"name": "Random Access Memories"}},
            {"id": 9, "name": "Empty Artists", "artists": []}
        ]},
        "code": 200
    }"#;

    #[test]
    fn parses_search_songs() {
        let songs = parse_search(SEARCH_JSON).unwrap();
        assert_eq!(songs.len(), 2);
        assert_eq!(songs[0].id, 186016);
        assert_eq!(songs[0].name, "Get Lucky");
        assert_eq!(songs[0].artist, "Daft Punk/Pharrell Williams");
        assert_eq!(songs[0].duration_ms, Some(248_426));
        assert_eq!(songs[1].artist, "");
        assert_eq!(songs[1].duration_ms, None);
    }

    #[test]
    fn empty_search_gives_no_songs() {
        assert!(parse_search(r#"{"result": {"songs": []}, "code": 200}"#).unwrap().is_empty());
        assert!(parse_search(r#"{"code": 200}"#).unwrap().is_empty());
    }

    #[test]
    fn synced_lyric_is_kept_as_lrc() {
        let json = r#"{"lrc": {"version": 3, "lyric": "[00:00.00] Intro\n[00:12.34] Like the sun\n[01:05.5] End"},
                       "tlyric": {"lyric": ""}, "code": 200}"#;
        let l = parse_lyric(json).unwrap().unwrap();
        assert!(!l.instrumental);
        assert!(l.plain.is_none());
        assert!(l.synced.as_deref().unwrap().contains("[00:12.34]"));
    }

    #[test]
    fn words_are_preferred_to_lines() {
        let json = r#"{"lrc": {"lyric": "[00:12.34] Like the sun"},
                       "yrc": {"lyric": "[12340,900](12340,300,0)Like (12640,600,0)sun"}}"#;
        let l = parse_lyric(json).unwrap().unwrap();
        assert_eq!(l.synced.as_deref(), Some("[00:12.340]<00:12.340>Like <00:12.640>sun<00:13.240>\n"));
    }

    #[test]
    fn plain_lyric_without_time_tags() {
        let json = r#"{"lrc": {"lyric": "Like the sun\n\nHold on"}}"#;
        let l = parse_lyric(json).unwrap().unwrap();
        assert_eq!(l.plain.as_deref(), Some("Like the sun\n\nHold on"));
        assert!(l.synced.is_none());
    }

    #[test]
    fn instrumental_marker_is_flagged_without_text() {
        let timed = r#"{"lrc": {"lyric": "[00:00.000] 纯音乐，请欣赏"}, "code": 200}"#;
        let l = parse_lyric(timed).unwrap().unwrap();
        assert!(l.instrumental);
        assert!(l.synced.is_none() && l.plain.is_none());

        let plain = r#"{"lrc": {"lyric": "纯音乐，请欣赏"}}"#;
        assert!(parse_lyric(plain).unwrap().unwrap().instrumental);
    }

    #[test]
    fn empty_or_missing_lyric_is_none() {
        assert_eq!(parse_lyric(r#"{"lrc": {"lyric": ""}}"#).unwrap(), None);
        assert_eq!(parse_lyric(r#"{"code": 200}"#).unwrap(), None);
        // Только метки времени без слов: текста нет.
        assert_eq!(parse_lyric(r#"{"lrc": {"lyric": "[00:00.00]\n[00:05.00]"}}"#).unwrap(), None);
    }

    /// Живой запрос к music.163.com. Запуск: `cargo test -p metadata -- --ignored netease_live`.
    #[test]
    #[ignore = "живой запрос к music.163.com"]
    fn netease_live() {
        let ne = Netease::new(Http::new());
        let songs = ne.search_songs("Get Lucky", "Daft Punk").unwrap();
        let song = songs
            .iter()
            .find(|s| s.artist.contains("Daft Punk"))
            .expect("NetEase: нет попадания для Daft Punk - Get Lucky");
        let lyric = ne.lyric(song.id).unwrap().expect("NetEase: текст не найден");
        let body = lyric.synced.as_deref().or(lyric.plain.as_deref()).unwrap_or("");
        println!(
            "netease live: songs={} lines={} synced={} instrumental={}",
            songs.len(),
            body.lines().count(),
            lyric.synced.is_some(),
            lyric.instrumental
        );
        assert!(lyric.instrumental || body.lines().count() > 3);
    }
}
