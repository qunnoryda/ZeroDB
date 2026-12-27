//! Быстрый ответ `adapter.resolve` (протокол 1.4, `direct`): ссылка на звук вместо скачанного файла.
//! ZeroDB играет такой трек уже во время загрузки. Любая неудача здесь — не ошибка: вызывающий
//! скачивает файл обычным путём.

use std::path::Path;

use serde_json::{Value, json};

use crate::deezer::{self, TrackInfo, agent};
use crate::logic::{self, Opts};
use crate::rpc::{GENERAL, REFUSED, RpcError, log};
use crate::{ytdlp, ytmusic};

/// Размер одного запроса к серверам YouTube: длинный ответ они отдают со скоростью воспроизведения.
const RANGE_BYTES: u64 = 1024 * 1024;
/// Один обычный файл m4a: без HLS и DASH.
const FORMAT: &str = "bestaudio[protocol=https][ext=m4a]";

/// Сколько раз просить ссылку: примерно каждая четвёртая отдаёт только начало записи, следующая обычно исправна.
const ATTEMPTS: u32 = 3;

/// Прямая ссылка на звук видео YouTube, по которой открывается вся запись.
pub fn youtube(exe: &Path, id: &str) -> Result<Value, RpcError> {
    let mut attempt = 1;
    loop {
        let stream = request_link(exe, id)?;
        match check_tail(&stream) {
            Ok(()) => return Ok(stream),
            Err(e) if attempt >= ATTEMPTS => return Err(e),
            Err(e) => log(format!("youtube {id}: {}, берём новую ссылку", e.message)),
        }
        attempt += 1;
    }
}

/// Ссылка от yt-dlp. Клиент `visionos` (как в приложении для телефона) не требует deno и cookies.
fn request_link(exe: &Path, id: &str) -> Result<Value, RpcError> {
    let extra = [
        "--no-playlist",
        "--no-js-runtimes",
        "--socket-timeout",
        "10",
        "--retries",
        "1",
        "--extractor-retries",
        "1",
        "--extractor-args",
        "youtube:player_client=visionos;skip=hls,dash,translated_subs",
    ];
    let opts = Opts {
        format: Some(FORMAT.to_owned()),
        extra: extra.map(String::from).to_vec(),
        ..Default::default()
    };
    let out = ytdlp::run_opts(exe, &opts, &format!("https://www.youtube.com/watch?v={id}"))?;
    let info: Value =
        serde_json::from_str(out.trim()).map_err(|_| RpcError::new(GENERAL, "не удалось разобрать ответ yt-dlp"))?;
    youtube_stream(&info).ok_or_else(|| RpcError::new(GENERAL, "yt-dlp не дал прямой ссылки"))
}

/// Адрес на серверах YouTube по https.
fn is_media_url(url: &str) -> bool {
    url.strip_prefix("https://")
        .and_then(|rest| rest.split(['/', '?', '#']).next())
        .is_some_and(|host| host.ends_with(".googlevideo.com"))
}

/// Ответ yt-dlp (`-J`) → ответ протокола. Без точного размера диапазоны не запросить — `None`.
pub fn youtube_stream(info: &Value) -> Option<Value> {
    let url = info.get("url").and_then(Value::as_str).filter(|u| is_media_url(u))?;
    let size = info.get("filesize").and_then(Value::as_u64).filter(|s| *s > 0)?;
    if info.get("ext").and_then(Value::as_str) != Some("m4a") {
        return None;
    }
    let headers: serde_json::Map<String, Value> = info
        .get("http_headers")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(k, v)| {
            v.is_string() && ["user-agent", "accept-language", "origin", "referer"].contains(&k.to_ascii_lowercase().as_str())
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    Some(json!({"url": url, "headers": headers, "ext": "m4a", "size": size, "range_bytes": RANGE_BYTES}))
}

/// Иногда YouTube отдаёт только начало записи, а дальше отвечает 403: проверяем последний байт до того,
/// как музыка заиграет.
fn check_tail(stream: &Value) -> Result<(), RpcError> {
    let url = stream["url"].as_str().unwrap_or("");
    let last = stream["size"].as_u64().unwrap_or(1).saturating_sub(1);
    let mut req = agent().get(url).header("Range", format!("bytes={last}-{last}"));
    for (name, value) in stream["headers"].as_object().into_iter().flatten() {
        if let Some(value) = value.as_str() {
            req = req.header(name.as_str(), value);
        }
    }
    let status = req.call().map_err(|e| RpcError::new(GENERAL, logic::clip(&e.to_string(), 300)))?.status().as_u16();
    if status == 206 { Ok(()) } else { Err(RpcError::new(REFUSED, format!("конец записи не отдаётся: HTTP {status}"))) }
}

/// Видео для трека Deezer из песен YouTube Music — один быстрый запрос вместо поиска через yt-dlp.
/// `None` — уверенного совпадения нет.
pub fn match_song(info: &TrackInfo) -> Option<String> {
    let found = ytmusic::search(&deezer::youtube_query(info), 10).ok()?;
    pick_song(info, found.get("tracks").and_then(Value::as_array)?)
}

/// Среди песен берём только записи того же исполнителя с тем же названием; длительность сверяет `pick_candidate`.
fn pick_song(info: &TrackInfo, tracks: &[Value]) -> Option<String> {
    let entries: Vec<Value> = tracks
        .iter()
        .filter(|t| {
            let text = |key| t.get(key).and_then(Value::as_str).unwrap_or("");
            deezer::same_song(info, text("title"), text("artist"))
        })
        .map(|t| {
            json!({
                "id": t["id"],
                "title": t["title"],
                "channel": t["artist"],
                "duration": t["duration_ms"].as_f64().map(|ms| ms / 1000.0),
            })
        })
        .collect();
    deezer::pick_candidate(info, &entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> Value {
        json!({"url": "https://rr3---sn-x.googlevideo.com/videoplayback?itag=140", "ext": "m4a", "filesize": 3_449_447,
               "http_headers": {"User-Agent": "UA", "Accept": "*/*", "Cookie": "secret"}})
    }

    #[test]
    fn stream_keeps_only_safe_headers() {
        let s = youtube_stream(&info()).unwrap();
        assert_eq!(s["headers"], json!({"User-Agent": "UA"}));
        assert_eq!((s["size"].as_u64(), s["range_bytes"].as_u64()), (Some(3_449_447), Some(RANGE_BYTES)));
    }

    #[test]
    fn unusual_answers_go_the_old_way() {
        for (key, value) in [
            ("url", json!("https://evil.example/googlevideo.com")),
            ("url", json!("http://rr3.googlevideo.com/x")),
            ("ext", json!("webm")),
            ("filesize", Value::Null),
        ] {
            let mut i = info();
            i[key] = value;
            assert_eq!(youtube_stream(&i), None, "{key}");
        }
    }

    #[test]
    fn song_needs_same_artist_title_and_length() {
        let want = TrackInfo { artist: "Daft Punk".into(), title: "One More Time".into(), title_short: "One More Time".into(), duration_s: 320.0 };
        let song = |id: &str, title: &str, artist: &str, s: u64| json!({"id": id, "title": title, "artist": artist, "duration_ms": s * 1000});
        let list = [
            song("cover", "One More Time", "Some Band", 320),
            song("other", "Aerodynamic", "Daft Punk", 320),
            song("short", "One More Time", "Daft Punk", 230),
            song("right", "One More Time", "Daft Punk", 321),
        ];
        assert_eq!(pick_song(&want, &list).as_deref(), Some("right"));
        assert_eq!(pick_song(&want, &list[..3]), None);
    }
}
