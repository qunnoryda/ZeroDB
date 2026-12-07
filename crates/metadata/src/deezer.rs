//! Deezer public API (api.deezer.com), no key needed. Rate limit: 50 requests per 5 s.
//!
//! Deezer reports most failures as HTTP 200 with an `error` object in the body.
//! Error code 800 ("no data") means "not found" and maps to `None` / empty.

use serde::Deserialize;
use serde_json::Value;

use crate::error::{MetaError, Result};
use crate::http::{Http, Service};

const BASE: &str = "https://api.deezer.com";
const NO_DATA_CODE: i64 = 800;
const SEARCH_LIMIT: &str = "10";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DzTrack {
    pub id: u64,
    pub title: String,
    pub artist: String,
    pub album_title: Option<String>,
    pub duration_s: u32,
    /// Present on track lookups by ISRC, absent from search results.
    pub isrc: Option<String>,
    pub cover_small: Option<String>,
    pub cover_medium: Option<String>,
    pub cover_big: Option<String>,
    pub cover_xl: Option<String>,
}

#[derive(Clone)]
pub struct Deezer {
    http: Http,
}

impl Deezer {
    pub fn new(http: Http) -> Self {
        Self { http }
    }

    /// Exact lookup by ISRC. `Ok(None)` when Deezer has no such track.
    pub fn track_by_isrc(&self, isrc: &str) -> Result<Option<DzTrack>> {
        if isrc.is_empty() || !isrc.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(MetaError::InvalidArgument(format!("bad ISRC: {isrc:?}")));
        }
        let url = format!("{BASE}/track/isrc:{isrc}");
        match self.http.get_text(Service::Deezer, &url, &[])? {
            Some(body) => parse_track(&body),
            None => Ok(None),
        }
    }

    /// Free-text track search with `track:"…" artist:"…"` fielded syntax.
    pub fn search_track(&self, title: &str, artist: &str) -> Result<Vec<DzTrack>> {
        let q = format!(
            "track:\"{}\" artist:\"{}\"",
            strip_quotes(title),
            strip_quotes(artist)
        );
        let url = format!("{BASE}/search/track");
        match self.http.get_text(
            Service::Deezer,
            &url,
            &[("q", q.as_str()), ("limit", SEARCH_LIMIT)],
        )? {
            Some(body) => parse_search(&body),
            None => Ok(Vec::new()),
        }
    }
}

/// Parse `/track/isrc:…` (a single track object, or an error envelope).
pub fn parse_track(json: &str) -> Result<Option<DzTrack>> {
    let v: Value = serde_json::from_str(json)?;
    if is_no_data(&v)? {
        return Ok(None);
    }
    let raw: RawTrack = serde_json::from_value(v)?;
    Ok(Some(raw.into()))
}

/// Parse `/search/track` (`{"data":[...],"total":n}`, or an error envelope).
pub fn parse_search(json: &str) -> Result<Vec<DzTrack>> {
    let v: Value = serde_json::from_str(json)?;
    if is_no_data(&v)? {
        return Ok(Vec::new());
    }
    let data = v.get("data").cloned().unwrap_or(Value::Array(Vec::new()));
    let raw: Vec<RawTrack> = serde_json::from_value(data)?;
    Ok(raw.into_iter().map(DzTrack::from).collect())
}

/// Returns `Ok(true)` for "no data" (code 800), `Err` for any other error envelope.
fn is_no_data(v: &Value) -> Result<bool> {
    let Some(err) = v.get("error") else {
        return Ok(false);
    };
    let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code == NO_DATA_CODE {
        return Ok(true);
    }
    let msg = err.get("message").and_then(Value::as_str).unwrap_or("");
    Err(MetaError::Api(format!("deezer error {code}: {msg}")))
}

fn strip_quotes(s: &str) -> String {
    s.chars().filter(|&c| c != '"').collect()
}

#[derive(Deserialize)]
struct RawTrack {
    id: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    isrc: Option<String>,
    #[serde(default)]
    duration: u32,
    #[serde(default)]
    artist: Option<RawNamed>,
    #[serde(default)]
    album: Option<RawAlbum>,
}

#[derive(Deserialize)]
struct RawNamed {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct RawAlbum {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    cover_small: Option<String>,
    #[serde(default)]
    cover_medium: Option<String>,
    #[serde(default)]
    cover_big: Option<String>,
    #[serde(default)]
    cover_xl: Option<String>,
}

impl From<RawTrack> for DzTrack {
    fn from(r: RawTrack) -> Self {
        let album = r.album;
        Self {
            id: r.id,
            title: r.title,
            artist: r.artist.map(|a| a.name).unwrap_or_default(),
            album_title: album.as_ref().and_then(|a| a.title.clone()),
            duration_s: r.duration,
            isrc: r.isrc.filter(|s| !s.is_empty()),
            cover_small: album.as_ref().and_then(|a| a.cover_small.clone()),
            cover_medium: album.as_ref().and_then(|a| a.cover_medium.clone()),
            cover_big: album.as_ref().and_then(|a| a.cover_big.clone()),
            cover_xl: album.and_then(|a| a.cover_xl),
        }
    }
}
