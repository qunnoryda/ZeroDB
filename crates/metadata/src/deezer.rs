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

/// Трек из списка Deezer вместе с популярностью (`rank`, до миллиона; 0 — неизвестна).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DzRanked {
    pub track: DzTrack,
    pub rank: u64,
}

/// Громкость и темп записи (`/track/{id}`). Ноль — Deezer не знает.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DzSound {
    /// Громкость записи, дБ: тихое фортепиано — около −19, плотная электроника — около −5.
    pub gain: f32,
    pub bpm: f32,
}

/// Исполнитель Deezer (`/search/artist`, `/artist/{id}`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DzArtist {
    pub id: u64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub picture_big: Option<String>,
    #[serde(default)]
    pub picture_xl: Option<String>,
    #[serde(default)]
    pub nb_fan: Option<u64>,
    #[serde(default)]
    pub nb_album: Option<u32>,
}

/// Релиз исполнителя: альбом, сингл, EP или сборник (`record_type`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DzAlbum {
    pub id: u64,
    #[serde(default)]
    pub title: String,
    /// `album`, `single`, `ep`, `compile`.
    #[serde(default)]
    pub record_type: String,
    /// `YYYY-MM-DD`.
    #[serde(default)]
    pub release_date: String,
    /// Число треков; в списках Deezer его может не быть.
    #[serde(default)]
    pub nb_tracks: Option<u32>,
    #[serde(default)]
    pub cover_medium: Option<String>,
    #[serde(default)]
    pub cover_big: Option<String>,
    #[serde(default)]
    pub cover_xl: Option<String>,
}

/// Публичный плейлист Deezer (`/search/playlist`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DzPlaylist {
    pub id: u64,
    pub title: String,
    /// Имя автора плейлиста (`user.name`); может быть пустым.
    pub owner: String,
    /// Число треков; если Deezer его не отдал — `None`.
    pub nb_tracks: Option<u32>,
    pub cover_medium: Option<String>,
    pub cover_big: Option<String>,
    pub cover_xl: Option<String>,
}

/// Релиз с треклистом (`/album/{id}`).
#[derive(Debug, Clone, PartialEq)]
pub struct DzAlbumDetail {
    pub album: DzAlbum,
    pub artist: String,
    /// Треки с обложкой и названием этого релиза.
    pub tracks: Vec<DzTrack>,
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

    /// Исполнители по имени (не больше 5, в порядке релевантности Deezer).
    pub fn search_artist(&self, name: &str) -> Result<Vec<DzArtist>> {
        let url = format!("{BASE}/search/artist");
        match self.http.get_text(Service::Deezer, &url, &[("q", name), ("limit", "5")])? {
            Some(body) => parse_list(&body),
            None => Ok(Vec::new()),
        }
    }

    /// Популярные треки исполнителя.
    pub fn artist_top(&self, artist_id: u64, limit: u32) -> Result<Vec<DzTrack>> {
        let url = format!("{BASE}/artist/{artist_id}/top");
        let limit = limit.to_string();
        match self.http.get_text(Service::Deezer, &url, &[("limit", limit.as_str())])? {
            Some(body) => parse_search(&body),
            None => Ok(Vec::new()),
        }
    }

    /// Популярные треки исполнителя с их популярностью; недоступные для прослушивания пропущены.
    pub fn artist_top_ranked(&self, artist_id: u64, limit: u32) -> Result<Vec<DzRanked>> {
        self.ranked(&format!("{BASE}/artist/{artist_id}/top"), limit)
    }

    /// «Радио» исполнителя: его треки и треки похожих, подобранные Deezer.
    pub fn artist_radio(&self, artist_id: u64, limit: u32) -> Result<Vec<DzRanked>> {
        self.ranked(&format!("{BASE}/artist/{artist_id}/radio"), limit)
    }

    /// Общий хит-парад.
    pub fn chart(&self, limit: u32) -> Result<Vec<DzRanked>> {
        self.ranked(&format!("{BASE}/chart/0/tracks"), limit)
    }

    fn ranked(&self, url: &str, limit: u32) -> Result<Vec<DzRanked>> {
        let limit = limit.to_string();
        match self.http.get_text(Service::Deezer, url, &[("limit", limit.as_str())])? {
            Some(body) => parse_ranked(&body),
            None => Ok(Vec::new()),
        }
    }

    /// Громкость и темп трека. `Ok(None)` — такого трека нет.
    pub fn track_sound(&self, track_id: u64) -> Result<Option<DzSound>> {
        match self.http.get_text(Service::Deezer, &format!("{BASE}/track/{track_id}"), &[])? {
            Some(body) => parse_sound(&body),
            None => Ok(None),
        }
    }

    /// Похожие исполнители (связи Deezer: `/artist/{id}/related`), до `limit`.
    pub fn artist_related(&self, artist_id: u64, limit: u32) -> Result<Vec<DzArtist>> {
        let url = format!("{BASE}/artist/{artist_id}/related");
        let limit = limit.to_string();
        match self.http.get_text(Service::Deezer, &url, &[("limit", limit.as_str())])? {
            Some(body) => parse_related(&body),
            None => Ok(Vec::new()),
        }
    }

    /// Все релизы исполнителя (до 200), как их отдаёт Deezer.
    pub fn artist_albums(&self, artist_id: u64) -> Result<Vec<DzAlbum>> {
        let url = format!("{BASE}/artist/{artist_id}/albums");
        match self.http.get_text(Service::Deezer, &url, &[("limit", "200")])? {
            Some(body) => parse_list(&body),
            None => Ok(Vec::new()),
        }
    }

    /// Релиз с треклистом. `Ok(None)` — нет такого релиза.
    pub fn album(&self, album_id: u64) -> Result<Option<DzAlbumDetail>> {
        let url = format!("{BASE}/album/{album_id}");
        match self.http.get_text(Service::Deezer, &url, &[])? {
            Some(body) => parse_album_detail(&body),
            None => Ok(None),
        }
    }

    /// Поиск альбомов по свободному запросу (до `limit`): альбом и имя исполнителя.
    pub fn search_album(&self, query: &str, limit: u32) -> Result<Vec<(DzAlbum, String)>> {
        let url = format!("{BASE}/search/album");
        let limit = limit.to_string();
        match self.http.get_text(Service::Deezer, &url, &[("q", query), ("limit", limit.as_str())])? {
            Some(body) => parse_album_search(&body),
            None => Ok(Vec::new()),
        }
    }

    /// Публичные плейлисты по запросу (до `limit`). Без ключа, как и остальной Deezer.
    pub fn search_playlist(&self, query: &str, limit: u32) -> Result<Vec<DzPlaylist>> {
        let url = format!("{BASE}/search/playlist");
        let limit = limit.to_string();
        match self.http.get_text(Service::Deezer, &url, &[("q", query), ("limit", limit.as_str())])? {
            Some(body) => parse_playlist_search(&body),
            None => Ok(Vec::new()),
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

/// Parse a track list keeping `rank`; без названия, без исполнителя и `readable: false` пропускаются.
pub fn parse_ranked(json: &str) -> Result<Vec<DzRanked>> {
    let v: Value = serde_json::from_str(json)?;
    if is_no_data(&v)? {
        return Ok(Vec::new());
    }
    let Some(data) = v.get("data").and_then(Value::as_array) else { return Ok(Vec::new()) };
    let mut out = Vec::with_capacity(data.len());
    for item in data {
        if item.get("readable").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        // Один испорченный элемент не должен стоить всего списка.
        let Ok(raw) = serde_json::from_value::<RawTrack>(item.clone()) else { continue };
        let track = DzTrack::from(raw);
        if track.id == 0 || track.title.trim().is_empty() || track.artist.trim().is_empty() {
            continue;
        }
        out.push(DzRanked { track, rank: item.get("rank").and_then(Value::as_u64).unwrap_or(0) });
    }
    Ok(out)
}

/// Parse `gain` and `bpm` of `/track/{id}`.
pub fn parse_sound(json: &str) -> Result<Option<DzSound>> {
    let v: Value = serde_json::from_str(json)?;
    if is_no_data(&v)? {
        return Ok(None);
    }
    let num = |key: &str| v.get(key).and_then(Value::as_f64).unwrap_or(0.0) as f32;
    Ok(Some(DzSound { gain: num("gain"), bpm: num("bpm") }))
}

/// Parse a `{"data":[...]}` list of artists or albums (or an error envelope).
pub fn parse_list<T: serde::de::DeserializeOwned>(json: &str) -> Result<Vec<T>> {
    let v: Value = serde_json::from_str(json)?;
    if is_no_data(&v)? {
        return Ok(Vec::new());
    }
    let data = v.get("data").cloned().unwrap_or(Value::Array(Vec::new()));
    Ok(serde_json::from_value(data)?)
}

/// Parse `/artist/{id}/related`: `{"data":[исполнители],"total":n}` (или конверт ошибки).
pub fn parse_related(json: &str) -> Result<Vec<DzArtist>> {
    parse_list(json)
}

/// Parse `/search/album`: альбомы с вложенным `artist.name`.
pub fn parse_album_search(json: &str) -> Result<Vec<(DzAlbum, String)>> {
    let v: Value = serde_json::from_str(json)?;
    if is_no_data(&v)? {
        return Ok(Vec::new());
    }
    let Some(data) = v.get("data").and_then(Value::as_array) else { return Ok(Vec::new()) };
    let mut out = Vec::with_capacity(data.len());
    for item in data {
        let album: DzAlbum = serde_json::from_value(item.clone())?;
        let artist = item.pointer("/artist/name").and_then(Value::as_str).unwrap_or_default().to_owned();
        out.push((album, artist));
    }
    Ok(out)
}

/// Parse `/search/playlist`: плейлисты с `user.name` (автор) и `nb_tracks`. Элементы без `id` или
/// `title` пропускаем: по ним не открыть плейлист.
pub fn parse_playlist_search(json: &str) -> Result<Vec<DzPlaylist>> {
    let v: Value = serde_json::from_str(json)?;
    if is_no_data(&v)? {
        return Ok(Vec::new());
    }
    let Some(data) = v.get("data").and_then(Value::as_array) else { return Ok(Vec::new()) };
    let text = |item: &Value, key: &str| item.get(key).and_then(Value::as_str).map(str::to_owned);
    let mut out = Vec::with_capacity(data.len());
    for item in data {
        let (Some(id), Some(title)) = (item.get("id").and_then(Value::as_u64), text(item, "title")) else { continue };
        if title.trim().is_empty() {
            continue;
        }
        out.push(DzPlaylist {
            id,
            title,
            owner: item.pointer("/user/name").and_then(Value::as_str).unwrap_or_default().to_owned(),
            nb_tracks: item.get("nb_tracks").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()),
            cover_medium: text(item, "picture_medium"),
            cover_big: text(item, "picture_big"),
            cover_xl: text(item, "picture_xl"),
        });
    }
    Ok(out)
}

/// Parse `/album/{id}`: у треков релиза нет поля `album` — подставляем сам релиз.
pub fn parse_album_detail(json: &str) -> Result<Option<DzAlbumDetail>> {
    let v: Value = serde_json::from_str(json)?;
    if is_no_data(&v)? {
        return Ok(None);
    }
    let album: DzAlbum = serde_json::from_value(v.clone())?;
    let artist = v.pointer("/artist/name").and_then(Value::as_str).unwrap_or_default().to_owned();
    let data = v.pointer("/tracks/data").cloned().unwrap_or(Value::Array(Vec::new()));
    let raw: Vec<RawTrack> = serde_json::from_value(data)?;
    let tracks = raw
        .into_iter()
        .map(|r| {
            let mut t = DzTrack::from(r);
            t.album_title = Some(album.title.clone());
            t.cover_medium = album.cover_medium.clone();
            t.cover_big = album.cover_big.clone();
            t.cover_xl = album.cover_xl.clone();
            if t.artist.is_empty() {
                t.artist = artist.clone();
            }
            t
        })
        .collect();
    Ok(Some(DzAlbumDetail { album, artist, tracks }))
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

#[cfg(test)]
mod artist_tests {
    use super::*;

    #[test]
    fn parses_album_search_with_artist() {
        let json = r#"{"data":[{"id":302127,"title":"Discovery","record_type":"album","cover_medium":"https://e/c.jpg","artist":{"id":27,"name":"Daft Punk"}}],"total":1}"#;
        let hits = parse_album_search(json).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0.id, 302127);
        assert_eq!(hits[0].0.title, "Discovery");
        assert_eq!(hits[0].1, "Daft Punk");
        assert!(parse_album_search(r#"{"error":{"code":800,"message":"no data"}}"#).unwrap().is_empty());
    }

    #[test]
    fn parses_artists_and_albums() {
        let artists: Vec<DzArtist> = parse_list(
            r#"{"data":[{"id":27,"name":"Daft Punk","picture_xl":"xl.jpg","nb_fan":4400000,"nb_album":40,"type":"artist"}],"total":1}"#,
        )
        .unwrap();
        assert_eq!(artists[0].name, "Daft Punk");
        assert_eq!(artists[0].nb_fan, Some(4_400_000));
        let albums: Vec<DzAlbum> = parse_list(
            r#"{"data":[{"id":302127,"title":"Discovery","record_type":"album","release_date":"2001-03-07","cover_medium":"m.jpg","nb_tracks":14}]}"#,
        )
        .unwrap();
        assert_eq!(albums[0].record_type, "album");
        assert_eq!(albums[0].release_date, "2001-03-07");
        assert_eq!(albums[0].nb_tracks, Some(14));
        assert!(parse_list::<DzAlbum>(r#"{"error":{"code":800,"message":"no data"}}"#).unwrap().is_empty());
    }

    #[test]
    fn parses_playlist_search_and_skips_broken_items() {
        let json = r#"{"data":[
                {"id":908622995,"title":"Lofi Beats","nb_tracks":120,"picture_medium":"m.jpg","picture_xl":"x.jpg",
                 "user":{"id":5,"name":"Deezer Editorial"},"type":"playlist"},
                {"id":7,"title":"  ","nb_tracks":3,"user":{"name":"пусто"}},
                {"title":"без id"},
                {"id":8,"title":"Без автора"}],"total":4}"#;
        let found = parse_playlist_search(json).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].id, 908622995);
        assert_eq!(found[0].owner, "Deezer Editorial");
        assert_eq!(found[0].nb_tracks, Some(120));
        assert_eq!(found[0].cover_medium.as_deref(), Some("m.jpg"));
        assert_eq!(found[0].cover_big, None);
        assert_eq!(found[1].owner, "");
        assert_eq!(found[1].nb_tracks, None);
        assert!(parse_playlist_search(r#"{"error":{"code":800,"message":"no data"}}"#).unwrap().is_empty());
        assert!(parse_playlist_search(r#"{"error":{"code":4,"message":"quota"}}"#).is_err());
    }

    #[test]
    fn parses_ranked_tracks_and_sound() {
        let list = parse_ranked(
            r#"{"data":[
                {"id":1,"title":"Одна","rank":900000,"readable":true,"artist":{"name":"А"}},
                {"id":2,"title":"Закрытая","rank":5,"readable":false,"artist":{"name":"А"}},
                {"id":3,"title":"","artist":{"name":"А"}},
                {"id":"не число","title":"Сломанная","artist":{"name":"А"}},
                {"id":4,"title":"Без ранга","artist":{"name":"Б"}}],"total":5}"#,
        )
        .unwrap();
        assert_eq!(list.iter().map(|t| (t.track.id, t.rank)).collect::<Vec<_>>(), [(1, 900_000), (4, 0)]);
        assert!(parse_ranked(r#"{"error":{"code":800,"message":"no data"}}"#).unwrap().is_empty());
        assert!(parse_ranked(r#"{"error":{"code":4,"message":"quota"}}"#).is_err());

        let sound = parse_sound(r#"{"id":1,"title":"x","bpm":123.4,"gain":-9.5}"#).unwrap();
        assert_eq!(sound, Some(DzSound { gain: -9.5, bpm: 123.4 }));
        assert_eq!(parse_sound(r#"{"id":1,"bpm":0}"#).unwrap(), Some(DzSound::default()));
        assert_eq!(parse_sound(r#"{"error":{"code":800}}"#).unwrap(), None);
    }

    #[test]
    fn parses_related_artists() {
        let related = parse_related(
            r#"{"data":[{"id":1,"name":"Justice","nb_fan":900000,"type":"artist"},{"id":2,"name":"Stardust"}],"total":2}"#,
        )
        .unwrap();
        assert_eq!(related.len(), 2);
        assert_eq!(related[0].name, "Justice");
        assert_eq!(related[1].id, 2);
        assert!(parse_related(r#"{"error":{"code":800,"message":"no data"}}"#).unwrap().is_empty());
        assert!(parse_related(r#"{"error":{"code":4,"message":"quota"}}"#).is_err());
    }

    #[test]
    fn album_detail_fills_tracks_from_release() {
        let d = parse_album_detail(
            r#"{"id":302127,"title":"Discovery","record_type":"album","release_date":"2001-03-07","cover_big":"b.jpg",
                "artist":{"name":"Daft Punk"},
                "tracks":{"data":[{"id":3135553,"title":"One More Time","duration":320,"artist":{"name":"Daft Punk"}},
                                  {"id":3135554,"title":"Aerodynamic","duration":212}]}}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(d.artist, "Daft Punk");
        assert_eq!(d.tracks.len(), 2);
        assert_eq!(d.tracks[0].album_title.as_deref(), Some("Discovery"));
        assert_eq!(d.tracks[1].cover_big.as_deref(), Some("b.jpg"));
        assert_eq!(d.tracks[1].artist, "Daft Punk");
        assert_eq!(parse_album_detail(r#"{"error":{"code":800}}"#).unwrap(), None);
    }
}
