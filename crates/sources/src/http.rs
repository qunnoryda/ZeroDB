//! Shared blocking HTTP helper: one agent, one User-Agent, bounded retries on 429/503,
//! and URL building with RFC 3986 escaping.

use std::thread;
use std::time::Duration;

use metadata::RateLimiter;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

use crate::error::Result;

/// Identifies the app to services. Contains no personal data on purpose.
pub const USER_AGENT: &str = concat!(
    "Phonotheque/",
    env!("CARGO_PKG_VERSION"),
    " (personal desktop music player)"
);

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(20);
/// Retries after the first attempt on 429/503 (at most 3 requests in total).
const MAX_RETRIES: u32 = 2;
/// Upper bound for a server-provided Retry-After.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// Characters left unescaped: RFC 3986 unreserved set.
const UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Final response of a GET: status and body. Non-2xx statuses are returned, not raised.
#[derive(Debug)]
pub(crate) struct Reply {
    pub status: u16,
    pub body: String,
}

impl Reply {
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// Blocking HTTP client. Cloning shares the connection pool.
#[derive(Clone)]
pub(crate) struct HttpClient {
    agent: ureq::Agent,
}

impl HttpClient {
    pub fn new() -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_global(Some(TOTAL_TIMEOUT))
            .user_agent(USER_AGENT)
            // Statuses are mapped by the callers, not raised as transport errors.
            .http_status_as_error(false)
            .build();
        Self {
            agent: ureq::Agent::new_with_config(config),
        }
    }

    /// GET with optional rate limiting. 429 and 503 are retried (honouring Retry-After)
    /// up to `MAX_RETRIES` times; the last reply is returned whatever its status.
    ///
    /// URLs are never logged: Subsonic URLs carry salted tokens.
    pub fn get(&self, limiter: Option<&RateLimiter>, url: &str) -> Result<Reply> {
        let mut attempt: u32 = 0;
        loop {
            if let Some(l) = limiter {
                l.acquire();
            }
            let mut resp = self
                .agent
                .get(url)
                .header("Accept", "application/json")
                .call()?;
            let status = resp.status().as_u16();

            if matches!(status, 429 | 503) && attempt < MAX_RETRIES {
                let wait = retry_after(&resp).unwrap_or(Duration::from_secs(1u64 << attempt));
                log::warn!("sources: HTTP {status}, backing off {wait:?}");
                match limiter {
                    // Block the whole service, not just this call.
                    Some(l) => l.block_for(wait),
                    None => thread::sleep(wait),
                }
                attempt += 1;
                continue;
            }

            let body = resp.body_mut().read_to_vec()?;
            return Ok(Reply {
                status,
                body: String::from_utf8_lossy(&body).into_owned(),
            });
        }
    }
}

impl Default for HttpClient {
    fn default() -> Self {
        Self::new()
    }
}

fn retry_after(resp: &ureq::http::Response<ureq::Body>) -> Option<Duration> {
    resp.headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|secs| Duration::from_secs(secs).min(MAX_RETRY_AFTER))
}

/// Percent-encodes one query value or path segment (RFC 3986 unreserved set kept).
pub(crate) fn encode(s: &str) -> String {
    utf8_percent_encode(s, UNRESERVED).to_string()
}

/// Encodes a `/`-separated path, escaping each segment separately.
pub(crate) fn encode_path(s: &str) -> String {
    s.split('/').map(encode).collect::<Vec<_>>().join("/")
}

/// Builds `base + path + ?k=v&...`. Keys and values are escaped.
pub(crate) fn build_url(base: &str, path: &str, params: &[(&str, &str)]) -> String {
    let mut url = format!("{base}{path}");
    for (i, (k, v)) in params.iter().enumerate() {
        url.push(if i == 0 { '?' } else { '&' });
        url.push_str(&encode(k));
        url.push('=');
        url.push_str(&encode(v));
    }
    url
}
