//! lyrics.ovh (api.lyrics.ovh). Без ключа. Лимит: 2 запроса в секунду (см. `http.rs`).
//!
//! `GET /v1/<исполнитель>/<название>` отдаёт `{"lyrics": "..."}` — текст без таймкодов.
//! Нет текста — 404 (`Ok(None)`). Сервис не отдаёт метаданных о треке, поэтому вызывающая
//! сторона сверяет только то, что запросила.

use serde::Deserialize;

use crate::error::Result;
use crate::http::{Http, Service};

const BASE: &str = "https://api.lyrics.ovh/v1";

#[derive(Clone)]
pub struct LyricsOvh {
    http: Http,
}

impl LyricsOvh {
    pub fn new(http: Http) -> Self {
        Self { http }
    }

    /// Текст песни (обычный). `Ok(None)`, если сервис не знает такой песни или текст пуст.
    pub fn lyrics(&self, title: &str, artist: &str) -> Result<Option<String>> {
        let artist = artist.trim();
        let title = title.trim();
        if artist.is_empty() || title.is_empty() {
            return Ok(None);
        }
        let url = format!("{BASE}/{}/{}", encode_path(artist), encode_path(title));
        match self.http.get_text(Service::LyricsOvh, &url, &[])? {
            Some(body) => parse_lyrics(&body),
            None => Ok(None),
        }
    }
}

#[derive(Deserialize)]
struct Body {
    #[serde(default)]
    lyrics: Option<String>,
}

/// Разбор ответа: поле `lyrics`. Пустой текст — `None`.
pub fn parse_lyrics(json: &str) -> Result<Option<String>> {
    let body: Body = serde_json::from_str(json)?;
    Ok(body
        .lyrics
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty()))
}

/// Процентное кодирование одной части пути: всё, кроме букв, цифр и `-_.~`.
/// Важно кодировать и `/`, иначе название «AC/DC» сломает путь.
pub fn encode_path(part: &str) -> String {
    let mut out = String::with_capacity(part.len());
    for b in part.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lyrics_field() {
        let json = r#"{"lyrics": "Like the sun\nHold on\n"}"#;
        assert_eq!(parse_lyrics(json).unwrap().as_deref(), Some("Like the sun\nHold on"));
    }

    #[test]
    fn empty_or_missing_lyrics_is_none() {
        assert_eq!(parse_lyrics(r#"{"lyrics": "  \n "}"#).unwrap(), None);
        assert_eq!(parse_lyrics(r#"{}"#).unwrap(), None);
    }

    #[test]
    fn path_parts_are_encoded() {
        assert_eq!(encode_path("Get Lucky"), "Get%20Lucky");
        assert_eq!(encode_path("AC/DC"), "AC%2FDC");
        assert_eq!(encode_path("Beyoncé?"), "Beyonc%C3%A9%3F");
        assert_eq!(encode_path("a-b_c.d~e"), "a-b_c.d~e");
    }

    #[test]
    fn blank_query_makes_no_request() {
        let ovh = LyricsOvh::new(Http::new());
        assert_eq!(ovh.lyrics("  ", "Daft Punk").unwrap(), None);
        assert_eq!(ovh.lyrics("Get Lucky", "").unwrap(), None);
    }

    /// Живой запрос к api.lyrics.ovh. Запуск: `cargo test -p metadata -- --ignored lyrics_ovh_live`.
    #[test]
    #[ignore = "живой запрос к api.lyrics.ovh"]
    fn lyrics_ovh_live() {
        let ovh = LyricsOvh::new(Http::new());
        let text = ovh.lyrics("Get Lucky", "Daft Punk").unwrap().expect("lyrics.ovh: текст не найден");
        println!("lyrics.ovh live: lines={}", text.lines().count());
        assert!(text.lines().count() > 3);
    }
}
