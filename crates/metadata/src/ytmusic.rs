//! YouTube Music: поиск песни и «радио песни» — до 49 похожих треков, ближайшие первыми.
//!
//! Это внутренний API сайта music.youtube.com, без ключа и без документации: ответ может измениться
//! или не прийти. Тот, кто зовёт, обязан обходиться без него. Поиск для пользователя идёт через адаптер
//! (`adapter-ytdlp/src/ytmusic.rs`), здесь — только то, что нужно подбору.

use serde_json::{Value, json};

use crate::error::Result;
use crate::http::{Http, Service};

const BASE: &str = "https://music.youtube.com/youtubei/v1";
const ORIGIN: &str = "https://music.youtube.com";
const CLIENT_VERSION: &str = "1.20251201.01.00";
/// Фильтр выдачи «Песни» (параметр `params` сайта).
const SONGS_FILTER: &str = "EgWKAQIIAWoKEAkQBRAKEAMQBA%3D%3D";

/// Песня YouTube Music.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct YtTrack {
    pub video_id: String,
    pub title: String,
    /// Исполнители через запятую, главный первым.
    pub artist: String,
    pub album: Option<String>,
    /// 0 — неизвестна.
    pub duration_s: u32,
    pub cover: Option<String>,
}

#[derive(Clone)]
pub struct YtMusic {
    http: Http,
}

impl YtMusic {
    pub fn new(http: Http) -> Self {
        Self { http }
    }

    /// Песни по запросу, до `limit`.
    pub fn search_songs(&self, query: &str, limit: usize) -> Result<Vec<YtTrack>> {
        let answer = self.post("search", json!({ "query": query, "params": SONGS_FILTER }))?;
        let mut found = parse_songs(&answer);
        found.truncate(limit);
        Ok(found)
    }

    /// Радио песни. Сама песня обычно стоит в ответе первой: её убирает тот, кто зовёт.
    pub fn song_radio(&self, video_id: &str) -> Result<Vec<YtTrack>> {
        let list = format!("RDAMVM{video_id}");
        let answer = self.post("next", json!({ "videoId": video_id, "playlistId": list, "isAudioOnly": true }))?;
        Ok(parse_radio(&answer))
    }

    fn post(&self, method: &str, mut body: Value) -> Result<Value> {
        body["context"] = json!({ "client": { "clientName": "WEB_REMIX", "clientVersion": CLIENT_VERSION, "hl": "en" } });
        let url = format!("{BASE}/{method}?prettyPrint=false");
        let text = self.http.post_json(Service::YtMusic, &url, ORIGIN, &body.to_string())?;
        Ok(serde_json::from_str(&text)?)
    }
}

/// Номер видео YouTube: 11 знаков.
pub fn is_video_id(id: &str) -> bool {
    id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Все объекты с ключом `name` по порядку.
fn collect<'a>(v: &'a Value, name: &str, out: &mut Vec<&'a Value>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                if k == name { out.push(x) } else { collect(x, name, out) }
            }
        }
        Value::Array(a) => a.iter().for_each(|x| collect(x, name, out)),
        _ => {}
    }
}

fn runs<'a>(v: &'a Value, path: &str) -> &'a [Value] {
    v.pointer(path).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn text(run: &Value) -> &str {
    run.get("text").and_then(Value::as_str).unwrap_or_default()
}

fn joined(v: &Value, path: &str) -> String {
    runs(v, path).iter().map(text).collect::<String>().trim().to_owned()
}

fn is_album(run: &Value) -> bool {
    run.pointer("/navigationEndpoint/browseEndpoint/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType")
        .and_then(Value::as_str)
        == Some("MUSIC_PAGE_TYPE_ALBUM")
}

/// «3:41» или «1:02:03» → секунды.
fn seconds(s: &str) -> Option<u32> {
    let parts: Vec<u32> = s.trim().split(':').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    parts.iter().try_fold(0u32, |acc, p| acc.checked_mul(60)?.checked_add(*p))
}

/// Обложка побольше: у картинок Google размер — в конце адреса. Миниатюры видео остаются как есть.
fn cover(item: &Value, path: &str) -> Option<String> {
    let url = runs(item, path).last()?.get("url")?.as_str()?;
    let sized = url.rfind("=w").filter(|i| url[i + 2..].starts_with(|c: char| c.is_ascii_digit()));
    Some(sized.map_or_else(|| url.to_owned(), |i| format!("{}=w544-h544-l90-rj", &url[..i])))
}

/// Подпись «A, B & C • Альбом • 3:41» → исполнители, альбом, длительность.
fn byline(line: &[Value]) -> (String, Option<String>, Option<u32>) {
    let artists: Vec<&str> = line
        .iter()
        .map(|r| text(r).trim())
        .take_while(|t| *t != "•")
        .filter(|t| !matches!(*t, "" | "," | "&"))
        .collect();
    let album = line.iter().find(|r| is_album(r)).map(|r| text(r).trim().to_owned()).filter(|a| !a.is_empty());
    (artists.join(", "), album, line.iter().rev().find_map(|r| seconds(text(r))))
}

fn unique(tracks: impl Iterator<Item = YtTrack>) -> Vec<YtTrack> {
    let mut seen = std::collections::HashSet::new();
    tracks
        .filter(|t| is_video_id(&t.video_id) && !t.title.is_empty() && !t.artist.is_empty())
        .filter(|t| seen.insert(t.video_id.clone()))
        .collect()
}

/// Ответ `search` с фильтром «Песни».
pub fn parse_songs(v: &Value) -> Vec<YtTrack> {
    let mut rows = Vec::new();
    collect(v, "musicResponsiveListItemRenderer", &mut rows);
    let column = |n: usize| format!("/flexColumns/{n}/musicResponsiveListItemFlexColumnRenderer/text/runs");
    unique(rows.into_iter().map(|row| {
        let id = row.pointer("/playlistItemData/videoId").and_then(Value::as_str).unwrap_or_default();
        let (artist, album, duration) = byline(runs(row, &column(1)));
        YtTrack {
            video_id: id.to_owned(),
            title: joined(row, &column(0)),
            artist,
            album,
            duration_s: duration.unwrap_or(0),
            cover: cover(row, "/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails"),
        }
    }))
}

/// Ответ `next`: очередь радио.
pub fn parse_radio(v: &Value) -> Vec<YtTrack> {
    let mut rows = Vec::new();
    collect(v, "playlistPanelVideoRenderer", &mut rows);
    unique(rows.into_iter().map(|row| {
        let (artist, album, _) = byline(runs(row, "/longBylineText/runs"));
        YtTrack {
            video_id: row.get("videoId").and_then(Value::as_str).unwrap_or_default().to_owned(),
            title: joined(row, "/title/runs"),
            artist,
            album,
            duration_s: seconds(&joined(row, "/lengthText/runs")).unwrap_or(0),
            cover: cover(row, "/thumbnail/thumbnails"),
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn album(name: &str) -> Value {
        json!({ "text": name, "navigationEndpoint": { "browseEndpoint": { "browseEndpointContextSupportedConfigs": {
            "browseEndpointContextMusicConfig": { "pageType": "MUSIC_PAGE_TYPE_ALBUM" } } } } })
    }

    fn row(id: &str, title: &str) -> Value {
        json!({ "playlistPanelVideoRenderer": {
            "videoId": id,
            "title": { "runs": [{ "text": title }] },
            "longBylineText": { "runs": [
                { "text": "Главный" }, { "text": ", " }, { "text": "Второй" }, { "text": " & " }, { "text": "Третий" },
                { "text": " • " }, album("Альбом"), { "text": " • " }, { "text": "2020" }] },
            "lengthText": { "runs": [{ "text": "3:41" }] },
            "thumbnail": { "thumbnails": [{ "url": "https://lh3.googleusercontent.com/x=w60-h60-l90-rj" }] }
        } })
    }

    #[test]
    fn radio_rows_become_tracks() {
        let v = json!({ "contents": { "a": [row("aaaaaaaaaaa", "Одна"), row("aaaaaaaaaaa", "Повтор"), row("плохой", "Без номера"),
            { "wrapper": { "primaryRenderer": row("bbbbbbbbbbb", "Вложенная") } }] } });
        let list = parse_radio(&v);
        assert_eq!(list.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(), ["Одна", "Вложенная"]);
        assert_eq!(list[0].artist, "Главный, Второй, Третий");
        assert_eq!(list[0].album.as_deref(), Some("Альбом"));
        assert_eq!(list[0].duration_s, 221);
        assert_eq!(list[0].cover.as_deref(), Some("https://lh3.googleusercontent.com/x=w544-h544-l90-rj"));
        assert!(parse_radio(&json!({ "error": "что угодно" })).is_empty());
    }

    #[test]
    fn search_rows_become_tracks() {
        let col = |runs: Value| json!({ "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": runs } } });
        let v = json!({ "x": [{ "musicResponsiveListItemRenderer": {
            "playlistItemData": { "videoId": "ccccccccccc" },
            "flexColumns": [
                col(json!([{ "text": "Песня" }])),
                col(json!([{ "text": "Группа" }, { "text": " • " }, album("Диск"), { "text": " • " }, { "text": "1:02:03" }]))]
        } }] });
        let t = &parse_songs(&v)[0];
        assert_eq!((t.title.as_str(), t.artist.as_str(), t.duration_s), ("Песня", "Группа", 3723));
        assert_eq!((t.album.as_deref(), t.cover.as_deref()), (Some("Диск"), None));
    }
}
