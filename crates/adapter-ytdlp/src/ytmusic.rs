//! Сервис `ytmusic`: поиск песен YouTube Music (только треки, с исполнителем, альбомом и обложкой).
//! Поиск — внутренний API сайта music.youtube.com (без ключа, как в ytmusicapi); звук — то же
//! видео YouTube через yt-dlp.

use serde_json::{Value, json};

use crate::deezer::agent;
use crate::logic;
use crate::rpc::{GENERAL, RpcError};

const SEARCH_URL: &str = "https://music.youtube.com/youtubei/v1/search?prettyPrint=false";
const CLIENT_VERSION: &str = "1.20251201.01.00";
/// Фильтр выдачи «Песни» (параметр `params` сайта).
const SONGS_FILTER: &str = "EgWKAQIIAWoKEAkQBRAKEAMQBA%3D%3D";

/// `adapter.search`: песни YouTube Music.
pub fn search(query: &str, limit: i64) -> Result<Value, RpcError> {
    let body = json!({
        "context": {"client": {"clientName": "WEB_REMIX", "clientVersion": CLIENT_VERSION, "hl": "en"}},
        "query": query,
        "params": SONGS_FILTER,
    });
    let mut resp = agent()
        .post(SEARCH_URL)
        .header("Origin", "https://music.youtube.com")
        .header("Referer", "https://music.youtube.com/")
        .header("Content-Type", "application/json")
        .send(body.to_string())
        .map_err(|e| RpcError::new(GENERAL, format!("YouTube Music не ответил: {}", logic::clip(&e.to_string(), 300))))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(RpcError::new(GENERAL, format!("YouTube Music ответил HTTP {status}")));
    }
    let v: Value = resp
        .body_mut()
        .read_to_string()
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .ok_or_else(|| RpcError::new(GENERAL, "YouTube Music прислал непонятный ответ"))?;
    let limit = usize::try_from(limit).unwrap_or(20);
    Ok(json!({"tracks": tracks_from(&v, limit)}))
}

/// Все `musicResponsiveListItemRenderer` ответа по порядку.
fn collect_items<'a>(v: &'a Value, out: &mut Vec<&'a Value>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                if k == "musicResponsiveListItemRenderer" {
                    out.push(x);
                } else {
                    collect_items(x, out);
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|x| collect_items(x, out)),
        _ => {}
    }
}

/// Треки из ответа поиска, не больше `limit`.
pub fn tracks_from(v: &Value, limit: usize) -> Vec<Value> {
    let mut items = Vec::new();
    collect_items(v, &mut items);
    items.into_iter().filter_map(to_track).take(limit).collect()
}

fn runs(item: &Value, col: usize) -> Vec<&Value> {
    item.pointer(&format!("/flexColumns/{col}/musicResponsiveListItemFlexColumnRenderer/text/runs"))
        .and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default()
}

fn page_type(run: &Value) -> Option<&str> {
    run.pointer("/navigationEndpoint/browseEndpoint/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType")
        .and_then(Value::as_str)
}

/// «3:41» или «1:02:03» → мс.
pub fn parse_duration(s: &str) -> Option<u64> {
    let parts: Vec<u64> = s.trim().split(':').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    if parts.len() < 2 || parts.len() > 3 {
        return None;
    }
    parts
        .iter()
        .try_fold(0u64, |acc, &p| acc.checked_mul(60)?.checked_add(p))?
        .checked_mul(1000)
}

/// Обложка 544×544 вместо миниатюры 120×120 (тот же адрес с другим размером).
pub fn big_cover(url: &str) -> String {
    if let Some(i) = url.rfind("=w") {
        let rest = &url[i + 2..];
        let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits > 0 && rest[digits..].starts_with("-h") {
            return format!("{}=w544-h544-l90-rj", &url[..i]);
        }
    }
    url.to_owned()
}

/// Строка выдачи → Track протокола. Не песня (нет videoId) — `None`.
pub fn to_track(item: &Value) -> Option<Value> {
    let id = item
        .pointer("/playlistItemData/videoId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            runs(item, 0)
                .first()?
                .pointer("/navigationEndpoint/watchEndpoint/videoId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })?
        .to_owned();
    let title = runs(item, 0).iter().filter_map(|r| r.get("text").and_then(Value::as_str)).collect::<String>();
    if title.trim().is_empty() {
        return None;
    }
    let meta = runs(item, 1);
    let mut artists: Vec<&str> = Vec::new();
    let mut album = None;
    let mut duration_ms = None;
    for r in &meta {
        let Some(text) = r.get("text").and_then(Value::as_str) else { continue };
        match page_type(r) {
            Some("MUSIC_PAGE_TYPE_ARTIST") => artists.push(text),
            Some("MUSIC_PAGE_TYPE_ALBUM") => album = Some(text),
            _ => {
                if let Some(d) = parse_duration(text) {
                    duration_ms = Some(d);
                }
            }
        }
    }
    // исполнитель без ссылки (редко): первый подходящий текстовый кусок (не разделитель и не длительность)
    let artist = if artists.is_empty() {
        meta.iter()
            .filter_map(|r| r.get("text").and_then(Value::as_str))
            .map(str::trim)
            .find(|t| !t.is_empty() && *t != "•" && *t != "&" && parse_duration(t).is_none())
            .unwrap_or("")
            .to_owned()
    } else {
        artists.join(", ")
    };
    let cover = item
        .pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails")
        .and_then(Value::as_array)
        .and_then(|a| a.last())
        .and_then(|t| t.get("url").and_then(Value::as_str))
        .map(big_cover);
    Some(json!({
        "id": id,
        "title": title.trim(),
        "artist": artist,
        "album": album,
        "duration_ms": duration_ms,
        "cover_url": cover,
        "page_url": format!("https://music.youtube.com/watch?v={id}"),
        "downloadable": true,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(text: &str, page: Option<&str>) -> Value {
        match page {
            Some(p) => json!({"text": text, "navigationEndpoint": {"browseEndpoint": {"browseId": "X",
                "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {"pageType": p}}}}}),
            None => json!({"text": text}),
        }
    }

    fn item(id: Option<&str>, title: &str, meta: Vec<Value>) -> Value {
        let mut it = json!({
            "flexColumns": [
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": title}]}}},
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": meta}}},
            ],
            "thumbnail": {"musicThumbnailRenderer": {"thumbnail": {"thumbnails": [
                {"url": "https://yt3.googleusercontent.com/abc=w60-h60-l90-rj"},
                {"url": "https://yt3.googleusercontent.com/abc=w120-h120-l90-rj"}]}}},
        });
        if let Some(id) = id {
            it["playlistItemData"] = json!({"videoId": id});
        }
        json!({"musicResponsiveListItemRenderer": it})
    }

    #[test]
    fn parses_song_rows() {
        let resp = json!({"contents": {"x": [
            item(Some("-S4H-Usng60"), "High Forever (Marlon Hoffstadt Remix)", vec![
                run("Petite Meller", Some("MUSIC_PAGE_TYPE_ARTIST")), run(" & ", None),
                run("Marlon Hoffstadt", Some("MUSIC_PAGE_TYPE_ARTIST")), run(" • ", None),
                run("High Forever (Remix)", Some("MUSIC_PAGE_TYPE_ALBUM")), run(" • ", None), run("3:50", None)]),
            item(None, "not a song", vec![]),
        ]}});
        let t = tracks_from(&resp, 10);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0]["id"], "-S4H-Usng60");
        assert_eq!(t[0]["artist"], "Petite Meller, Marlon Hoffstadt");
        assert_eq!(t[0]["album"], "High Forever (Remix)");
        assert_eq!(t[0]["duration_ms"], 230_000);
        assert_eq!(t[0]["cover_url"], "https://yt3.googleusercontent.com/abc=w544-h544-l90-rj");
        assert_eq!(t[0]["page_url"], "https://music.youtube.com/watch?v=-S4H-Usng60");
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("3:41"), Some(221_000));
        assert_eq!(parse_duration("1:02:03"), Some(3_723_000));
        assert_eq!(parse_duration("5.8M plays"), None);
        assert_eq!(parse_duration("41"), None);
        assert_eq!(parse_duration("18446744073709551:00"), None);
        assert_eq!(parse_duration("99999999999999999999:00"), None);
    }

    #[test]
    fn empty_video_id_falls_back_or_drops() {
        let with_fallback = json!({
            "playlistItemData": {"videoId": ""},
            "flexColumns": [
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [
                    {"text": "Song", "navigationEndpoint": {"watchEndpoint": {"videoId": "abc123"}}}
                ]}}},
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": []}}},
            ],
        });
        assert_eq!(to_track(&with_fallback).unwrap()["id"], "abc123");

        let both_empty = json!({
            "playlistItemData": {"videoId": ""},
            "flexColumns": [
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [
                    {"text": "Song", "navigationEndpoint": {"watchEndpoint": {"videoId": ""}}}
                ]}}},
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": []}}},
            ],
        });
        assert!(to_track(&both_empty).is_none());
    }

    #[test]
    fn fallback_artist_skips_separators_and_duration() {
        let row = item(Some("vid1"), "Track", vec![
            run(" ", None), run(" • ", None), run("&", None), run("3:41", None), run(" Plain Artist ", None),
        ]);
        let t = to_track(row.get("musicResponsiveListItemRenderer").unwrap()).unwrap();
        assert_eq!(t["artist"], "Plain Artist");
    }

    #[test]
    fn big_cover_checks_dimensions() {
        assert_eq!(
            big_cover("https://yt3.googleusercontent.com/abc=w120-h120-l90-rj"),
            "https://yt3.googleusercontent.com/abc=w544-h544-l90-rj"
        );
        for url in [
            "https://example.com/img?a=web&b=1",
            "https://example.com/img=w-h120",
            "https://example.com/img=w120x120",
            "https://example.com/img",
        ] {
            assert_eq!(big_cover(url), url);
        }
    }
}
