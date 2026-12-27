//! Internet Archive client: `advancedsearch` for items, `metadata` for their audio files.
//!
//! Rules:
//! - `licenseurl` in the search is only a filter. It does not grant rights.
//! - The item's `licenseurl` from the metadata API decides the actions. Only creativecommons.org
//!   and publicdomain licences allow stream and download. Anything missing or unclear gives
//!   `{stream: false, download: false, open_source_page: true}`.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use metadata::RateLimiter;
use serde::Deserialize;

use crate::error::{Result, SourceError};
use crate::http::{HttpClient, build_url, encode, encode_path};
use crate::license::{attribution, is_open_license_url, license_from_url};
use crate::model::{
    Actions, DownloadSpec, License, ProviderKind, RemoteTrack, de_opt_flex, de_opt_list, secs_to_ms,
};
use crate::source::{Source, expect_provider};

const PROVIDER: ProviderKind = ProviderKind::InternetArchive;
const SEARCH_URL: &str = "https://archive.org/advancedsearch.php";
const ARCHIVE: &str = "https://archive.org";
/// Items fetched per search. Each item costs one metadata request, so this bounds the search time
/// (the core gives a source a few seconds; see `remote_search::IA_SEARCH_TIMEOUT`).
const MAX_ITEMS: usize = 10;
/// Parallel metadata requests per search.
const ITEM_WORKERS: usize = 3;
/// Request rate for all IA calls. Modest on purpose: IA asks clients not to hammer the API.
const MAX_REQUESTS_PER_SEC: usize = 3;
/// Only items that carry an audio file we can play are searched. Without this filter most hits
/// are OCR or BitTorrent-only items and a page of results comes back empty.
const AUDIO_FORMATS_QUERY: &str = r#""VBR MP3" OR "MP3" OR "Ogg Vorbis" OR "Flac""#;

/// Internet Archive client. No configuration: the API is public.
pub struct InternetArchive {
    http: HttpClient,
    limiter: RateLimiter,
}

impl std::fmt::Debug for InternetArchive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InternetArchive").finish_non_exhaustive()
    }
}

impl Default for InternetArchive {
    fn default() -> Self {
        Self::new()
    }
}

impl InternetArchive {
    pub fn new() -> Self {
        Self {
            http: HttpClient::new(),
            limiter: RateLimiter::new(MAX_REQUESTS_PER_SEC, Duration::from_secs(1)),
        }
    }

    /// Metadata for one item, or an empty list if the item does not exist.
    fn item_tracks(&self, identifier: &str) -> Result<Vec<RemoteTrack>> {
        let url = build_url(ARCHIVE, &format!("/metadata/{}", encode_path(identifier)), &[]);
        let reply = self.http.get(Some(&self.limiter), &url)?;
        if reply.status == 404 {
            return Ok(Vec::new());
        }
        if !reply.is_success() {
            return Err(SourceError::Http {
                provider: PROVIDER,
                status: reply.status,
            });
        }
        Ok(match parse_item(identifier, &reply.body)? {
            Some(item) => tracks_from_item(&item),
            None => Vec::new(),
        })
    }

    /// Metadata for several items on a small pool of threads, in the order of `identifiers`.
    /// A failed item is skipped; the error is returned only when every item failed.
    fn item_tracks_many(&self, identifiers: &[&str]) -> Result<Vec<RemoteTrack>> {
        if identifiers.is_empty() {
            return Ok(Vec::new());
        }
        let next = AtomicUsize::new(0);
        let done: Mutex<Vec<(usize, Result<Vec<RemoteTrack>>)>> = Mutex::new(Vec::new());
        thread::scope(|scope| {
            for _ in 0..ITEM_WORKERS.min(identifiers.len()) {
                scope.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, Ordering::SeqCst);
                        let Some(id) = identifiers.get(i) else { break };
                        let result = self.item_tracks(id);
                        done.lock().unwrap_or_else(|e| e.into_inner()).push((i, result));
                    }
                });
            }
        });
        let mut done = done.into_inner().unwrap_or_else(|e| e.into_inner());
        done.sort_by_key(|(i, _)| *i);

        let mut out = Vec::new();
        let mut ok = 0usize;
        let mut first_err = None;
        for (_, result) in done {
            match result {
                Ok(tracks) => {
                    ok += 1;
                    out.extend(tracks);
                }
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        match first_err {
            Some(e) if ok == 0 => Err(e),
            _ => Ok(out),
        }
    }
}

impl Source for InternetArchive {
    fn kind(&self) -> ProviderKind {
        PROVIDER
    }

    fn search(&self, query: &str, limit: usize) -> Result<Vec<RemoteTrack>> {
        let q = query.trim();
        if q.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let lucene = format!(
            "({}) AND mediatype:audio AND licenseurl:(*creativecommons.org* OR *publicdomain*) AND format:({AUDIO_FORMATS_QUERY})",
            escape_lucene(q)
        );
        let items = limit.min(MAX_ITEMS);
        let rows = items.to_string();
        let url = build_url(
            SEARCH_URL,
            "",
            &[
                ("q", lucene.as_str()),
                ("fl[]", "identifier"),
                ("fl[]", "title"),
                ("fl[]", "creator"),
                ("fl[]", "licenseurl"),
                ("fl[]", "mediatype"),
                ("sort[]", "downloads desc"),
                ("rows", rows.as_str()),
                ("page", "1"),
                ("output", "json"),
            ],
        );
        let reply = self.http.get(Some(&self.limiter), &url)?;
        if !reply.is_success() {
            return Err(SourceError::Http {
                provider: PROVIDER,
                status: reply.status,
            });
        }
        let hits = parse_search(&reply.body)?;
        let identifiers: Vec<&str> = hits
            .iter()
            .map(|h| h.identifier.as_str())
            .filter(|id| is_valid_identifier(id))
            .take(items)
            .collect();

        let mut out = self.item_tracks_many(&identifiers)?;
        out.truncate(limit);
        Ok(out)
    }

    fn resolve_stream(&self, t: &RemoteTrack) -> Result<DownloadSpec> {
        expect_provider(t, PROVIDER)?;
        // Трек пришёл с другого устройства: лицензия не сохранена — спрашиваем её у архива.
        if t.actions.stream && t.license.url.is_none() {
            let identifier = t.remote_id.split_once('/').map(|(i, _)| i).filter(|i| is_valid_identifier(i));
            let known = match identifier {
                Some(i) => self.item_tracks(i)?.into_iter().find(|f| f.remote_id == t.remote_id),
                None => None,
            };
            if let Some(known) = known.filter(|k| k.actions.stream && open_license(k)) {
                return file_spec(&known);
            }
        }
        if !t.actions.stream || !open_license(t) {
            return Err(SourceError::NotAllowed(
                "stream needs a recognised open licence".into(),
            ));
        }
        file_spec(t)
    }

    fn resolve_download(&self, t: &RemoteTrack) -> Result<DownloadSpec> {
        expect_provider(t, PROVIDER)?;
        if !t.actions.download || !open_license(t) {
            return Err(SourceError::NotAllowed(
                "download needs a recognised open licence; open the source page instead".into(),
            ));
        }
        file_spec(t)
    }
}

/// True when the track's licence URL is a recognised open licence.
fn open_license(t: &RemoteTrack) -> bool {
    t.license.url.as_deref().is_some_and(is_open_license_url)
}

/// `remote_id` is `{identifier}/{file name}`. Builds the `download` URL for that file.
fn file_spec(t: &RemoteTrack) -> Result<DownloadSpec> {
    let (identifier, file) = t
        .remote_id
        .split_once('/')
        .filter(|(i, f)| is_valid_identifier(i) && !f.is_empty())
        .ok_or_else(|| SourceError::InvalidArgument("malformed Internet Archive remote_id".into()))?;
    // `.` и `..` как сегменты пути уводят URL из `/download/<id>/` — такие имена отвергаем.
    if file.split('/').any(|seg| seg == "." || seg == "..") {
        return Err(SourceError::InvalidArgument("malformed Internet Archive remote_id".into()));
    }
    let url = format!(
        "https://archive.org/download/{}/{}",
        encode(identifier),
        encode_path(file)
    );
    // Расширение берём из имени файла, а не из пути: точка в имени каталога не должна попасть в ext.
    let name = file.rsplit('/').next().unwrap_or(file);
    let ext = name
        .rsplit_once('.')
        .filter(|(stem, e)| {
            !stem.is_empty() && !e.is_empty() && e.len() <= 5 && e.bytes().all(|b| b.is_ascii_alphanumeric())
        })
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_else(|| "bin".into());
    Ok(DownloadSpec {
        url,
        headers: Vec::new(),
        ext,
        expected_size: None,
        supports_range: true,
        layout: Default::default(),
    })
}

/// Lucene-escapes user text so it is searched as plain terms.
pub fn escape_lucene(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(
            c,
            '+' | '-' | '&' | '|' | '!' | '(' | ')' | '{' | '}' | '[' | ']' | '^' | '"' | '~' | '*'
                | '?' | ':' | '\\' | '/'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Identifiers are alphanumerics plus `-`, `_` and `.`. Anything else is rejected before it
/// reaches a URL.
fn is_valid_identifier(s: &str) -> bool {
    // Идентификатор из одних точек (`.`, `..`) — это путь, а не имя элемента.
    !s.is_empty()
        && !s.bytes().all(|b| b == b'.')
        && s.len() <= 200
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Extension for a file format we accept, or `None` for anything else.
fn audio_ext(format: Option<&str>) -> Option<&'static str> {
    let f = format?.to_ascii_lowercase();
    if f.contains("mp3") {
        Some("mp3")
    } else if f.contains("ogg vorbis") {
        Some("ogg")
    } else if f.contains("flac") {
        Some("flac")
    } else {
        None
    }
}

/// Leading unsigned integer: `"01"` -> 1, `"3/12"` -> 3.
fn leading_u32(s: &str) -> Option<u32> {
    let digits: String = s.trim().chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// File length as seconds: `"215.33"` or `"3:35"` or `"1:02:03"`.
fn parse_length(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.contains(':') {
        let mut total = 0.0;
        for part in s.split(':') {
            total = total * 60.0 + part.trim().parse::<f64>().ok()?;
        }
        Some(total)
    } else {
        s.parse::<f64>().ok()
    }
}

/// Track name from a file name without its directory and extension.
fn stem(name: &str) -> &str {
    let base = name.rsplit('/').next().unwrap_or(name);
    base.rsplit_once('.').map(|(s, _)| s).unwrap_or(base)
}

#[derive(Deserialize)]
struct SearchEnvelope {
    response: SearchInner,
}

#[derive(Deserialize)]
struct SearchInner {
    #[serde(default)]
    docs: Vec<IaHit>,
}

#[derive(Deserialize)]
pub(crate) struct IaHit {
    #[serde(default)]
    identifier: String,
}

/// Parses `advancedsearch` JSON into item hits.
pub(crate) fn parse_search(body: &str) -> Result<Vec<IaHit>> {
    let env: SearchEnvelope = serde_json::from_str(body)?;
    Ok(env.response.docs)
}

#[derive(Deserialize)]
struct MetadataResponse {
    metadata: Option<ItemMeta>,
    #[serde(default)]
    files: Vec<IaFile>,
}

#[derive(Deserialize)]
struct ItemMeta {
    #[serde(default, deserialize_with = "de_opt_list")]
    creator: Option<String>,
    #[serde(default, deserialize_with = "de_opt_flex")]
    licenseurl: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct IaFile {
    #[serde(default)]
    name: String,
    #[serde(default, deserialize_with = "de_opt_flex")]
    format: Option<String>,
    #[serde(default, deserialize_with = "de_opt_flex")]
    title: Option<String>,
    #[serde(default, deserialize_with = "de_opt_flex")]
    track: Option<String>,
    #[serde(default, deserialize_with = "de_opt_flex")]
    length: Option<String>,
    #[serde(default, deserialize_with = "de_opt_flex")]
    album: Option<String>,
    #[serde(default, deserialize_with = "de_opt_flex")]
    artist: Option<String>,
    #[serde(default, deserialize_with = "de_opt_flex")]
    bitrate: Option<String>,
}

/// One item's metadata, reduced to what we need.
pub(crate) struct IaItem {
    identifier: String,
    creator: Option<String>,
    license_url: Option<String>,
    files: Vec<IaFile>,
}

/// Parses an item's metadata. `None` when the response has no `metadata` section
/// (IA answers `{}` for unknown identifiers).
pub(crate) fn parse_item(identifier: &str, body: &str) -> Result<Option<IaItem>> {
    let resp: MetadataResponse = serde_json::from_str(body)?;
    let Some(meta) = resp.metadata else {
        return Ok(None);
    };
    Ok(Some(IaItem {
        identifier: identifier.to_string(),
        creator: meta.creator,
        license_url: meta.licenseurl,
        files: resp.files,
    }))
}

/// Audio files of an item as tracks, ordered by track number then name.
///
/// The model has no track-number field: it is used for ordering only. Each audio file is one
/// track, so the same recording in MP3, Ogg and FLAC appears once per format.
pub(crate) fn tracks_from_item(item: &IaItem) -> Vec<RemoteTrack> {
    let licence_url = item.license_url.as_deref().filter(|u| !u.trim().is_empty());
    let open = licence_url.is_some_and(is_open_license_url);

    let license = match licence_url {
        Some(url) => {
            let mut lic = license_from_url(url);
            if open {
                lic.attribution = attribution(
                    item.creator.as_deref().unwrap_or(""),
                    lic.name.as_deref(),
                );
            }
            lic
        }
        None => License::default(),
    };
    let actions = Actions {
        stream: open,
        download: open,
        open_source_page: true,
    };
    let page_url = format!("https://archive.org/details/{}", item.identifier);

    let mut out: Vec<(u32, RemoteTrack)> = Vec::new();
    for f in &item.files {
        let Some(ext) = audio_ext(f.format.as_deref()) else {
            continue;
        };
        if f.name.is_empty() {
            continue;
        }
        let track_no = f.track.as_deref().and_then(leading_u32).unwrap_or(u32::MAX);
        let title = f
            .title
            .clone()
            .unwrap_or_else(|| stem(&f.name).to_string());
        let artist = f
            .artist
            .clone()
            .or_else(|| item.creator.clone())
            .unwrap_or_default();
        let track = RemoteTrack {
            provider: PROVIDER,
            remote_id: format!("{}/{}", item.identifier, f.name),
            title,
            artist,
            album: f.album.clone(),
            duration_ms: f
                .length
                .as_deref()
                .and_then(parse_length)
                .and_then(secs_to_ms),
            isrc: None,
            cover_url: Some(format!("https://archive.org/services/img/{}", item.identifier)),
            format: Some(ext.to_string()),
            bitrate_kbps: f.bitrate.as_deref().and_then(leading_u32),
            license: license.clone(),
            actions,
            page_url: Some(page_url.clone()),
        };
        out.push((track_no, track));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.remote_id.cmp(&b.1.remote_id)));
    out.into_iter().map(|(_, t)| t).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEARCH: &str = r#"{
        "responseHeader": {"status": 0, "QTime": 12, "params": {"q": "x"}},
        "response": {"numFound": 2, "start": 0, "docs": [
            {"identifier": "ambient-dreams-vol1", "title": "Ambient Dreams", "creator": ["Mira K", "Tom"],
             "licenseurl": "https://creativecommons.org/licenses/by/4.0/", "mediatype": "audio"},
            {"identifier": "old-radio-show", "title": "Old Radio", "creator": "Archive User",
             "licenseurl": "http://creativecommons.org/publicdomain/mark/1.0/", "mediatype": "audio"}
        ]}}"#;

    const ITEM_CC: &str = r#"{
        "created": 1700000000, "d1": "ia800", "dir": "/7/items/ambient-dreams-vol1",
        "files": [
          {"name": "ambient-dreams-vol1_files.xml", "source": "metadata", "format": "Metadata", "size": "300"},
          {"name": "02 Tide.ogg", "source": "derivative", "format": "Ogg Vorbis", "track": "2",
           "title": "Tide", "length": "3:35", "album": "Ambient Dreams", "artist": "Mira K", "bitrate": "112"},
          {"name": "01 Dawn.mp3", "source": "derivative", "format": "VBR MP3", "track": "01",
           "title": "Dawn", "length": "241.5", "album": "Ambient Dreams", "bitrate": "192"},
          {"name": "01 Dawn.flac", "source": "original", "format": "Flac", "track": "1", "length": "241.50"},
          {"name": "cover.jpg", "source": "original", "format": "JPEG"}
        ],
        "metadata": {"identifier": "ambient-dreams-vol1", "title": "Ambient Dreams",
                     "creator": ["Mira K", "Tom"], "mediatype": "audio",
                     "licenseurl": "https://creativecommons.org/licenses/by/4.0/"}
    }"#;

    const ITEM_NO_LICENSE: &str = r#"{
        "files": [{"name": "take1.mp3", "source": "original", "format": "VBR MP3", "length": "62"}],
        "metadata": {"identifier": "mystery-tape", "title": "Mystery Tape", "creator": "Unknown"}
    }"#;

    #[test]
    fn parses_search_hits() {
        let hits = parse_search(SEARCH).unwrap();
        let ids: Vec<&str> = hits.iter().map(|h| h.identifier.as_str()).collect();
        assert_eq!(ids, ["ambient-dreams-vol1", "old-radio-show"]);
    }

    #[test]
    fn cc_item_yields_sorted_audio_files_only() {
        let item = parse_item("ambient-dreams-vol1", ITEM_CC).unwrap().unwrap();
        let tracks = tracks_from_item(&item);
        let names: Vec<&str> = tracks.iter().map(|t| t.remote_id.as_str()).collect();
        assert_eq!(
            names,
            [
                "ambient-dreams-vol1/01 Dawn.flac",
                "ambient-dreams-vol1/01 Dawn.mp3",
                "ambient-dreams-vol1/02 Tide.ogg",
            ]
        );
        let ogg = &tracks[2];
        assert_eq!(ogg.title, "Tide");
        assert_eq!(ogg.format.as_deref(), Some("ogg"));
        assert_eq!(ogg.duration_ms, Some(215_000));
        assert_eq!(ogg.bitrate_kbps, Some(112));
        assert_eq!(ogg.artist, "Mira K");
        assert_eq!(
            ogg.page_url.as_deref(),
            Some("https://archive.org/details/ambient-dreams-vol1")
        );
        let mp3 = &tracks[1];
        assert_eq!(mp3.title, "Dawn");
        assert_eq!(mp3.duration_ms, Some(241_500));
        // No per-file artist on the MP3: falls back to the item creator (first of the list).
        assert_eq!(mp3.artist, "Mira K, Tom");
    }

    #[test]
    fn cc_item_license_and_actions() {
        let item = parse_item("ambient-dreams-vol1", ITEM_CC).unwrap().unwrap();
        for t in tracks_from_item(&item) {
            assert_eq!(
                t.actions,
                Actions { stream: true, download: true, open_source_page: true }
            );
            assert_eq!(t.license.name.as_deref(), Some("CC BY 4.0"));
            assert!(t.license.attribution.as_deref().unwrap().ends_with("CC BY 4.0"));
        }
    }

    #[test]
    fn item_without_license_is_source_page_only() {
        let item = parse_item("mystery-tape", ITEM_NO_LICENSE).unwrap().unwrap();
        let tracks = tracks_from_item(&item);
        assert_eq!(tracks.len(), 1);
        assert_eq!(
            tracks[0].actions,
            Actions { stream: false, download: false, open_source_page: true }
        );
        assert_eq!(tracks[0].license, License::default());
    }

    #[test]
    fn unknown_identifier_gives_no_item() {
        assert!(parse_item("nope", "{}").unwrap().is_none());
    }

    /// (licenseurl, expected stream/download) for the rule "CC or PD only".
    #[test]
    fn licence_rules_table() {
        let cases = [
            ("https://creativecommons.org/licenses/by-sa/4.0/", true),
            ("http://creativecommons.org/licenses/by-nc/2.0/", true),
            ("https://creativecommons.org/publicdomain/zero/1.0/", true),
            ("http://creativecommons.org/publicdomain/mark/1.0/", true),
            ("https://www.gnu.org/licenses/gpl-3.0.html", false),
            ("https://rightsstatements.org/page/InC/1.0/", false),
            ("", false),
        ];
        for (url, open) in cases {
            let body = format!(
                r#"{{"files":[{{"name":"a.mp3","format":"VBR MP3"}}],
                    "metadata":{{"identifier":"it","licenseurl":"{url}"}}}}"#
            );
            let item = parse_item("it", &body).unwrap().unwrap();
            let t = &tracks_from_item(&item)[0];
            assert_eq!(t.actions.stream, open, "url {url:?}");
            assert_eq!(t.actions.download, open, "url {url:?}");
            assert!(t.actions.open_source_page);
        }
    }

    #[test]
    fn resolve_download_refuses_closed_licence() {
        let body = r#"{"files":[{"name":"a.mp3","format":"VBR MP3"}],
            "metadata":{"identifier":"it","licenseurl":"https://www.gnu.org/licenses/gpl-3.0.html"}}"#;
        let item = parse_item("it", body).unwrap().unwrap();
        let t = tracks_from_item(&item).remove(0);
        let ia = InternetArchive::new();
        assert!(matches!(ia.resolve_download(&t), Err(SourceError::NotAllowed(_))));
        assert!(matches!(ia.resolve_stream(&t), Err(SourceError::NotAllowed(_))));
    }

    #[test]
    fn download_url_is_escaped_per_segment() {
        let t = RemoteTrack {
            provider: PROVIDER,
            remote_id: "my-item/01 Dawn & Dusk #1.mp3".into(),
            title: String::new(),
            artist: String::new(),
            album: None,
            duration_ms: None,
            isrc: None,
            cover_url: None,
            format: Some("mp3".into()),
            bitrate_kbps: None,
            license: license_from_url("https://creativecommons.org/licenses/by/4.0/"),
            actions: Actions { stream: true, download: true, open_source_page: true },
            page_url: None,
        };
        let spec = InternetArchive::new().resolve_download(&t).unwrap();
        assert_eq!(
            spec.url,
            "https://archive.org/download/my-item/01%20Dawn%20%26%20Dusk%20%231.mp3"
        );
        assert_eq!(spec.ext, "mp3");
    }

    #[test]
    fn lucene_escaping_table() {
        let cases = [
            ("rock music", "rock music"),
            ("C++ (live)", "C\\+\\+ \\(live\\)"),
            ("title:foo", "title\\:foo"),
            ("a/b \"quoted\" ~x*", "a\\/b \\\"quoted\\\" \\~x\\*"),
            ("back\\slash", "back\\\\slash"),
            ("[x] {y} ^z ?", "\\[x\\] \\{y\\} \\^z \\?"),
        ];
        for (input, expected) in cases {
            assert_eq!(escape_lucene(input), expected, "input {input:?}");
        }
    }

    #[test]
    fn identifier_validation() {
        assert!(is_valid_identifier("ambient-dreams_vol.1"));
        assert!(!is_valid_identifier(""));
        assert!(!is_valid_identifier("a/b"));
        assert!(!is_valid_identifier("a b"));
        assert!(!is_valid_identifier("x?y=1"));
        // Раньше `.` и `..` проходили и уводили путь загрузки.
        assert!(!is_valid_identifier("."));
        assert!(!is_valid_identifier(".."));
    }

    #[test]
    fn download_rejects_dot_segments_and_takes_ext_from_file_name() {
        let mk = |remote_id: &str| RemoteTrack {
            provider: PROVIDER,
            remote_id: remote_id.into(),
            title: String::new(),
            artist: String::new(),
            album: None,
            duration_ms: None,
            isrc: None,
            cover_url: None,
            format: Some("mp3".into()),
            bitrate_kbps: None,
            license: license_from_url("https://creativecommons.org/licenses/by/4.0/"),
            actions: Actions { stream: true, download: true, open_source_page: true },
            page_url: None,
        };
        let ia = InternetArchive::new();
        assert!(ia.resolve_download(&mk("..//etc.mp3")).is_err());
        assert!(ia.resolve_download(&mk("item/../secret.mp3")).is_err());
        // Точка в имени каталога не должна давать расширение «dir/file».
        let spec = ia.resolve_download(&mk("item/v1.2/track")).unwrap();
        assert_eq!(spec.ext, "bin");
    }

    #[test]
    fn length_and_track_parsing() {
        assert_eq!(parse_length("215.33"), Some(215.33));
        assert_eq!(parse_length("3:35"), Some(215.0));
        assert_eq!(parse_length("1:02:03"), Some(3723.0));
        assert_eq!(parse_length("n/a"), None);
        assert_eq!(leading_u32("3/12"), Some(3));
        assert_eq!(leading_u32("01"), Some(1));
        assert_eq!(leading_u32("x"), None);
    }
}
