//! Сервис `spotify`: плейлист или альбом Spotify по ссылке — без аккаунта и ключей API.
//!
//! Список треков берётся со страницы-виджета (`open.spotify.com/embed/…`): её открывают без входа,
//! в ней лежит JSON с названием, исполнителями и длительностью треков (не больше 100 — так отдаёт
//! сам виджет). Каждый трек затем ищется в каталоге Deezer; найденные возвращаются как треки Deezer,
//! поэтому звук подбирается тем же путём (`resolve` сервиса `spotify` = `resolve` Deezer).
//! Способ неофициальный: если Spotify поменяет страницу, остаётся импорт CSV.

use std::time::Duration;

use serde_json::{Value, json};

use crate::deezer;
use crate::rpc::{GENERAL, NOT_FOUND, RpcError, UNKNOWN_SERVICE};

/// Текст ошибки `-32602` для ссылки, которую мы не разбираем.
pub const NOT_PLAYLIST: &str = "Ссылка не похожа на плейлист или альбом Spotify (open.spotify.com/playlist/…)";
const HOSTS: [&str; 2] = ["open.spotify.com", "play.spotify.com"];
/// Сколько потоков ищут треки в Deezer одновременно: у Deezer лимит ~50 запросов за 5 секунд.
const WORKERS: usize = 2;

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Playlist,
    Album,
}

impl Kind {
    fn path(&self) -> &'static str {
        match self {
            Kind::Playlist => "playlist",
            Kind::Album => "album",
        }
    }
}

/// Трек из виджета: название, исполнители, длительность.
#[derive(Debug, Clone, PartialEq)]
pub struct SpTrack {
    pub title: String,
    pub artists: Vec<String>,
    pub duration_ms: Option<u64>,
}

fn is_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Ссылка → (плейлист/альбом, id). Принимает `open.spotify.com/[intl-xx/]playlist/<id>[?…]`,
/// то же для `album`, и `spotify:playlist:<id>`.
pub fn classify_ref(s: &str) -> Result<(Kind, String), RpcError> {
    let bad = || RpcError::new(UNKNOWN_SERVICE, NOT_PLAYLIST);
    let s = s.trim();
    let kind_of = |k: &str| match k {
        "playlist" => Some(Kind::Playlist),
        "album" => Some(Kind::Album),
        _ => None,
    };
    if let Some(rest) = s.strip_prefix("spotify:") {
        let (k, id) = rest.split_once(':').ok_or_else(bad)?;
        return match kind_of(k) {
            Some(kind) if is_id(id) => Ok((kind, id.to_owned())),
            _ => Err(bad()),
        };
    }
    let rest = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://")).unwrap_or(s);
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let (host, path) = rest.split_once('/').ok_or_else(bad)?;
    if !HOSTS.contains(&host.to_ascii_lowercase().as_str()) {
        return Err(bad());
    }
    let mut segs: Vec<&str> = path.split('/').filter(|x| !x.is_empty()).collect();
    if segs.first().is_some_and(|x| x.starts_with("intl-")) {
        segs.remove(0);
    }
    if segs.first() == Some(&"embed") {
        segs.remove(0);
    }
    match segs.as_slice() {
        [k, id] => match kind_of(k) {
            Some(kind) if is_id(id) => Ok((kind, (*id).to_owned())),
            _ => Err(bad()),
        },
        _ => Err(bad()),
    }
}

/// Страница виджета → (название, треки). `None` — на странице нет ожидаемых данных.
pub fn parse_embed(html: &str) -> Option<(String, Vec<SpTrack>)> {
    const OPEN: &str = r#"<script id="__NEXT_DATA__" type="application/json">"#;
    let start = html.find(OPEN)? + OPEN.len();
    let end = start + html[start..].find("</script>")?;
    let data: Value = serde_json::from_str(&html[start..end]).ok()?;
    let entity = data.pointer("/props/pageProps/state/data/entity")?;
    let title = ["name", "title"]
        .iter()
        .find_map(|k| entity.get(*k).and_then(Value::as_str).filter(|s| !s.trim().is_empty()))
        .unwrap_or("Плейлист Spotify")
        .to_owned();
    let tracks = entity
        .get("trackList")?
        .as_array()?
        .iter()
        .filter(|t| t.get("entityType").and_then(Value::as_str).is_none_or(|ty| ty == "track"))
        .filter_map(|t| {
            let title = t.get("title").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?;
            let subtitle = t.get("subtitle").and_then(Value::as_str).unwrap_or("");
            // Spotify разделяет исполнителей «,\u{a0}»; обычная запятая бывает внутри имени («Tyler, The Creator»).
            let sep = if subtitle.contains(",\u{a0}") { ",\u{a0}" } else { "," };
            let artists = subtitle
                .split(sep)
                .map(str::trim)
                .filter(|a| !a.is_empty())
                .map(str::to_owned)
                .collect();
            let duration_ms = t.get("duration").and_then(Value::as_u64).filter(|d| *d > 0);
            Some(SpTrack { title: title.to_owned(), artists, duration_ms })
        })
        .collect();
    Some((title, tracks))
}

fn norm(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Названия совпадают с точностью до хвоста: «Song (feat. X)», «Song - Remastered 2011».
fn title_matches(want: &str, got: &str) -> bool {
    let (a, b) = (norm(want), norm(got));
    !a.is_empty() && !b.is_empty() && (a == b || a.starts_with(&format!("{b} ")) || b.starts_with(&format!("{a} ")))
}

fn artist_matches(want: &[String], got: &str) -> bool {
    let got = norm(got);
    if got.is_empty() {
        return false;
    }
    want.iter().map(|a| norm(a)).any(|a| !a.is_empty() && (got == a || got.contains(&a) || a.contains(&got)))
}

/// Длительности близки: ±5 с или ±3 % (что больше); неизвестная длительность не мешает.
fn duration_matches(want: Option<u64>, got: Option<u64>) -> bool {
    match (want, got) {
        (Some(w), Some(g)) => w.abs_diff(g) <= 5_000.max(w * 3 / 100),
        _ => true,
    }
}

const VERSION_WORDS: [&str; 8] = ["live", "remix", "instrumental", "karaoke", "cover", "acoustic", "sped up", "slowed"];

fn has_word(hay: &str, word: &str) -> bool {
    format!(" {hay} ").contains(&format!(" {word} "))
}

/// Лучший трек Deezer из выдачи поиска для трека Spotify (треки — в формате протокола).
pub fn pick(t: &SpTrack, candidates: &[Value]) -> Option<Value> {
    let want_title = norm(&t.title);
    candidates
        .iter()
        .filter(|c| {
            let s = |k: &str| c.get(k).and_then(Value::as_str).unwrap_or("");
            title_matches(&t.title, s("title"))
                && artist_matches(&t.artists, s("artist"))
                && duration_matches(t.duration_ms, c.get("duration_ms").and_then(Value::as_u64))
        })
        .min_by_key(|c| {
            let got = norm(c.get("title").and_then(Value::as_str).unwrap_or(""));
            if got == want_title {
                0u8
            } else if VERSION_WORDS.iter().any(|w| has_word(&got, w) && !has_word(&want_title, w)) {
                2
            } else {
                1
            }
        })
        .cloned()
}

/// Поиск Deezer с повтором, если упёрлись в лимит запросов.
fn search_retry(query: &str) -> Result<Vec<Value>, RpcError> {
    let mut wait = Duration::from_millis(1200);
    for attempt in 0..4 {
        match deezer::search(query, 10) {
            Ok(v) => return Ok(v.get("tracks").and_then(Value::as_array).cloned().unwrap_or_default()),
            Err(e) if attempt < 3 && e.message.contains("слишком много") => {
                std::thread::sleep(wait);
                wait *= 2;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(Vec::new())
}

/// Трек Spotify → трек Deezer: сначала точный запрос по полям, потом свободный.
fn find_on_deezer(t: &SpTrack) -> Result<Option<Value>, RpcError> {
    let artist = t.artists.first().map(String::as_str).unwrap_or("");
    let exact = format!("artist:\"{}\" track:\"{}\"", artist.replace('"', ""), t.title.replace('"', ""));
    if let Some(hit) = pick(t, &search_retry(&exact)?) {
        return Ok(Some(hit));
    }
    let free = format!("{artist} {}", t.title);
    Ok(pick(t, &search_retry(&free)?))
}

fn fetch_embed(kind: &Kind, id: &str) -> Result<String, RpcError> {
    let url = format!("https://open.spotify.com/embed/{}/{id}", kind.path());
    let net = |e: &dyn std::fmt::Display| {
        RpcError::new(GENERAL, format!("Spotify не ответил: {}", crate::logic::clip(&e.to_string(), 300)))
    };
    let mut resp = deezer::agent().get(&url).call().map_err(|e| net(&e))?;
    match resp.status().as_u16() {
        200..=299 => {}
        404 => return Err(RpcError::new(NOT_FOUND, "Spotify: плейлист не найден или закрыт")),
        s => return Err(RpcError::new(GENERAL, format!("Spotify ответил HTTP {s}"))),
    }
    resp.body_mut().read_to_string().map_err(|e| net(&e))
}

/// `adapter.playlist` сервиса `spotify`: `{title, tracks, not_found}` — треки Deezer в порядке плейлиста.
pub fn playlist(id_or_url: &str) -> Result<Value, RpcError> {
    let (kind, id) = classify_ref(id_or_url)?;
    let html = fetch_embed(&kind, &id)?;
    let (title, sp_tracks) = parse_embed(&html).ok_or_else(|| {
        RpcError::new(GENERAL, "Не удалось прочитать плейлист Spotify: страница изменилась. Выгрузите его в CSV")
    })?;
    if sp_tracks.is_empty() {
        return Err(RpcError::new(NOT_FOUND, "В плейлисте Spotify нет треков или он закрыт"));
    }
    let chunk = sp_tracks.len().div_ceil(WORKERS).max(1);
    let found: Vec<Result<Option<Value>, RpcError>> = std::thread::scope(|scope| {
        let handles: Vec<_> = sp_tracks
            .chunks(chunk)
            .map(|part| (part.len(), scope.spawn(move || part.iter().map(find_on_deezer).collect::<Vec<_>>())))
            .collect();
        handles
            .into_iter()
            .flat_map(|(len, h)| h.join().unwrap_or_else(|_| (0..len).map(|_| Ok(None)).collect()))
            .collect()
    });
    let mut tracks = Vec::new();
    let mut not_found = 0usize;
    let mut errors = 0usize;
    let mut first_err: Option<RpcError> = None;
    for res in found {
        match res {
            Ok(Some(v)) => tracks.push(v),
            Ok(None) => not_found += 1,
            Err(e) => {
                not_found += 1;
                errors += 1;
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }
    if let Some(e) = first_err {
        if tracks.is_empty() {
            return Err(e);
        }
        crate::rpc::log(format!("spotify {id}: ошибок поиска в Deezer: {errors} ({})", e.message));
    }
    crate::rpc::log(format!("spotify {id}: {} из {} найдено в Deezer", tracks.len(), sp_tracks.len()));
    Ok(json!({"title": title, "tracks": tracks, "not_found": not_found}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_links() {
        let ok = |s: &str| classify_ref(s).unwrap();
        assert_eq!(ok("https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M?si=abc"), (Kind::Playlist, "37i9dQZF1DXcBWIGoYBM5M".into()));
        assert_eq!(ok("open.spotify.com/intl-ru/album/4aawyAB9vmqN3uQ7FjRGTy"), (Kind::Album, "4aawyAB9vmqN3uQ7FjRGTy".into()));
        assert_eq!(ok("https://open.spotify.com/embed/playlist/abc123"), (Kind::Playlist, "abc123".into()));
        assert_eq!(ok("spotify:playlist:abc123"), (Kind::Playlist, "abc123".into()));
        for bad in ["", "https://open.spotify.com/track/abc", "https://example.com/playlist/abc", "spotify:artist:x", "https://open.spotify.com/playlist/a/b"] {
            assert_eq!(classify_ref(bad).unwrap_err().code, UNKNOWN_SERVICE, "{bad}");
        }
    }

    #[test]
    fn parses_embed_page() {
        let data = json!({"props": {"pageProps": {"state": {"data": {"entity": {
            "name": "Mix", "trackList": [
                {"title": "DtMF", "subtitle": "Bad Bunny", "duration": 237117, "entityType": "track"},
                {"title": "Global Warming", "subtitle": "Pitbull,\u{a0}Sensato", "duration": 1000},
                {"title": "Episode", "subtitle": "Pod", "entityType": "episode"},
                {"title": "", "subtitle": "x"}
            ]}}}}}});
        let html = format!(r#"<html><script id="__NEXT_DATA__" type="application/json">{data}</script></html>"#);
        let (title, tracks) = parse_embed(&html).unwrap();
        assert_eq!(title, "Mix");
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[1].artists, ["Pitbull", "Sensato"]);
        assert_eq!(tracks[0].duration_ms, Some(237117));
        assert!(parse_embed("<html></html>").is_none());
    }

    #[test]
    fn picks_matching_deezer_track() {
        let t = SpTrack { title: "Song (feat. B)".into(), artists: vec!["A".into(), "B".into()], duration_ms: Some(200_000) };
        let c = |title: &str, artist: &str, d: u64| json!({"id": title, "title": title, "artist": artist, "duration_ms": d});
        let cands = [c("Song (Live)", "A", 260_000), c("Other", "A", 200_000), c("Song", "A", 201_000)];
        assert_eq!(pick(&t, &cands).unwrap()["id"], "Song");
        assert!(pick(&t, &[c("Song", "Z", 200_000)]).is_none(), "чужой исполнитель");
        assert!(pick(&t, &[c("Song", "A", 240_000)]).is_none(), "другая длительность");
    }

    #[test]
    fn artist_matches_rejects_empty_got() {
        let want = vec!["Artist".to_owned()];
        assert!(!artist_matches(&want, ""));
        assert!(!artist_matches(&want, "   "));
        assert!(!artist_matches(&want, "!!!"));
    }

    #[test]
    fn pick_prefers_exact_and_non_version() {
        let c = |title: &str, artist: &str, d: u64| json!({"id": title, "title": title, "artist": artist, "duration_ms": d});
        let t = SpTrack { title: "Song".into(), artists: vec!["A".into()], duration_ms: Some(200_000) };
        // точное совпадение побеждает Live и Remastered
        let exact = [c("Song (Live)", "A", 200_000), c("Song (Remastered)", "A", 200_000), c("Song", "A", 200_000)];
        assert_eq!(pick(&t, &exact).unwrap()["id"], "Song");
        // без точного совпадения — без слов версий
        let no_exact = [c("Song (Remix)", "A", 200_000), c("Song (Sped Up)", "A", 200_000), c("Song (Remastered)", "A", 200_000)];
        assert_eq!(pick(&t, &no_exact).unwrap()["id"], "Song (Remastered)");
        // слова сравниваются целиком: «Discovery» не считается «cover»
        let whole_word = [c("Song (Discovery)", "A", 200_000), c("Song (Cover)", "A", 200_000)];
        assert_eq!(pick(&t, &whole_word).unwrap()["id"], "Song (Discovery)");
        // при равенстве побеждает первый
        let tie = [c("Song (Bonus)", "A", 200_000), c("Song (Deluxe)", "A", 200_000)];
        assert_eq!(pick(&t, &tie).unwrap()["id"], "Song (Bonus)");
        // слово версии из самого Spotify не штрафуется
        let t_live = SpTrack { title: "Song (Live)".into(), artists: vec!["A".into()], duration_ms: Some(200_000) };
        let live_cands = [c("Song (Live) (Remastered)", "A", 200_000), c("Song (Remix)", "A", 200_000)];
        assert_eq!(pick(&t_live, &live_cands).unwrap()["id"], "Song (Live) (Remastered)");
    }

    #[test]
    fn parse_embed_keeps_comma_in_artist_name() {
        let data = json!({"props": {"pageProps": {"state": {"data": {"entity": {
            "name": "Mix", "trackList": [
                {"title": "EARFQUAKE", "subtitle": "Tyler, The Creator,\u{a0}Playboi Carti", "duration": 190000},
                {"title": "Two", "subtitle": "Alpha, Beta", "duration": 120000}
            ]}}}}}});
        let html = format!(r#"<html><script id="__NEXT_DATA__" type="application/json">{data}</script></html>"#);
        let (_, tracks) = parse_embed(&html).unwrap();
        assert_eq!(tracks[0].artists, ["Tyler, The Creator", "Playboi Carti"]);
        assert_eq!(tracks[1].artists, ["Alpha", "Beta"]);
    }
}
