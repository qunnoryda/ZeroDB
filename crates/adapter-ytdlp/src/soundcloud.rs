//! Сервис `soundcloud`: поиск публичных плейлистов через api-v2 SoundCloud (у yt-dlp такого поиска нет)
//! и быстрая ссылка на звук трека.
//!
//! API требует `client_id` веб-клиента: его, как и yt-dlp, берём из скриптов страницы soundcloud.com
//! и запоминаем в файле рядом с файлами адаптера; на 401/403 достаём заново.

use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::{Value, json};

use crate::files;
use crate::logic;
use crate::rpc::{GENERAL, NOT_FOUND, REFUSED, RpcError};

const API: &str = "https://api-v2.soundcloud.com";
const SITE: &str = "https://soundcloud.com/";
/// Скрипты веб-клиента, в одном из них лежит `client_id`.
const ASSETS: &str = "https://a-v2.sndcdn.com/assets/";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// Один агент на процесс: соединение с SoundCloud не открывается заново на каждый запрос.
fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(new_agent)
}

fn new_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_global(Some(Duration::from_secs(20)))
        .user_agent(UA)
        .http_status_as_error(false)
        .build();
    ureq::Agent::new_with_config(config)
}

fn net_err(e: impl std::fmt::Display) -> RpcError {
    RpcError::new(GENERAL, format!("SoundCloud не ответил: {}", logic::clip(&e.to_string(), 300)))
}

/// GET → (код, тело).
fn get(url: &str, query: &[(&str, &str)]) -> Result<(u16, String), RpcError> {
    let mut req = agent().get(url);
    for (k, v) in query {
        req = req.query(*k, *v);
    }
    let mut resp = req.call().map_err(net_err)?;
    let status = resp.status().as_u16();
    let body = resp.body_mut().read_to_string().map_err(net_err)?;
    Ok((status, body))
}

// ---------- client_id

fn cache_path() -> PathBuf {
    files::files_dir().join(files::SOUNDCLOUD_ID_FILE)
}

fn valid_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Адреса скриптов веб-клиента на странице soundcloud.com (по порядку).
pub fn script_urls(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(i) = rest.find(ASSETS) {
        let tail = &rest[i..];
        let end = tail.find(['"', '\'']).unwrap_or(tail.len());
        let url = &tail[..end];
        if url.ends_with(".js") {
            out.push(url.to_owned());
        }
        rest = &tail[end..];
    }
    out
}

/// `client_id:"…"` (или `client_id=…`) в тексте скрипта.
pub fn find_client_id(js: &str) -> Option<String> {
    for pat in ["client_id:\"", "client_id=\"", "client_id=", "client_id:"] {
        let mut rest = js;
        while let Some(i) = rest.find(pat) {
            let tail = &rest[i + pat.len()..];
            let id: String = tail.chars().take_while(char::is_ascii_alphanumeric).collect();
            if valid_id(&id) {
                return Some(id);
            }
            rest = tail;
        }
    }
    None
}

fn fetch_client_id() -> Result<String, RpcError> {
    let (status, page) = get(SITE, &[])?;
    if !(200..300).contains(&status) {
        return Err(RpcError::new(GENERAL, format!("SoundCloud ответил HTTP {status}")));
    }
    // ключ обычно в одном из последних скриптов
    for url in script_urls(&page).iter().rev() {
        let Ok((200, js)) = get(url, &[]) else { continue };
        if let Some(id) = find_client_id(&js) {
            let path = cache_path();
            if let Some(dir) = path.parent() {
                let _ = fs::create_dir_all(dir);
            }
            let _ = fs::write(&path, &id);
            return Ok(id);
        }
    }
    Err(RpcError::new(GENERAL, "SoundCloud: не удалось получить ключ веб-клиента"))
}

fn client_id(fresh: bool) -> Result<String, RpcError> {
    if !fresh
        && let Ok(s) = fs::read_to_string(cache_path())
        && valid_id(s.trim())
    {
        return Ok(s.trim().to_owned());
    }
    fetch_client_id()
}

// ---------- поиск плейлистов

/// Плейлист из ответа api-v2 → запись протокола `{url, title, owner, track_count, cover}`.
pub fn playlist_from_api(v: &Value) -> Option<Value> {
    let url = v.get("permalink_url").and_then(Value::as_str)?;
    let url = logic::classify_playlist_ref("soundcloud", url).ok()?;
    let title = v.get("title").and_then(Value::as_str).unwrap_or("").trim();
    if title.is_empty() {
        return None;
    }
    let user = v.get("user");
    let owner = user.and_then(|u| u.get("username")).and_then(Value::as_str).unwrap_or("");
    let cover = v
        .get("artwork_url")
        .and_then(Value::as_str)
        .or_else(|| user.and_then(|u| u.get("avatar_url")).and_then(Value::as_str))
        .map(logic::soundcloud_big_cover);
    Some(json!({
        "url": url,
        "title": title,
        "owner": owner,
        "track_count": v.get("track_count").and_then(Value::as_u64),
        "cover": cover,
    }))
}

/// `adapter.search_playlists` для SoundCloud: до `limit` публичных плейлистов.
pub fn search_playlists(query: &str, limit: i64) -> Result<Value, RpcError> {
    let limit = limit.to_string();
    let url = format!("{API}/search/playlists");
    for fresh in [false, true] {
        let id = client_id(fresh)?;
        let (status, body) = get(&url, &[("q", query), ("client_id", &id), ("limit", &limit), ("offset", "0")])?;
        if (status == 401 || status == 403) && !fresh {
            continue;
        }
        if !(200..300).contains(&status) {
            return Err(RpcError::new(GENERAL, format!("SoundCloud ответил HTTP {status}")));
        }
        let v: Value =
            serde_json::from_str(&body).map_err(|_| RpcError::new(GENERAL, "SoundCloud прислал непонятный ответ"))?;
        let playlists: Vec<Value> = v
            .get("collection")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(playlist_from_api)
            .collect();
        return Ok(json!({"playlists": playlists}));
    }
    Ok(json!({"playlists": []}))
}

// ---------- звук трека

/// GET api-v2 → JSON; `client_id` добавляется сам, на 401/403 достаётся заново.
fn api(url: &str, query: &[(&str, &str)]) -> Result<Value, RpcError> {
    let mut status = 0;
    for fresh in [false, true] {
        let id = client_id(fresh)?;
        let mut q = query.to_vec();
        q.push(("client_id", &id));
        let body;
        (status, body) = get(url, &q)?;
        match status {
            200..=299 => {
                return serde_json::from_str(&body)
                    .map_err(|_| RpcError::new(GENERAL, "SoundCloud прислал непонятный ответ"));
            }
            401 | 403 => {}
            404 => return Err(RpcError::new(NOT_FOUND, "Трек недоступен")),
            _ => break,
        }
    }
    Err(RpcError::new(GENERAL, format!("SoundCloud ответил HTTP {status}")))
}

/// Адрес на серверах SoundCloud по https.
fn is_media_url(url: &str) -> bool {
    url.strip_prefix("https://").and_then(|rest| rest.split(['/', '?', '#']).next()).is_some_and(|host| {
        host.ends_with(".sndcdn.com") || host.ends_with(".soundcloud.cloud") || host.ends_with(".soundcloud.com")
    })
}

/// Полный (не отрывок) поток AAC кусками HLS: адрес, где спросить плейлист. Лучшее качество — первым.
pub fn pick_transcoding(track: &Value) -> Option<&str> {
    let list = track.pointer("/media/transcodings").and_then(Value::as_array)?;
    let text = |t: &Value, path: &str| t.pointer(path).and_then(Value::as_str).unwrap_or("").to_owned();
    list.iter()
        .filter(|t| {
            t.get("snipped").and_then(Value::as_bool) == Some(false)
                && text(t, "/format/protocol") == "hls"
                && text(t, "/format/mime_type").starts_with("audio/mp4")
        })
        .max_by_key(|t| {
            let preset = text(t, "/preset");
            // `aac_160k` → 160
            preset.split('_').find_map(|p| p.strip_suffix('k')?.parse::<u32>().ok()).unwrap_or(0)
        })
        .and_then(|t| t.get("url").and_then(Value::as_str))
        .filter(|u| u.starts_with(&format!("{API}/")))
}

/// Плейлист HLS → адреса кусков: заголовок (`EXT-X-MAP`), затем фрагменты. Зашифрованный, живой или составленный
/// из диапазонов — `None`.
pub fn parse_hls(text: &str) -> Option<Vec<String>> {
    if !text.contains("#EXT-X-ENDLIST") || text.contains("#EXT-X-BYTERANGE") || text.contains("BYTERANGE=") {
        return None;
    }
    let mut out = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(key) = line.strip_prefix("#EXT-X-KEY:") {
            if !key.contains("METHOD=NONE") {
                return None;
            }
        } else if let Some(map) = line.strip_prefix("#EXT-X-MAP:") {
            if !out.is_empty() {
                return None;
            }
            out.push(map.split("URI=\"").nth(1)?.split('"').next()?.to_owned());
        } else if !line.starts_with('#') {
            out.push(line.to_owned());
        }
    }
    (out.len() >= 2 && text.contains("#EXT-X-MAP:") && out.iter().all(|u| is_media_url(u))).then_some(out)
}

/// Звук трека кусками (протокол 1.4): `url` — адрес страницы трека или `api.soundcloud.com/tracks/<номер>`.
pub fn stream(url: &str) -> Result<Value, RpcError> {
    let no_stream = || RpcError::new(REFUSED, "нет полного потока AAC");
    let track = api(&format!("{API}/resolve"), &[("url", url)])?;
    let source = pick_transcoding(&track).ok_or_else(no_stream)?;
    let auth = track.get("track_authorization").and_then(Value::as_str).unwrap_or("");
    let answer = api(source, &[("track_authorization", auth)])?;
    let list = answer.get("url").and_then(Value::as_str).filter(|u| is_media_url(u)).ok_or_else(no_stream)?;
    let (status, text) = get(list, &[])?;
    let parts = (status == 200).then(|| parse_hls(&text)).flatten().ok_or_else(no_stream)?;
    let duration = track.get("full_duration").or_else(|| track.get("duration")).and_then(Value::as_u64);
    Ok(json!({"url": parts[0], "headers": {"User-Agent": UA}, "ext": "m4a", "parts": parts, "duration_ms": duration}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hls_playlist_gives_parts_in_order() {
        let base = "https://playback.media-streaming.soundcloud.cloud/x";
        let ok = format!(
            "#EXTM3U\n#EXT-X-MAP:URI=\"{base}/init.mp4?a=1\"\n#EXTINF:10.0,\n{base}/0.m4s\n#EXTINF:3.1,\n{base}/1.m4s\n#EXT-X-ENDLIST\n"
        );
        assert_eq!(
            parse_hls(&ok).unwrap(),
            [format!("{base}/init.mp4?a=1"), format!("{base}/0.m4s"), format!("{base}/1.m4s")]
        );
        let encrypted = ok.replace("#EXTM3U", "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://x\"");
        assert_eq!(parse_hls(&encrypted), None);
        assert_eq!(parse_hls(&ok.replace("#EXT-X-ENDLIST", "")), None, "обрезанный плейлист — неполный трек");
        assert_eq!(parse_hls(&ok.replace(&format!("{base}/1"), "https://evil.example/1")), None);
    }

    #[test]
    fn transcoding_is_full_aac_hls() {
        let t = |preset: &str, protocol: &str, mime: &str, snipped: bool| {
            json!({"url": format!("{API}/media/{preset}/{protocol}"), "preset": preset, "snipped": snipped,
                   "format": {"protocol": protocol, "mime_type": mime}})
        };
        let mp4 = "audio/mp4; codecs=\"mp4a.40.2\"";
        let track = json!({"media": {"transcodings": [
            t("aac_256k", "ctr-encrypted-hls", mp4, false), t("aac_96k", "hls", mp4, false),
            t("aac_160k", "hls", mp4, false), t("mp3_1_0", "hls", "audio/mpeg", false)]}});
        assert_eq!(pick_transcoding(&track), Some("https://api-v2.soundcloud.com/media/aac_160k/hls"));
        let preview = json!({"media": {"transcodings": [t("aac_160k", "hls", mp4, true)]}});
        assert_eq!(pick_transcoding(&preview), None);
    }

    #[test]
    fn finds_scripts_and_client_id() {
        let html = r#"<script crossorigin src="https://a-v2.sndcdn.com/assets/0-abc.js"></script>
            <script src="https://a-v2.sndcdn.com/assets/49-def.js"></script><link href="https://a-v2.sndcdn.com/assets/x.css">"#;
        assert_eq!(
            script_urls(html),
            ["https://a-v2.sndcdn.com/assets/0-abc.js", "https://a-v2.sndcdn.com/assets/49-def.js"]
        );
        let js = r#"x={client_id:"short"},y={client_id:"AbCdEfGhIjKlMnOpQrStUvWxYz012345",env:"production"}"#;
        assert_eq!(find_client_id(js).as_deref(), Some("AbCdEfGhIjKlMnOpQrStUvWxYz012345"));
        assert_eq!(find_client_id("nothing here"), None);
    }

    #[test]
    fn parses_playlist_and_skips_non_sets() {
        let v = json!({
            "permalink_url": "https://soundcloud.com/lofi/sets/chill",
            "title": " Chill ",
            "user": {"username": "Lofi", "avatar_url": "https://i1.sndcdn.com/avatars-1-large.jpg"},
            "track_count": 25,
            "artwork_url": null
        });
        let p = playlist_from_api(&v).unwrap();
        assert_eq!(p["title"], "Chill");
        assert_eq!(p["owner"], "Lofi");
        assert_eq!(p["track_count"], 25);
        assert_eq!(p["cover"], "https://i1.sndcdn.com/avatars-1-t500x500.jpg");
        let track = json!({"permalink_url": "https://soundcloud.com/lofi/song", "title": "Song"});
        assert!(playlist_from_api(&track).is_none());
    }

    #[test]
    fn playlist_from_api_canonicalises_url_and_rejects_invalid() {
        let v = json!({
            "permalink_url": "https://m.soundcloud.com/lofi/sets/chill/?utm=1#top",
            "title": "Chill",
        });
        assert_eq!(playlist_from_api(&v).unwrap()["url"], "https://soundcloud.com/lofi/sets/chill");
        let bad = json!({
            "permalink_url": "https://soundcloud.com/lofi/sets/chill/extra",
            "title": "Bad",
        });
        assert!(playlist_from_api(&bad).is_none());
    }
}
