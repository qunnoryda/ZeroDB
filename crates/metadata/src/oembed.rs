//! oEmbed страниц SoundCloud и YouTube: адрес обложки трека по ссылке на его страницу.
//!
//! Без ключа. `GET https://soundcloud.com/oembed?format=json&url=<страница>` отдаёт
//! `{"thumbnail_url": "...", "author_name": "...", "title": "..."}`; у трека без своей обложки
//! SoundCloud отдаёт аватар автора. YouTube — то же через `https://www.youtube.com/oembed`.
//! Нужен для треков, которых нет в каталогах (MusicBrainz, Deezer, iTunes).

use serde::Deserialize;

use crate::error::Result;
use crate::http::{Http, Service};

const SOUNDCLOUD: &str = "https://soundcloud.com/oembed";
const YOUTUBE: &str = "https://www.youtube.com/oembed";

/// Конечная точка oEmbed для страницы трека; `None` — сервис не поддерживается.
pub fn endpoint(page_url: &str) -> Option<&'static str> {
    let rest = page_url.strip_prefix("https://").or_else(|| page_url.strip_prefix("http://"))?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or("").to_ascii_lowercase();
    let host = host.strip_prefix("www.").or_else(|| host.strip_prefix("m.")).unwrap_or(&host).to_owned();
    match host.as_str() {
        "soundcloud.com" => Some(SOUNDCLOUD),
        "youtube.com" | "music.youtube.com" | "youtu.be" => Some(YOUTUBE),
        _ => None,
    }
}

/// Адрес обложки трека по ссылке на страницу. `Ok(None)` — сервис не поддерживается, страницы
/// нет или обложки в ответе нет. Обложка SoundCloud берётся в размере 500×500.
pub fn thumbnail(http: &Http, page_url: &str) -> Result<Option<String>> {
    let Some(base) = endpoint(page_url) else { return Ok(None) };
    let body = http.get_text(Service::Image, base, &[("format", "json"), ("url", page_url)])?;
    match body {
        Some(json) => parse_thumbnail(&json),
        None => Ok(None),
    }
}

#[derive(Deserialize)]
struct Body {
    #[serde(default)]
    thumbnail_url: Option<String>,
}

/// Разбор ответа oEmbed: `thumbnail_url` (только https), обложки SoundCloud — 500×500.
pub fn parse_thumbnail(json: &str) -> Result<Option<String>> {
    let body: Body = serde_json::from_str(json)?;
    Ok(body
        .thumbnail_url
        .map(|u| u.trim().to_owned())
        .filter(|u| u.starts_with("https://"))
        .map(|u| u.replace("-t300x300.", "-t500x500.").replace("-large.", "-t500x500.")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_by_host() {
        assert_eq!(endpoint("https://soundcloud.com/user/track"), Some(SOUNDCLOUD));
        assert_eq!(endpoint("https://m.soundcloud.com/user/track"), Some(SOUNDCLOUD));
        assert_eq!(endpoint("https://www.youtube.com/watch?v=x"), Some(YOUTUBE));
        assert_eq!(endpoint("https://youtu.be/x"), Some(YOUTUBE));
        assert_eq!(endpoint("https://example.com/x"), None);
        assert_eq!(endpoint("file:///c:/x.mp3"), None);
    }

    #[test]
    fn parses_and_enlarges_soundcloud_artwork() {
        let j = r#"{"version":1,"thumbnail_url":"https://i1.sndcdn.com/artworks-abc-t300x300.jpg","author_name":"u"}"#;
        assert_eq!(parse_thumbnail(j).unwrap().as_deref(), Some("https://i1.sndcdn.com/artworks-abc-t500x500.jpg"));
        assert_eq!(parse_thumbnail(r#"{"thumbnail_url":"http://x/y.jpg"}"#).unwrap(), None);
        assert_eq!(parse_thumbnail(r#"{"title":"t"}"#).unwrap(), None);
    }
}
