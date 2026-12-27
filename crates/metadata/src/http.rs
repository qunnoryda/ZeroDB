use std::sync::Arc;
use std::time::Duration;

use crate::error::{MetaError, Result};
use crate::ratelimit::RateLimiter;

/// Identifies the app to services. Contains no personal data on purpose.
pub const USER_AGENT: &str = concat!(
    "Phonotheque/",
    env!("CARGO_PKG_VERSION"),
    " (personal desktop music player)"
);

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(15);
/// Недокументированный сервис ждём недолго: музыка не должна из-за него стоять.
const POST_TIMEOUT: Duration = Duration::from_secs(7);
/// Retries after the first attempt on 429/503 (so at most 3 requests total).
const MAX_RETRIES: u32 = 2;
/// Upper bound for a server-provided Retry-After, so one reply cannot stall us for hours.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// Which service a request goes to; selects the rate limiter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    MusicBrainz,
    CoverArtArchive,
    Deezer,
    ITunes,
    Lrclib,
    /// Genius: поиск и страницы песен (1 запрос в секунду).
    Genius,
    /// NetEase Cloud Music: поиск и текст (music.163.com).
    NetEase,
    /// lyrics.ovh: текст по исполнителю и названию.
    LyricsOvh,
    /// YouTube Music: поиск песни, радио песни и обложки с серверов Google.
    YtMusic,
    /// Cover images from URLs returned by Deezer and iTunes (CDN hosts).
    Image,
}

struct Inner {
    agent: ureq::Agent,
    musicbrainz: RateLimiter,
    cover_art: RateLimiter,
    deezer: RateLimiter,
    itunes: RateLimiter,
    lrclib: RateLimiter,
    genius: RateLimiter,
    netease: RateLimiter,
    lyrics_ovh: RateLimiter,
    ytmusic: RateLimiter,
    image: RateLimiter,
}

/// Shared HTTP handle: one agent, one User-Agent, one set of rate limiters.
/// Cloning is cheap (Arc); pass clones to each client.
#[derive(Clone)]
pub struct Http {
    inner: Arc<Inner>,
}

impl Http {
    pub fn new() -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_global(Some(TOTAL_TIMEOUT))
            .user_agent(USER_AGENT)
            // We map statuses ourselves (404 -> None, 429/503 -> retry).
            .http_status_as_error(false)
            .build();

        Self {
            inner: Arc::new(Inner {
                agent: ureq::Agent::new_with_config(config),
                musicbrainz: RateLimiter::new(1, Duration::from_secs(1)),
                cover_art: RateLimiter::new(2, Duration::from_secs(1)),
                // Предел Deezer — 50 за 5 с, сверх него приходит ошибка с кодом 200. Запас — на запросы адаптера.
                deezer: RateLimiter::new(40, Duration::from_secs(5)),
                itunes: RateLimiter::new(20, Duration::from_secs(60)),
                lrclib: RateLimiter::new(2, Duration::from_secs(1)),
                genius: RateLimiter::new(1, Duration::from_secs(1)),
                netease: RateLimiter::new(2, Duration::from_secs(1)),
                lyrics_ovh: RateLimiter::new(2, Duration::from_secs(1)),
                ytmusic: RateLimiter::new(10, Duration::from_secs(1)),
                image: RateLimiter::new(4, Duration::from_secs(1)),
            }),
        }
    }

    fn limiter(&self, svc: Service) -> &RateLimiter {
        match svc {
            Service::MusicBrainz => &self.inner.musicbrainz,
            Service::CoverArtArchive => &self.inner.cover_art,
            Service::Deezer => &self.inner.deezer,
            Service::ITunes => &self.inner.itunes,
            Service::Lrclib => &self.inner.lrclib,
            Service::Genius => &self.inner.genius,
            Service::NetEase => &self.inner.netease,
            Service::LyricsOvh => &self.inner.lyrics_ovh,
            Service::YtMusic => &self.inner.ytmusic,
            Service::Image => &self.inner.image,
        }
    }

    /// GET returning the body bytes; `Ok(None)` on 404. Redirects are followed.
    pub(crate) fn get_bytes(
        &self,
        svc: Service,
        url: &str,
        query: &[(&str, &str)],
        accept: &str,
    ) -> Result<Option<Vec<u8>>> {
        self.get_bytes_with(svc, url, query, accept, None)
    }

    /// Как [`Http::get_bytes`], но с необязательным заголовком `Referer` (нужен NetEase).
    fn get_bytes_with(
        &self,
        svc: Service,
        url: &str,
        query: &[(&str, &str)],
        accept: &str,
        referer: Option<&str>,
    ) -> Result<Option<Vec<u8>>> {
        let limiter = self.limiter(svc);
        let mut attempt: u32 = 0;
        loop {
            limiter.acquire();

            let mut req = self.inner.agent.get(url).header("Accept", accept);
            if let Some(r) = referer {
                req = req.header("Referer", r);
            }
            for (k, v) in query {
                req = req.query(*k, *v);
            }
            let mut resp = req.call()?;

            match resp.status().as_u16() {
                200..=299 => return Ok(Some(resp.body_mut().read_to_vec()?)),
                404 => return Ok(None),
                s @ (429 | 503) if attempt < MAX_RETRIES => {
                    let wait = retry_after(&resp).unwrap_or(Duration::from_secs(1u64 << attempt));
                    log::warn!("metadata: HTTP {s} from {svc:?}, backing off {wait:?}");
                    // Block the whole service, not just this thread.
                    limiter.block_for(wait);
                    attempt += 1;
                }
                s => return Err(MetaError::Status(s)),
            }
        }
    }

    /// POST с телом JSON от имени страницы `origin`; ответ — текст. Повторов нет: зовущий обходится без ответа.
    pub(crate) fn post_json(&self, svc: Service, url: &str, origin: &str, body: &str) -> Result<String> {
        self.limiter(svc).acquire();
        let mut resp = self
            .inner
            .agent
            .post(url)
            .header("Content-Type", "application/json")
            .header("Origin", origin)
            .config()
            .timeout_global(Some(POST_TIMEOUT))
            .build()
            .send(body)?;
        match resp.status().as_u16() {
            200..=299 => Ok(String::from_utf8_lossy(&resp.body_mut().read_to_vec()?).into_owned()),
            s => Err(MetaError::Status(s)),
        }
    }

    /// Downloads an image from an absolute `https://` URL taken from a service response.
    /// `Ok(None)` on 404. Only HTTPS is accepted, so a plain-HTTP URL is never fetched.
    pub fn get_image(&self, url: &str) -> Result<Option<Vec<u8>>> {
        if !url.starts_with("https://") {
            return Err(MetaError::InvalidArgument(format!("image URL must be https: {url:?}")));
        }
        self.get_bytes(Service::Image, url, &[], "image/*")
    }

    /// Как [`Http::get_image`], но под ограничителем частоты сервиса `svc` (обложки из CDN Deezer
    /// идут под лимитом Deezer, а не общим лимитом картинок 4/с).
    pub fn get_image_as(&self, svc: Service, url: &str) -> Result<Option<Vec<u8>>> {
        if !url.starts_with("https://") {
            return Err(MetaError::InvalidArgument(format!("image URL must be https: {url:?}")));
        }
        self.get_bytes(svc, url, &[], "image/*")
    }

    /// GET returning the body as text; `Ok(None)` on 404.
    pub(crate) fn get_text(
        &self,
        svc: Service,
        url: &str,
        query: &[(&str, &str)],
    ) -> Result<Option<String>> {
        Ok(self
            .get_bytes(svc, url, query, "application/json")?
            .map(|b| String::from_utf8_lossy(&b).into_owned()))
    }

    /// GET returning the body as text, with a `Referer` header; `Ok(None)` on 404.
    pub(crate) fn get_text_referer(
        &self,
        svc: Service,
        url: &str,
        query: &[(&str, &str)],
        referer: &str,
    ) -> Result<Option<String>> {
        Ok(self
            .get_bytes_with(svc, url, query, "application/json", Some(referer))?
            .map(|b| String::from_utf8_lossy(&b).into_owned()))
    }
}

impl Default for Http {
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
