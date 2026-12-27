//! Jamendo API v3 client (tracks endpoint).
//!
//! Stream uses the `audio` URL. Download is offered only when Jamendo reports
//! `audiodownload_allowed == true`. The source is disabled without a `client_id`.

use std::fmt;
use std::time::Duration;

use metadata::RateLimiter;
use serde::Deserialize;

use crate::error::{Result, SourceError};
use crate::http::{HttpClient, build_url};
use crate::license::{attribution, license_from_url};
use crate::model::{decode_entities, 
    Actions, DownloadSpec, License, ProviderKind, RemoteTrack, de_flex_string, nonempty, secs_to_ms,
};
use crate::source::{Source, expect_provider};

const PROVIDER: ProviderKind = ProviderKind::Jamendo;
const API_BASE: &str = "https://api.jamendo.com";
const TRACKS_PATH: &str = "/v3.0/tracks/";
/// Appended raw: the server expects a literal `+` between include values.
const INCLUDE_RAW: &str = "&include=licenses+musicinfo";
/// Polite default, well below Jamendo's documented limits.
const MAX_REQUESTS_PER_SEC: usize = 5;

#[derive(Clone)]
pub struct JamendoConfig {
    /// Jamendo developer client id. Empty disables the source.
    pub client_id: String,
}

impl fmt::Debug for JamendoConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JamendoConfig")
            .field("client_id", &"<redacted>")
            .finish()
    }
}

/// Jamendo client.
pub struct Jamendo {
    client_id: String,
    http: HttpClient,
    limiter: RateLimiter,
}

impl fmt::Debug for Jamendo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Jamendo")
            .field("enabled", &self.is_enabled())
            .finish_non_exhaustive()
    }
}

impl Jamendo {
    pub fn new(cfg: JamendoConfig) -> Self {
        Self {
            client_id: cfg.client_id.trim().to_string(),
            http: HttpClient::new(),
            limiter: RateLimiter::new(MAX_REQUESTS_PER_SEC, Duration::from_secs(1)),
        }
    }

    /// False when no client id is configured; every call then fails with `Disabled`.
    pub fn is_enabled(&self) -> bool {
        !self.client_id.is_empty()
    }

    fn ensure_enabled(&self) -> Result<()> {
        if self.is_enabled() {
            Ok(())
        } else {
            Err(SourceError::Disabled {
                provider: PROVIDER,
                reason: "client_id is not configured",
            })
        }
    }

    fn fetch(&self, extra: &[(&str, &str)]) -> Result<Vec<JTrack>> {
        self.ensure_enabled()?;
        let mut params: Vec<(&str, &str)> = vec![
            ("client_id", self.client_id.as_str()),
            ("format", "json"),
            ("audioformat", "mp32"),
        ];
        params.extend_from_slice(extra);
        let url = format!("{}{INCLUDE_RAW}", build_url(API_BASE, TRACKS_PATH, &params));
        let reply = self.http.get(Some(&self.limiter), &url)?;
        if !reply.is_success() {
            return Err(SourceError::Http {
                provider: PROVIDER,
                status: reply.status,
            });
        }
        parse_tracks(&reply.body)
    }

    /// Re-queries one track so that stream and download URLs and the download flag are current.
    fn fresh(&self, t: &RemoteTrack) -> Result<JTrack> {
        self.fetch(&[("id", t.remote_id.as_str())])?
            .into_iter()
            .find(|j| j.id == t.remote_id)
            .ok_or_else(|| SourceError::Unavailable {
                provider: PROVIDER,
                reason: "track not found".into(),
            })
    }
}

impl Source for Jamendo {
    fn kind(&self) -> ProviderKind {
        PROVIDER
    }

    fn search(&self, query: &str, limit: usize) -> Result<Vec<RemoteTrack>> {
        self.ensure_enabled()?;
        let q = query.trim();
        if q.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let n = limit.min(200).to_string();
        let tracks = self.fetch(&[("search", q), ("limit", n.as_str())])?;
        Ok(tracks.into_iter().map(to_remote).collect())
    }

    fn resolve_stream(&self, t: &RemoteTrack) -> Result<DownloadSpec> {
        expect_provider(t, PROVIDER)?;
        if !t.actions.stream {
            return Err(SourceError::NotAllowed("stream is not allowed for this track".into()));
        }
        let j = self.fresh(t)?;
        let url = nonempty(j.audio)
            .ok_or_else(|| SourceError::NotAllowed("Jamendo returned no stream URL".into()))?;
        Ok(DownloadSpec {
            url,
            headers: Vec::new(),
            ext: "mp3".into(),
            expected_size: None,
            supports_range: false,
            layout: Default::default(),
        })
    }

    fn resolve_download(&self, t: &RemoteTrack) -> Result<DownloadSpec> {
        expect_provider(t, PROVIDER)?;
        if !t.actions.download {
            return Err(SourceError::NotAllowed("download is not allowed for this track".into()));
        }
        let j = self.fresh(t)?;
        if j.audiodownload_allowed != Some(true) {
            return Err(SourceError::NotAllowed(
                "Jamendo no longer allows download for this track".into(),
            ));
        }
        let url = nonempty(j.audiodownload)
            .ok_or_else(|| SourceError::NotAllowed("Jamendo returned no download URL".into()))?;
        Ok(DownloadSpec {
            url,
            headers: Vec::new(),
            ext: "mp3".into(),
            expected_size: None,
            supports_range: false,
            layout: Default::default(),
        })
    }
}

#[derive(Deserialize)]
struct Envelope {
    headers: Headers,
    #[serde(default)]
    results: Vec<JTrack>,
}

#[derive(Deserialize)]
struct Headers {
    status: String,
    #[serde(default)]
    code: Option<i64>,
    #[serde(default)]
    error_message: Option<String>,
}

/// One track from `results[]`, reduced to the fields we use.
#[derive(Deserialize)]
pub(crate) struct JTrack {
    #[serde(deserialize_with = "de_flex_string")]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    artist_name: Option<String>,
    #[serde(default)]
    album_name: Option<String>,
    #[serde(default)]
    audio: Option<String>,
    #[serde(default)]
    audiodownload: Option<String>,
    #[serde(default)]
    audiodownload_allowed: Option<bool>,
    #[serde(default)]
    license_ccurl: Option<String>,
    #[serde(default)]
    shareurl: Option<String>,
    #[serde(default)]
    album_image: Option<String>,
    #[serde(default)]
    image: Option<String>,
}

/// Parses a tracks response. A non-success header becomes an API error.
pub(crate) fn parse_tracks(body: &str) -> Result<Vec<JTrack>> {
    let env: Envelope = serde_json::from_str(body)?;
    if env.headers.status != "success" {
        return Err(SourceError::Api {
            provider: PROVIDER,
            code: env.headers.code,
            message: env
                .headers
                .error_message
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "request failed".into()),
        });
    }
    // Трек без названия или без ссылок (ни потока, ни страницы) не показываем.
    let blank = |s: &Option<String>| s.as_deref().is_none_or(|v| v.trim().is_empty());
    let mut results = env.results;
    results.retain(|j| !j.name.trim().is_empty() && !(blank(&j.audio) && blank(&j.shareurl)));
    Ok(results)
}

/// Maps a Jamendo track to the common model and computes its actions.
pub(crate) fn to_remote(j: JTrack) -> RemoteTrack {
    let artist = nonempty(j.artist_name).map(|a| decode_entities(&a)).unwrap_or_default();
    let license = match nonempty(j.license_ccurl) {
        Some(url) => {
            let mut lic = license_from_url(&url);
            lic.attribution = attribution(&artist, lic.name.as_deref());
            lic
        }
        None => License::default(),
    };
    let stream = j.audio.as_deref().is_some_and(|s| !s.is_empty());
    let download = j.audiodownload_allowed == Some(true)
        && j.audiodownload.as_deref().is_some_and(|s| !s.is_empty());
    let page_url = nonempty(j.shareurl);
    RemoteTrack {
        provider: PROVIDER,
        remote_id: j.id,
        title: decode_entities(&j.name),
        artist,
        album: nonempty(j.album_name).map(|a| decode_entities(&a)),
        duration_ms: j.duration.and_then(secs_to_ms),
        isrc: None,
        cover_url: nonempty(j.album_image).or_else(|| nonempty(j.image)),
        format: Some("mp3".into()),
        bitrate_kbps: None,
        license,
        actions: Actions {
            stream,
            download,
            open_source_page: page_url.is_some(),
        },
        page_url,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::license::name_from_url;

    const SEARCH_OK: &str = r#"{
        "headers": {"status":"success","code":0,"error_message":"","warnings":"","results_count":2},
        "results": [
          {"id":"1234567","name":"Morning Light","duration":187,"artist_name":"Lena Vox",
           "artist_id":"55","album_name":"Dawn Sessions","audio":"https://prod-1.storage.jamendo.com/?trackid=1234567&format=mp32",
           "audiodownload":"https://mp3d.jamendo.com/download/track/1234567/mp32/",
           "audiodownload_allowed":true,"license_ccurl":"https://creativecommons.org/licenses/by-nc-sa/3.0/",
           "shareurl":"https://www.jamendo.com/track/1234567/morning-light",
           "album_image":"https://usercontent.jamendo.com/?type=album&id=9&width=300",
           "image":"https://usercontent.jamendo.com/?type=track&id=1234567&width=300"},
          {"id":2222,"name":"Locked","duration":60,"artist_name":"Dee","audio":"https://x/a",
           "audiodownload":"https://x/d","audiodownload_allowed":false,
           "license_ccurl":"https://creativecommons.org/licenses/by/4.0/","shareurl":"https://www.jamendo.com/track/2222"}
        ]}"#;

    #[test]
    fn blank_name_or_no_links_is_dropped() {
        let body = r#"{
            "headers": {"status":"success","code":0,"error_message":"","warnings":"","results_count":3},
            "results": [
              {"id":"1","name":"   ","audio":"https://a","audiodownload_allowed":false},
              {"id":"2","name":"No links","audio":"","shareurl":""},
              {"id":"3","name":"Kept","audio":"","shareurl":"https://www.jamendo.com/track/3"}
            ]}"#;
        let tracks = parse_tracks(body).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].name, "Kept");
    }

    #[test]
    fn parses_search_fixture() {
        let tracks = parse_tracks(SEARCH_OK).unwrap();
        assert_eq!(tracks.len(), 2);
        let first = to_remote(tracks.into_iter().next().unwrap());
        assert_eq!(first.provider, ProviderKind::Jamendo);
        assert_eq!(first.remote_id, "1234567");
        assert_eq!(first.title, "Morning Light");
        assert_eq!(first.artist, "Lena Vox");
        assert_eq!(first.album.as_deref(), Some("Dawn Sessions"));
        assert_eq!(first.duration_ms, Some(187_000));
        assert_eq!(first.format.as_deref(), Some("mp3"));
        assert_eq!(first.license.name.as_deref(), Some("CC BY-NC-SA 3.0"));
        assert_eq!(
            first.license.attribution.as_deref(),
            Some("Lena Vox, CC BY-NC-SA 3.0")
        );
        assert_eq!(
            first.page_url.as_deref(),
            Some("https://www.jamendo.com/track/1234567/morning-light")
        );
        assert!(first.cover_url.unwrap().contains("album"));
    }

    #[test]
    fn numeric_id_and_license_from_fixture() {
        let second = to_remote(parse_tracks(SEARCH_OK).unwrap().remove(1));
        assert_eq!(second.remote_id, "2222");
        assert_eq!(second.license.name.as_deref(), Some("CC BY 4.0"));
    }

    #[test]
    fn download_flag_follows_audiodownload_allowed() {
        // (audiodownload_allowed, audiodownload present, audio present) -> (stream, download)
        let cases = [
            (Some(true), true, true, true, true),
            (Some(false), true, true, true, false),
            (None, true, true, true, false),
            (Some(true), false, true, true, false),
            (Some(true), true, false, false, true),
        ];
        for (allowed, has_dl, has_audio, want_stream, want_dl) in cases {
            let j = JTrack {
                id: "1".into(),
                name: "n".into(),
                duration: Some(10.0),
                artist_name: Some("a".into()),
                album_name: None,
                audio: has_audio.then(|| "https://a".to_string()),
                audiodownload: has_dl.then(|| "https://d".to_string()),
                audiodownload_allowed: allowed,
                license_ccurl: None,
                shareurl: None,
                album_image: None,
                image: None,
            };
            let t = to_remote(j);
            assert_eq!(t.actions.stream, want_stream, "allowed={allowed:?} dl={has_dl} audio={has_audio}");
            assert_eq!(t.actions.download, want_dl, "allowed={allowed:?} dl={has_dl} audio={has_audio}");
            assert!(!t.actions.open_source_page);
        }
    }

    #[test]
    fn error_envelope_is_api_error() {
        let err = parse_tracks(
            r#"{"headers":{"status":"error","code":5,"error_message":"invalid client_id"},"results":[]}"#,
        )
        .err()
        .unwrap();
        match err {
            SourceError::Api { code, message, .. } => {
                assert_eq!(code, Some(5));
                assert_eq!(message, "invalid client_id");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn disabled_without_client_id() {
        let j = Jamendo::new(JamendoConfig { client_id: "  ".into() });
        assert!(!j.is_enabled());
        assert!(matches!(j.search("rock", 5), Err(SourceError::Disabled { .. })));
    }

    #[test]
    fn config_debug_hides_client_id() {
        let cfg = JamendoConfig { client_id: "abc123secret".into() };
        assert!(!format!("{cfg:?}").contains("abc123secret"));
    }

    #[test]
    fn name_helper_is_reused() {
        assert_eq!(
            name_from_url("https://creativecommons.org/licenses/by/3.0/").as_deref(),
            Some("CC BY 3.0")
        );
    }
}
