//! Subsonic / Navidrome client for the user's own server (REST API, protocol 1.16.1).
//!
//! Auth: `t = md5(password + salt)` with a fresh random `s = salt` per request. The
//! password itself is never placed in a URL. Stream and download URLs therefore carry the
//! salted token, which is the protocol's normal form.

use std::fmt;

use md5::{Digest, Md5};
use serde::Deserialize;

use crate::error::{Result, SourceError};
use crate::http::{HttpClient, build_url};
use crate::model::{Actions, DownloadSpec, License, ProviderKind, RemoteTrack, de_flex_string};
use crate::source::{Source, expect_provider};

const API_VERSION: &str = "1.16.1";
const CLIENT_NAME: &str = "Phonotheque";
const PROVIDER: ProviderKind = ProviderKind::Subsonic;

/// Connection settings for one Subsonic-compatible server.
#[derive(Clone)]
pub struct SubsonicConfig {
    /// Server root, e.g. `https://music.example.net`. A trailing slash is tolerated.
    pub base_url: String,
    pub username: String,
    pub password: String,
}

impl fmt::Debug for SubsonicConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubsonicConfig")
            .field("base_url", &self.base_url)
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// Optional transcoding parameters for `stream.view`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamOptions {
    pub max_bitrate_kbps: Option<u32>,
    /// Target container, e.g. `mp3` or `ogg`. The server transcodes when it differs.
    pub format: Option<String>,
}

/// Client for one Subsonic / Navidrome server.
pub struct Subsonic {
    base: String,
    username: String,
    password: String,
    http: HttpClient,
}

impl fmt::Debug for Subsonic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Subsonic")
            .field("base", &self.base)
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

impl Subsonic {
    pub fn new(cfg: SubsonicConfig) -> Result<Self> {
        let base = cfg.base_url.trim().trim_end_matches('/').to_string();
        if !(base.starts_with("https://") || base.starts_with("http://")) {
            return Err(SourceError::InvalidArgument(
                "Subsonic base_url must start with http:// or https://".into(),
            ));
        }
        if cfg.username.is_empty() || cfg.password.is_empty() {
            return Err(SourceError::InvalidArgument(
                "Subsonic username and password are required".into(),
            ));
        }
        Ok(Self {
            base,
            username: cfg.username,
            password: cfg.password,
            http: HttpClient::new(),
        })
    }

    /// `ping.view`: checks the URL and the credentials.
    pub fn ping(&self) -> Result<()> {
        self.call("ping", &[]).map(|_| ())
    }

    /// `getSong.view` for one song id.
    pub fn get_song(&self, id: &str) -> Result<RemoteTrack> {
        let body = self.call("getSong", &[("id", id)])?;
        let song = body
            .song
            .ok_or_else(|| SourceError::Parse("getSong: no song in response".into()))?;
        self.to_track(song)
    }

    /// Stream URL with optional transcoding. `Source::resolve_stream` uses the defaults.
    pub fn resolve_stream_with(&self, t: &RemoteTrack, opts: &StreamOptions) -> Result<DownloadSpec> {
        expect_provider(t, PROVIDER)?;
        if !t.actions.stream {
            return Err(SourceError::NotAllowed("stream is not allowed for this track".into()));
        }
        let bitrate = opts.max_bitrate_kbps.map(|b| b.to_string());
        let mut extra: Vec<(&str, &str)> = vec![("id", t.remote_id.as_str())];
        if let Some(b) = bitrate.as_deref() {
            extra.push(("maxBitRate", b));
        }
        if let Some(f) = opts.format.as_deref() {
            extra.push(("format", f));
        }
        let url = self.signed_url("stream", &extra)?;
        let ext = opts
            .format
            .clone()
            .or_else(|| t.format.clone())
            .unwrap_or_else(|| "bin".to_string());
        Ok(DownloadSpec {
            url,
            headers: Vec::new(),
            ext,
            expected_size: None,
            supports_range: true,
            layout: Default::default(),
        })
    }

    fn to_track(&self, s: Song) -> Result<RemoteTrack> {
        let cover_url = match s.cover_art.as_deref().filter(|c| !c.is_empty()) {
            Some(c) => Some(self.signed_url("getCoverArt", &[("id", c)])?),
            None => None,
        };
        Ok(RemoteTrack {
            provider: PROVIDER,
            remote_id: s.id,
            title: s.title.unwrap_or_default(),
            artist: s.artist.unwrap_or_default(),
            album: s.album.filter(|a| !a.is_empty()),
            duration_ms: s.duration.map(|d| d.saturating_mul(1000)),
            isrc: None,
            cover_url,
            format: s.suffix.filter(|f| !f.is_empty()),
            bitrate_kbps: s.bit_rate,
            // The user's own server: no third-party license applies.
            license: License::default(),
            actions: Actions {
                stream: true,
                download: true,
                open_source_page: false,
            },
            page_url: None,
        })
    }

    /// Calls an API endpoint and returns the parsed `subsonic-response` body.
    fn call(&self, endpoint: &str, extra: &[(&str, &str)]) -> Result<Body> {
        let url = self.signed_url(endpoint, extra)?;
        let reply = self.http.get(None, &url)?;
        if !reply.is_success() {
            return Err(SourceError::Http {
                provider: PROVIDER,
                status: reply.status,
            });
        }
        parse_response(&reply.body)
    }

    /// `base/rest/{endpoint}.view?u=..&t=..&s=..&v=..&c=..&f=json&extra...`
    fn signed_url(&self, endpoint: &str, extra: &[(&str, &str)]) -> Result<String> {
        let salt = random_salt()?;
        let token = token(&self.password, &salt);
        let mut params: Vec<(&str, &str)> = vec![
            ("u", self.username.as_str()),
            ("t", token.as_str()),
            ("s", salt.as_str()),
            ("v", API_VERSION),
            ("c", CLIENT_NAME),
            ("f", "json"),
        ];
        params.extend_from_slice(extra);
        Ok(build_url(&self.base, &format!("/rest/{endpoint}.view"), &params))
    }
}

impl Source for Subsonic {
    fn kind(&self) -> ProviderKind {
        PROVIDER
    }

    fn search(&self, query: &str, limit: usize) -> Result<Vec<RemoteTrack>> {
        let q = query.trim();
        if q.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let count = limit.min(500).to_string();
        let body = self.call(
            "search3",
            &[
                ("query", q),
                ("songCount", count.as_str()),
                ("artistCount", "0"),
                ("albumCount", "0"),
            ],
        )?;
        let songs = body.search.map(|r| r.song).unwrap_or_default();
        songs.into_iter().map(|s| self.to_track(s)).collect()
    }

    fn resolve_stream(&self, t: &RemoteTrack) -> Result<DownloadSpec> {
        self.resolve_stream_with(t, &StreamOptions::default())
    }

    fn resolve_download(&self, t: &RemoteTrack) -> Result<DownloadSpec> {
        expect_provider(t, PROVIDER)?;
        if !t.actions.download {
            return Err(SourceError::NotAllowed("download is not allowed for this track".into()));
        }
        let url = self.signed_url("download", &[("id", t.remote_id.as_str())])?;
        Ok(DownloadSpec {
            url,
            headers: Vec::new(),
            ext: t.format.clone().unwrap_or_else(|| "bin".to_string()),
            expected_size: None,
            supports_range: true,
            layout: Default::default(),
        })
    }
}

/// `t = hex(md5(password + salt))`, as specified by the Subsonic API.
pub(crate) fn token(password: &str, salt: &str) -> String {
    let digest = Md5::digest(format!("{password}{salt}").as_bytes());
    format!("{digest:x}")
}

/// 8 random bytes as 16 hex characters.
fn random_salt() -> Result<String> {
    let mut buf = [0u8; 8];
    getrandom::getrandom(&mut buf).map_err(|e| SourceError::Random(e.to_string()))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// Parses a `subsonic-response` envelope and maps `status="failed"` to an API error.
pub(crate) fn parse_response(body: &str) -> Result<Body> {
    let env: Envelope = serde_json::from_str(body)?;
    let inner = env.response;
    if inner.status != "ok" {
        let (code, message) = match inner.error {
            Some(e) => (Some(e.code), e.message),
            None => (None, "request failed".to_string()),
        };
        return Err(SourceError::Api {
            provider: PROVIDER,
            code,
            message,
        });
    }
    Ok(inner)
}

#[derive(Deserialize)]
pub(crate) struct Envelope {
    #[serde(rename = "subsonic-response")]
    response: Body,
}

#[derive(Deserialize)]
pub(crate) struct Body {
    status: String,
    #[serde(default)]
    error: Option<ApiError>,
    #[serde(default, rename = "searchResult3")]
    search: Option<SearchResult>,
    #[serde(default)]
    song: Option<Song>,
}

#[derive(Deserialize)]
struct ApiError {
    code: i64,
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct SearchResult {
    #[serde(default)]
    song: Vec<Song>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Song {
    #[serde(deserialize_with = "de_flex_string")]
    id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    artist: Option<String>,
    #[serde(default)]
    album: Option<String>,
    /// Seconds.
    #[serde(default)]
    duration: Option<u64>,
    /// kbps.
    #[serde(default)]
    bit_rate: Option<u32>,
    #[serde(default)]
    suffix: Option<String>,
    #[serde(default)]
    cover_art: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWORD: &str = "p4ss-Phrase-XYZ";

    #[test]
    fn token_matches_protocol_example() {
        // Example from the Subsonic API documentation: password "sesame", salt "c19b2d".
        assert_eq!(token("sesame", "c19b2d"), "26719a1196d2a940705a59634eb18eab");
    }

    #[test]
    fn signed_url_never_contains_password() {
        let client = Subsonic::new(SubsonicConfig {
            base_url: "https://music.example.net/".into(),
            username: "alice".into(),
            password: PASSWORD.into(),
        })
        .unwrap();
        let url = client.signed_url("ping", &[]).unwrap();
        assert!(url.starts_with("https://music.example.net/rest/ping.view?"), "{url}");
        assert!(!url.contains(PASSWORD), "password leaked into URL: {url}");
        assert!(!url.contains("p4ss"), "password fragment leaked: {url}");
        for key in ["u=alice", "t=", "s=", "v=1.16.1", "c=Phonotheque", "f=json"] {
            assert!(url.contains(key), "missing {key} in {url}");
        }
        assert!(!url.contains("p="), "plain password parameter present: {url}");
    }

    #[test]
    fn salts_differ_between_requests() {
        let a = random_salt().unwrap();
        let b = random_salt().unwrap();
        assert_eq!(a.len(), 16);
        assert_ne!(a, b);
    }

    #[test]
    fn config_debug_hides_password() {
        let cfg = SubsonicConfig {
            base_url: "https://x".into(),
            username: "u".into(),
            password: PASSWORD.into(),
        };
        assert!(!format!("{cfg:?}").contains(PASSWORD));
    }

    #[test]
    fn rejects_bad_config() {
        let bad_url = SubsonicConfig {
            base_url: "ftp://x".into(),
            username: "u".into(),
            password: "p".into(),
        };
        assert!(matches!(Subsonic::new(bad_url), Err(SourceError::InvalidArgument(_))));
        let no_pw = SubsonicConfig {
            base_url: "https://x".into(),
            username: "u".into(),
            password: String::new(),
        };
        assert!(matches!(Subsonic::new(no_pw), Err(SourceError::InvalidArgument(_))));
    }

    #[test]
    fn parses_search3_fixture() {
        let body = r#"{"subsonic-response":{"status":"ok","version":"1.16.1",
            "searchResult3":{"song":[
              {"id":"101","parent":"9","title":"Night Drive","album":"Neon","artist":"Ana",
               "duration":215,"bitRate":320,"suffix":"flac","coverArt":"al-9","size":1234,
               "contentType":"audio/flac","isDir":false,"type":"music"},
              {"id":102,"title":"Bare","duration":61}
            ]}}}"#;
        let body = parse_response(body).unwrap();
        let songs = body.search.unwrap().song;
        assert_eq!(songs.len(), 2);
        let client = Subsonic::new(SubsonicConfig {
            base_url: "https://music.example.net".into(),
            username: "alice".into(),
            password: PASSWORD.into(),
        })
        .unwrap();
        let first = client.to_track(songs.into_iter().next().unwrap()).unwrap();
        assert_eq!(first.provider, ProviderKind::Subsonic);
        assert_eq!(first.remote_id, "101");
        assert_eq!(first.title, "Night Drive");
        assert_eq!(first.artist, "Ana");
        assert_eq!(first.album.as_deref(), Some("Neon"));
        assert_eq!(first.duration_ms, Some(215_000));
        assert_eq!(first.bitrate_kbps, Some(320));
        assert_eq!(first.format.as_deref(), Some("flac"));
        assert!(first.cover_url.unwrap().contains("getCoverArt.view"));
        assert_eq!(
            first.actions,
            Actions { stream: true, download: true, open_source_page: false }
        );
    }

    #[test]
    fn numeric_song_id_is_accepted() {
        let body = parse_response(
            r#"{"subsonic-response":{"status":"ok","song":{"id":7,"title":"T"}}}"#,
        )
        .unwrap();
        assert_eq!(body.song.unwrap().id, "7");
    }

    #[test]
    fn failed_envelope_becomes_api_error() {
        let err = parse_response(
            r#"{"subsonic-response":{"status":"failed","version":"1.16.1",
                "error":{"code":40,"message":"Wrong username or password."}}}"#,
        )
        .err()
        .unwrap();
        match err {
            SourceError::Api { provider, code, message } => {
                assert_eq!(provider, ProviderKind::Subsonic);
                assert_eq!(code, Some(40));
                assert_eq!(message, "Wrong username or password.");
            }
            other => panic!("unexpected error {other:?}"),
        }
    }

    #[test]
    fn empty_search_result_is_empty() {
        let body = parse_response(r#"{"subsonic-response":{"status":"ok","searchResult3":{}}}"#)
            .unwrap();
        assert!(body.search.unwrap().song.is_empty());
    }

    #[test]
    fn download_refused_without_action() {
        let client = Subsonic::new(SubsonicConfig {
            base_url: "https://music.example.net".into(),
            username: "alice".into(),
            password: PASSWORD.into(),
        })
        .unwrap();
        let track = RemoteTrack {
            provider: PROVIDER,
            remote_id: "1".into(),
            title: String::new(),
            artist: String::new(),
            album: None,
            duration_ms: None,
            isrc: None,
            cover_url: None,
            format: None,
            bitrate_kbps: None,
            license: License::default(),
            actions: Actions::default(),
            page_url: None,
        };
        assert!(matches!(client.resolve_download(&track), Err(SourceError::NotAllowed(_))));
        assert!(matches!(client.resolve_stream(&track), Err(SourceError::NotAllowed(_))));
    }
}
