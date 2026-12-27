//! Audius client. Discovery hosts come from `https://api.audius.co`. One host is cached and
//! used for every call. On a transport error, 429 or 5xx the client fails over to the next host.
//!
//! Rules:
//! - stream: allowed unless the track says `is_streamable == false`. Audius only offers public
//!   streams, and the spec allows streaming when the license is unknown.
//! - download: only when `is_downloadable == true` AND the license is a recognised open licence
//!   (Creative Commons or Public Domain). Unknown license means stream only.

use std::fmt;
use std::sync::Mutex;
use std::time::Duration;

use metadata::RateLimiter;
use serde::Deserialize;
use serde_json::Value;

use crate::error::{Result, SourceError};
use crate::http::{HttpClient, build_url, encode_path};
use crate::license::{attribution, is_open_license_url, license_from_url};
use crate::model::{
    Actions, DownloadSpec, License, ProviderKind, RemoteTrack, de_flex_string, nonempty, secs_to_ms,
};
use crate::source::{Source, expect_provider};

const PROVIDER: ProviderKind = ProviderKind::Audius;
const DISCOVERY_URL: &str = "https://api.audius.co";
const APP_NAME: &str = "Phonotheque";
const MAX_REQUESTS_PER_SEC: usize = 5;

#[derive(Default)]
struct Pool {
    hosts: Vec<String>,
    current: usize,
}

/// Audius client. Needs no configuration.
pub struct Audius {
    http: HttpClient,
    limiter: RateLimiter,
    pool: Mutex<Pool>,
}

impl fmt::Debug for Audius {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Audius").finish_non_exhaustive()
    }
}

impl Default for Audius {
    fn default() -> Self {
        Self::new()
    }
}

impl Audius {
    pub fn new() -> Self {
        Self {
            http: HttpClient::new(),
            limiter: RateLimiter::new(MAX_REQUESTS_PER_SEC, Duration::from_secs(1)),
            pool: Mutex::new(Pool::default()),
        }
    }

    fn lock_pool(&self) -> std::sync::MutexGuard<'_, Pool> {
        self.pool.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns the cached host, discovering the list on first use.
    fn current_host(&self) -> Result<String> {
        {
            let pool = self.lock_pool();
            if let Some(h) = pool.hosts.get(pool.current) {
                return Ok(h.clone());
            }
        }
        let hosts = self.discover()?;
        let mut pool = self.lock_pool();
        if pool.hosts.is_empty() {
            pool.hosts = hosts;
            pool.current = 0;
        }
        Ok(pool.hosts[pool.current].clone())
    }

    /// Moves to the next host, but only if `failed` is still the current one.
    fn fail_over(&self, failed: &str) {
        let mut pool = self.lock_pool();
        let len = pool.hosts.len();
        if len > 1 && pool.hosts.get(pool.current).map(String::as_str) == Some(failed) {
            pool.current = (pool.current + 1) % len;
        }
    }

    fn pool_len(&self) -> usize {
        self.lock_pool().hosts.len()
    }

    fn discover(&self) -> Result<Vec<String>> {
        let url = build_url(DISCOVERY_URL, "", &[("app_name", APP_NAME)]);
        let reply = self.http.get(Some(&self.limiter), &url)?;
        if !reply.is_success() {
            return Err(SourceError::Unavailable {
                provider: PROVIDER,
                reason: format!("discovery returned HTTP {}", reply.status),
            });
        }
        let hosts = parse_hosts(&reply.body)?;
        if hosts.is_empty() {
            return Err(SourceError::Unavailable {
                provider: PROVIDER,
                reason: "discovery returned no https hosts".into(),
            });
        }
        Ok(hosts)
    }

    /// GET `{host}{path}` with `app_name`, failing over across hosts on transient errors.
    fn get_json(&self, path: &str, params: &[(&str, &str)]) -> Result<Value> {
        let attempts = {
            self.current_host()?;
            self.pool_len()
        };
        let mut last_reason = String::from("no discovery hosts");
        for _ in 0..attempts {
            let host = self.current_host()?;
            let mut all: Vec<(&str, &str)> = params.to_vec();
            all.push(("app_name", APP_NAME));
            let url = build_url(&host, path, &all);
            match self.http.get(Some(&self.limiter), &url) {
                Ok(reply) if reply.is_success() => return Ok(serde_json::from_str(&reply.body)?),
                Ok(reply) if reply.status == 429 || reply.status >= 500 => {
                    last_reason = format!("{host} returned HTTP {}", reply.status);
                    self.fail_over(&host);
                }
                Ok(reply) => {
                    return Err(SourceError::Api {
                        provider: PROVIDER,
                        code: Some(i64::from(reply.status)),
                        message: error_message(&reply.body)
                            .unwrap_or_else(|| format!("HTTP {}", reply.status)),
                    });
                }
                Err(e) => {
                    last_reason = format!("{host}: {e}");
                    self.fail_over(&host);
                }
            }
        }
        Err(SourceError::Unavailable {
            provider: PROVIDER,
            reason: last_reason,
        })
    }

    fn stream_or_download_spec(&self, t: &RemoteTrack, kind: &str) -> Result<DownloadSpec> {
        let host = self.current_host()?;
        let path = format!("/v1/tracks/{}/{kind}", encode_path(&t.remote_id));
        Ok(DownloadSpec {
            url: build_url(&host, &path, &[("app_name", APP_NAME)]),
            headers: Vec::new(),
            // Audius serves MP3 for streams. Originals can differ; the caller should trust the
            // response Content-Type when the download finishes.
            ext: "mp3".into(),
            expected_size: None,
            supports_range: false,
            layout: Default::default(),
        })
    }
}

impl Source for Audius {
    fn kind(&self) -> ProviderKind {
        PROVIDER
    }

    fn search(&self, query: &str, limit: usize) -> Result<Vec<RemoteTrack>> {
        let q = query.trim();
        if q.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let n = limit.min(100).to_string();
        let value = self.get_json("/v1/tracks/search", &[("query", q), ("limit", n.as_str())])?;
        let env: Envelope = serde_json::from_value(value)?;
        Ok(env.data.into_iter().map(to_remote).collect())
    }

    fn resolve_stream(&self, t: &RemoteTrack) -> Result<DownloadSpec> {
        expect_provider(t, PROVIDER)?;
        if !t.actions.stream {
            return Err(SourceError::NotAllowed("stream is not allowed for this track".into()));
        }
        self.stream_or_download_spec(t, "stream")
    }

    fn resolve_download(&self, t: &RemoteTrack) -> Result<DownloadSpec> {
        expect_provider(t, PROVIDER)?;
        if !t.actions.download {
            return Err(SourceError::NotAllowed(
                "download needs is_downloadable and an open licence".into(),
            ));
        }
        self.stream_or_download_spec(t, "download")
    }
}

/// Parses the discovery response `{"data": ["https://...", ...]}`. Keeps https hosts only.
pub(crate) fn parse_hosts(body: &str) -> Result<Vec<String>> {
    let v: Value = serde_json::from_str(body)?;
    let hosts = v
        .get("data")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().trim_end_matches('/').to_string())
                .filter(|s| s.starts_with("https://") && s.len() > "https://".len())
                .collect()
        })
        .unwrap_or_default();
    Ok(hosts)
}

/// Pulls `error` out of an Audius error body, if present.
fn error_message(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    v.get("error").and_then(Value::as_str).map(str::to_string)
}

#[derive(Deserialize)]
struct Envelope {
    #[serde(default)]
    data: Vec<AudiusTrack>,
}

#[derive(Deserialize)]
pub(crate) struct AudiusTrack {
    #[serde(deserialize_with = "de_flex_string")]
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    user: Option<AudiusUser>,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    permalink: Option<String>,
    #[serde(default)]
    artwork: Option<Artwork>,
    #[serde(default)]
    is_downloadable: Option<bool>,
    #[serde(default)]
    is_streamable: Option<bool>,
    #[serde(default)]
    license: Option<String>,
    #[serde(default)]
    ddex_license: Option<String>,
}

#[derive(Deserialize)]
struct AudiusUser {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    handle: Option<String>,
}

#[derive(Deserialize)]
struct Artwork {
    #[serde(rename = "480x480", default)]
    large: Option<String>,
    #[serde(rename = "150x150", default)]
    small: Option<String>,
}

/// Maps the `license` (or `ddex_license`) text to a licence record and an "open" flag.
///
/// Open means Creative Commons or Public Domain. Anything else, including unknown text,
/// is not open.
pub(crate) fn audius_license(license: Option<&str>, ddex: Option<&str>) -> (License, bool) {
    let Some(raw) = nonempty(license.map(str::to_string))
        .or_else(|| nonempty(ddex.map(str::to_string)))
        .map(|s| s.trim().to_string())
    else {
        return (License::default(), false);
    };

    if raw.starts_with("http://") || raw.starts_with("https://") {
        return (license_from_url(&raw), is_open_license_url(&raw));
    }

    let up = raw.to_ascii_uppercase();
    if up == "CC0" || up.starts_with("CC0 ") {
        let lic = License {
            url: Some("https://creativecommons.org/publicdomain/zero/1.0/".into()),
            name: Some("CC0 1.0".into()),
            attribution: None,
        };
        return (lic, true);
    }
    let plain = |name: String| License {
        url: None,
        name: Some(name),
        attribution: None,
    };
    // «CC - All Rights Reserved» начинается с «CC», но это не открытая лицензия.
    let reserved = up.contains("ALL RIGHTS RESERVED");
    if !reserved && (up == "CC" || up.starts_with("CC ") || up.starts_with("CC-")) {
        return (plain(raw), true);
    }
    if up.starts_with("PUBLIC DOMAIN") {
        return (plain(raw), true);
    }
    (plain(raw), false)
}

/// Maps an Audius track to the common model and computes its actions.
pub(crate) fn to_remote(t: AudiusTrack) -> RemoteTrack {
    let artist = t
        .user
        .as_ref()
        .and_then(|u| nonempty(u.name.clone()).or_else(|| nonempty(u.handle.clone())))
        .unwrap_or_default();
    let (mut license, open) = audius_license(t.license.as_deref(), t.ddex_license.as_deref());
    if open {
        license.attribution = attribution(&artist, license.name.as_deref());
    }
    let page_url = t
        .permalink
        .as_deref()
        .filter(|p| p.starts_with('/'))
        .map(|p| format!("https://audius.co{p}"));
    let cover_url = t
        .artwork
        .as_ref()
        .and_then(|a| nonempty(a.large.clone()).or_else(|| nonempty(a.small.clone())));
    RemoteTrack {
        provider: PROVIDER,
        remote_id: t.id,
        title: t.title,
        artist,
        album: None,
        duration_ms: t.duration.and_then(secs_to_ms),
        isrc: None,
        cover_url,
        format: None,
        bitrate_kbps: None,
        license,
        actions: Actions {
            stream: t.is_streamable != Some(false),
            download: t.is_downloadable == Some(true) && open,
            open_source_page: page_url.is_some(),
        },
        page_url,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEARCH: &str = r#"{
        "data": [
          {"id":"D7KyD","title":"Glass Harbour","user":{"name":"Sol Reyes","handle":"solreyes"},
           "duration":198,"permalink":"/solreyes/glass-harbour","genre":"Electronic",
           "artwork":{"150x150":"https://a/150.jpg","480x480":"https://a/480.jpg"},
           "is_streamable":true,"is_downloadable":true,"license":"CC BY-SA"},
          {"id":"Bx9Lm","title":"Closed Demo","user":{"name":"Kim","handle":"kim"},"duration":75,
           "permalink":"/kim/closed-demo","artwork":null,"is_streamable":true,
           "is_downloadable":false,"license":"CC BY"},
          {"id":"Qp2Wz","title":"Locked","user":{"name":null,"handle":"lk"},"duration":30,
           "permalink":"/lk/locked","is_streamable":true,"is_downloadable":true,
           "license":"All Rights Reserved"}
        ]}"#;

    #[test]
    fn parses_search_fixture() {
        let env: Envelope = serde_json::from_str(SEARCH).unwrap();
        let tracks: Vec<RemoteTrack> = env.data.into_iter().map(to_remote).collect();
        assert_eq!(tracks.len(), 3);
        let first = &tracks[0];
        assert_eq!(first.provider, ProviderKind::Audius);
        assert_eq!(first.remote_id, "D7KyD");
        assert_eq!(first.artist, "Sol Reyes");
        assert_eq!(first.duration_ms, Some(198_000));
        assert_eq!(first.cover_url.as_deref(), Some("https://a/480.jpg"));
        assert_eq!(first.page_url.as_deref(), Some("https://audius.co/solreyes/glass-harbour"));
        assert_eq!(first.license.name.as_deref(), Some("CC BY-SA"));
        assert_eq!(first.license.attribution.as_deref(), Some("Sol Reyes, CC BY-SA"));
        // Locked: null name falls back to handle.
        assert_eq!(tracks[2].artist, "lk");
    }

    /// (is_streamable, is_downloadable, license) -> (stream, download)
    #[test]
    fn actions_table() {
        let cases: [(Option<bool>, Option<bool>, Option<&str>, bool, bool); 8] = [
            (Some(true), Some(true), Some("CC BY"), true, true),
            (Some(true), Some(false), Some("CC BY"), true, false),
            (Some(true), None, Some("CC BY"), true, false),
            (Some(true), Some(true), None, true, false),
            (Some(true), Some(true), Some("All Rights Reserved"), true, false),
            (Some(false), Some(true), Some("CC0"), false, true),
            (None, None, None, true, false),
            (Some(true), Some(true), Some("Public Domain Mark"), true, true),
        ];
        for (streamable, downloadable, license, want_stream, want_dl) in cases {
            let t = AudiusTrack {
                id: "x".into(),
                title: "t".into(),
                user: None,
                duration: None,
                permalink: Some("/a/b".into()),
                artwork: None,
                is_downloadable: downloadable,
                is_streamable: streamable,
                license: license.map(str::to_string),
                ddex_license: None,
            };
            let r = to_remote(t);
            assert_eq!(r.actions.stream, want_stream, "case {streamable:?} {downloadable:?} {license:?}");
            assert_eq!(r.actions.download, want_dl, "case {streamable:?} {downloadable:?} {license:?}");
            assert!(r.actions.open_source_page);
        }
    }

    #[test]
    fn license_text_mapping() {
        let (l, open) = audius_license(Some("CC0"), None);
        assert!(open);
        assert_eq!(l.name.as_deref(), Some("CC0 1.0"));
        assert_eq!(l.url.as_deref(), Some("https://creativecommons.org/publicdomain/zero/1.0/"));

        let (l, open) = audius_license(None, Some("https://creativecommons.org/licenses/by/4.0/"));
        assert!(open);
        assert_eq!(l.name.as_deref(), Some("CC BY 4.0"));

        let (_, open) = audius_license(None, Some("https://example.com/terms"));
        assert!(!open);

        let (l, open) = audius_license(Some("  "), None);
        assert!(!open);
        assert_eq!(l, License::default());

        let (l, open) = audius_license(Some("Public Domain"), None);
        assert!(open);
        assert_eq!(l.name.as_deref(), Some("Public Domain"));

        // Раньше «CC - All Rights Reserved» считалось открытым (префикс «CC »).
        let (_, open) = audius_license(Some("CC - All Rights Reserved"), None);
        assert!(!open);
        let (_, open) = audius_license(Some("cc-by-sa"), None);
        assert!(open);
    }

    #[test]
    fn discovery_parsing_keeps_https_only() {
        let hosts = parse_hosts(
            r#"{"data":["https://discovery-a.example.org/","http://insecure.example.org",
                "https://discovery-b.example.org"]}"#,
        )
        .unwrap();
        assert_eq!(
            hosts,
            ["https://discovery-a.example.org", "https://discovery-b.example.org"]
        );
        assert!(parse_hosts(r#"{"data":[]}"#).unwrap().is_empty());
        assert!(parse_hosts(r#"{}"#).unwrap().is_empty());
    }

    #[test]
    fn failover_advances_only_from_current_host() {
        let a = Audius::new();
        {
            let mut pool = a.lock_pool();
            pool.hosts = vec!["https://h1".into(), "https://h2".into()];
            pool.current = 0;
        }
        a.fail_over("https://h2"); // not the current host: no change
        assert_eq!(a.current_host().unwrap(), "https://h1");
        a.fail_over("https://h1");
        assert_eq!(a.current_host().unwrap(), "https://h2");
        a.fail_over("https://h2");
        assert_eq!(a.current_host().unwrap(), "https://h1", "wraps around");
    }

    #[test]
    fn error_body_message() {
        assert_eq!(
            error_message(r#"{"error":"Track not found"}"#).as_deref(),
            Some("Track not found")
        );
        assert_eq!(error_message("<html>"), None);
    }

    #[test]
    fn download_refused_without_action() {
        let t = RemoteTrack {
            provider: PROVIDER,
            remote_id: "D7KyD".into(),
            title: String::new(),
            artist: String::new(),
            album: None,
            duration_ms: None,
            isrc: None,
            cover_url: None,
            format: None,
            bitrate_kbps: None,
            license: License::default(),
            actions: Actions { stream: true, download: false, open_source_page: true },
            page_url: None,
        };
        assert!(matches!(
            Audius::new().resolve_download(&t),
            Err(SourceError::NotAllowed(_))
        ));
    }
}
