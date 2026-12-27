//! Genius (genius.com). Без ключа. Лимит: 1 запрос в секунду (см. `http.rs`).
//!
//! - [`Genius::search_song`] берёт публичный JSON поиска, который использует сам сайт.
//! - [`Genius::lyrics`] скачивает страницу песни и вытаскивает текст из
//!   `<div data-lyrics-container="true">`. HTML разбираем вручную (парсера в крейте нет).
//!   Текст без таймкодов: синхронизированных строк Genius не отдаёт.

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::http::{Http, Service};

const SEARCH_URL: &str = "https://genius.com/api/search/song";
const SITE: &str = "https://genius.com/";
const SEARCH_LIMIT: &str = "5";
/// Атрибут, по которому находим контейнеры текста.
const LYRICS_ATTR: &str = "data-lyrics-container=\"true\"";

/// Песня из результатов поиска. Все поля необязательны: отсутствующее поле — `None`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeniusSong {
    pub id: Option<u64>,
    pub title: Option<String>,
    /// Имя основного исполнителя (`primary_artist.name`).
    pub artist: Option<String>,
    /// Адрес страницы песни на genius.com.
    pub url: Option<String>,
    pub song_art_image_url: Option<String>,
    pub artist_image_url: Option<String>,
    pub lyrics_state: Option<String>,
}

#[derive(Clone)]
pub struct Genius {
    http: Http,
}

impl Genius {
    pub fn new(http: Http) -> Self {
        Self { http }
    }

    /// Поиск по строке «исполнитель название». До 5 результатов; пустой список — ничего не нашли.
    pub fn search_song(&self, title: &str, artist: &str) -> Result<Vec<GeniusSong>> {
        let q = format!("{artist} {title}");
        let params = [("q", q.trim()), ("per_page", SEARCH_LIMIT)];
        match self.http.get_text(Service::Genius, SEARCH_URL, &params)? {
            Some(body) => parse_search(&body),
            None => Ok(Vec::new()),
        }
    }

    /// Текст песни со страницы `url`. `Ok(None)`, если текста нет или адрес не на genius.com.
    pub fn lyrics(&self, url: &str) -> Result<Option<String>> {
        // Адрес берём из ответа поиска: принимаем только собственный сайт Genius.
        if !url.starts_with(SITE) {
            return Ok(None);
        }
        let Some(bytes) = self.http.get_bytes(Service::Genius, url, &[], "text/html")? else {
            return Ok(None);
        };
        Ok(parse_lyrics_html(&String::from_utf8_lossy(&bytes)))
    }
}

// ----------------------------------------------------------------------------
// Поиск (JSON)
// ----------------------------------------------------------------------------

#[derive(Deserialize)]
struct SearchEnvelope {
    #[serde(default)]
    response: SearchBody,
}

#[derive(Deserialize, Default)]
struct SearchBody {
    #[serde(default)]
    sections: Vec<Section>,
}

#[derive(Deserialize)]
struct Section {
    #[serde(default)]
    hits: Vec<Hit>,
}

#[derive(Deserialize)]
struct Hit {
    #[serde(default)]
    result: Option<RawSong>,
}

#[derive(Deserialize)]
struct RawSong {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    song_art_image_url: Option<String>,
    #[serde(default)]
    lyrics_state: Option<String>,
    #[serde(default)]
    primary_artist: Option<RawArtist>,
}

#[derive(Deserialize)]
struct RawArtist {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    image_url: Option<String>,
}

/// Разбор ответа `/api/search/song`: `response.sections[].hits[].result`.
pub fn parse_search(json: &str) -> Result<Vec<GeniusSong>> {
    let env: SearchEnvelope = serde_json::from_str(json)?;
    Ok(env
        .response
        .sections
        .into_iter()
        .flat_map(|s| s.hits)
        .filter_map(|h| h.result)
        .map(GeniusSong::from)
        .collect())
}

impl From<RawSong> for GeniusSong {
    fn from(r: RawSong) -> Self {
        let artist = r.primary_artist;
        Self {
            id: r.id,
            title: r.title,
            artist: artist.as_ref().and_then(|a| a.name.clone()),
            url: r.url,
            song_art_image_url: r.song_art_image_url,
            artist_image_url: artist.and_then(|a| a.image_url),
            lyrics_state: r.lyrics_state,
        }
    }
}

// ----------------------------------------------------------------------------
// Текст песни (HTML)
// ----------------------------------------------------------------------------

/// Текст песни из HTML страницы песни. `None`, если контейнеров с текстом нет или текст пуст.
pub fn parse_lyrics_html(html: &str) -> Option<String> {
    let mut raw = String::new();
    for block in lyrics_blocks(html) {
        raw.push_str(&html_to_text(block));
        raw.push('\n');
    }
    let text = tidy(&raw);
    (!text.is_empty()).then_some(text)
}

/// Содержимое каждого `<div data-lyrics-container="true">`, включая вложенные `div`.
fn lyrics_blocks(html: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut pos = 0;
    while let Some(rel) = html[pos..].find(LYRICS_ATTR) {
        let attr_at = pos + rel;
        // Следующий поиск всегда начинается правее найденного атрибута: иначе цикл зависнет.
        let after_attr = attr_at + LYRICS_ATTR.len();
        // Блок берём только если атрибут стоит внутри открывающего тега `<div …>`
        // (а не, например, в скрипте после уже закрытого `<div>…</div>`).
        let open_tag_end = html[..attr_at]
            .rfind("<div")
            .and_then(|open_at| html[open_at..].find('>').map(|gt| open_at + gt))
            .filter(|&gt| gt > attr_at);
        let Some(gt) = open_tag_end else {
            pos = after_attr;
            continue;
        };
        let body_start = gt + 1;
        let (body_end, next) = match matching_close(&html[body_start..]) {
            Some(rel_close) => (body_start + rel_close, body_start + rel_close + "</div>".len()),
            None => (html.len(), html.len()),
        };
        blocks.push(&html[body_start..body_end]);
        pos = next.max(after_attr);
    }
    blocks
}

/// Смещение закрывающего `</div>` для блока, у которого уже открыт один `div` (глубина 1).
/// Открывающие `div` между ними увеличивают глубину. `None`, если закрытия нет.
fn matching_close(body: &str) -> Option<usize> {
    let mut depth: usize = 1;
    let mut i = 0;
    loop {
        let rest = &body[i..];
        let close = rest.find("</div>")?;
        let opens = rest[..close]
            .match_indices("<div")
            .filter(|(p, _)| is_tag_end(rest.as_bytes().get(p + 4).copied()))
            .count();
        depth += opens;
        depth -= 1;
        if depth == 0 {
            return Some(i + close);
        }
        i += close + "</div>".len();
    }
}

/// Символ после `<div` означает настоящий тег (`<div>`, `<div class=…`), а не `<divider`.
fn is_tag_end(b: Option<u8>) -> bool {
    matches!(b, Some(b' ' | b'>' | b'\t' | b'\n' | b'\r'))
}

/// Превращает фрагмент HTML в текст: `<br>` становится переводом строки, остальные теги
/// убираются, сущности декодируются.
fn html_to_text(block: &str) -> String {
    let mut out = String::with_capacity(block.len());
    let mut rest = block;
    while let Some(lt) = rest.find('<') {
        push_text(&rest[..lt], &mut out);
        let after = &rest[lt..];
        let Some(gt) = after.find('>') else {
            // Незакрытый тег в конце: отбрасываем хвост.
            rest = "";
            break;
        };
        if is_br(&after[1..gt]) {
            out.push('\n');
        }
        rest = &after[gt + 1..];
    }
    push_text(rest, &mut out);
    out
}

/// Текст между тегами. Переводы строк в исходнике — это форматирование HTML, а не разрыв
/// строки (строки дают только `<br>`), поэтому заменяем их пробелами.
fn push_text(seg: &str, out: &mut String) {
    decode_entities(&seg.replace(['\r', '\n'], " "), out);
}

/// Содержимое тега (без скобок) — это `br`, `br/`, `br /`?
fn is_br(tag: &str) -> bool {
    tag.trim().trim_end_matches('/').trim().eq_ignore_ascii_case("br")
}

/// Декодирует именованные и числовые сущности; неизвестные оставляет как есть.
fn decode_entities(s: &str, out: &mut String) {
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        let decoded = tail
            .find(';')
            .filter(|&semi| semi <= 10)
            .and_then(|semi| decode_entity(&tail[1..semi]).map(|c| (c, semi)));
        match decoded {
            Some((c, semi)) => {
                out.push(c);
                rest = &tail[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
}

fn decode_entity(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "nbsp" => Some(' '),
        _ => {
            let num = name.strip_prefix('#')?;
            let code = match num.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => num.parse::<u32>().ok()?,
            };
            char::from_u32(code)
        }
    }
}

/// Чистит текст: убирает строку-шапку Genius («N Contributors…» / «…Lyrics»), обрезает
/// пробелы у строк, не даёт больше двух пустых строк подряд и срезает пустоту по краям.
fn tidy(raw: &str) -> String {
    let mut lines: Vec<&str> = raw.lines().collect();
    if let Some(i) = lines.iter().position(|l| !l.trim().is_empty())
        && is_header(lines[i])
    {
        lines.remove(i);
    }

    let mut kept: Vec<&str> = Vec::new();
    let mut blank_run = 0usize;
    for line in lines {
        let line = line.trim();
        if line.is_empty() {
            blank_run += 1;
            if blank_run <= 2 && !kept.is_empty() {
                kept.push("");
            }
        } else {
            blank_run = 0;
            kept.push(line);
        }
    }
    while kept.last() == Some(&"") {
        kept.pop();
    }
    kept.join("\n")
}

fn is_header(line: &str) -> bool {
    let t = line.trim();
    t.contains("Contributors") || t.ends_with("Lyrics")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEARCH_JSON: &str = r#"{
        "meta": {"status": 200},
        "response": {"sections": [
            {"type": "song", "hits": [
                {"type": "song", "index": "song", "result": {
                    "id": 3, "title": "Get Lucky", "lyrics_state": "complete",
                    "url": "https://genius.com/Daft-punk-get-lucky-lyrics",
                    "song_art_image_url": "https://images.genius.com/a.jpg",
                    "unknown_field": [1, 2, 3],
                    "primary_artist": {"name": "Daft Punk", "image_url": "https://images.genius.com/b.jpg", "id": 9}
                }}
            ]},
            {"type": "artist", "hits": []}
        ]}
    }"#;

    #[test]
    fn parses_search_hits() {
        let songs = parse_search(SEARCH_JSON).unwrap();
        assert_eq!(songs.len(), 1);
        let s = &songs[0];
        assert_eq!(s.id, Some(3));
        assert_eq!(s.title.as_deref(), Some("Get Lucky"));
        assert_eq!(s.artist.as_deref(), Some("Daft Punk"));
        assert_eq!(s.url.as_deref(), Some("https://genius.com/Daft-punk-get-lucky-lyrics"));
        assert_eq!(s.song_art_image_url.as_deref(), Some("https://images.genius.com/a.jpg"));
        assert_eq!(s.artist_image_url.as_deref(), Some("https://images.genius.com/b.jpg"));
        assert_eq!(s.lyrics_state.as_deref(), Some("complete"));
    }

    #[test]
    fn missing_fields_become_none() {
        let json = r#"{"response": {"sections": [{"hits": [{"result": {"title": "Only"}}, {"no_result": true}]}]}}"#;
        let songs = parse_search(json).unwrap();
        assert_eq!(songs.len(), 1);
        assert_eq!(songs[0].title.as_deref(), Some("Only"));
        assert_eq!(songs[0].url, None);
        assert_eq!(songs[0].artist, None);
    }

    #[test]
    fn empty_response_gives_no_songs() {
        assert!(parse_search(r#"{"response": {"sections": []}}"#).unwrap().is_empty());
        assert!(parse_search("{}").unwrap().is_empty());
    }

    #[test]
    fn extracts_lyrics_with_nested_divs_and_breaks() {
        let html = r#"<html><body>
            <div class="x"><div data-lyrics-container="true" class="Lyrics__Container">
                <div class="inner"><span>First</span> line<br/>Second&#x27;s line<br>
                <a href="/x"><span>Linked</span></a><br />Tom &amp; Jerry &lt;3<br/></div>
                <div>More</div>
            </div></div>
            <div>Outside text</div>
        </body></html>"#;
        let text = parse_lyrics_html(html).unwrap();
        assert_eq!(text, "First line\nSecond's line\nLinked\nTom & Jerry <3\nMore");
    }

    #[test]
    fn several_containers_are_joined_and_header_is_dropped() {
        let html = r#"<div data-lyrics-container="true">5 Contributors&#8230;Get Lucky Lyrics<br/>Like the sun</div>
            <div data-lyrics-container="true">Hold on<br/><br/><br/><br/>Long way</div>"#;
        let text = parse_lyrics_html(html).unwrap();
        assert_eq!(text, "Like the sun\nHold on\n\n\nLong way");
    }

    #[test]
    fn no_container_or_empty_text_is_none() {
        assert_eq!(parse_lyrics_html("<html><div>no lyrics here</div></html>"), None);
        assert_eq!(parse_lyrics_html(r#"<div data-lyrics-container="true">  <br/> </div>"#), None);
    }

    #[test]
    fn tag_named_divider_does_not_close_block() {
        let html = r#"<div data-lyrics-container="true"><divider>x</divider>Line</div>after"#;
        assert_eq!(parse_lyrics_html(html).unwrap(), "xLine");
    }

    #[test]
    fn attribute_outside_open_tag_does_not_hang_or_yield_blocks() {
        // Атрибут в скрипте после закрытого `<div>`: раньше `pos` откатывался назад и цикл не кончался.
        let html = r#"<div>a</div><script>var s = 'data-lyrics-container="true"';</script>"#;
        assert_eq!(parse_lyrics_html(html), None);
        // Настоящий контейнер после такого мусора по-прежнему читается.
        let html = r#"<div>a</div><script>'data-lyrics-container="true"'</script><div data-lyrics-container="true">Hi</div>"#;
        assert_eq!(parse_lyrics_html(html).unwrap(), "Hi");
    }

    #[test]
    fn decodes_entities() {
        let mut out = String::new();
        decode_entities("a&amp;b &quot;q&quot; &#39;&#x27; &nbsp;&#8217;&unknown; &amp;lt;", &mut out);
        assert_eq!(out, "a&b \"q\" ''  \u{2019}&unknown; &lt;");
    }

    #[test]
    fn foreign_host_is_refused_without_network() {
        let g = Genius::new(Http::new());
        assert_eq!(g.lyrics("https://example.com/lyrics").unwrap(), None);
    }

    /// Живой запрос к genius.com. Запуск вручную: `cargo test -p metadata -- --ignored genius_live`.
    #[test]
    #[ignore = "живой запрос к genius.com"]
    fn genius_live() {
        let g = Genius::new(Http::new());
        let hits = g.search_song("Get Lucky", "Daft Punk").unwrap();
        let song = hits
            .iter()
            .find(|s| s.artist.as_deref().is_some_and(|a| a.contains("Daft Punk")) && s.url.is_some())
            .expect("Genius: нет попадания для Daft Punk - Get Lucky");
        let text = g.lyrics(song.url.as_deref().unwrap()).unwrap().expect("Genius: текст не найден");
        println!("genius live: lines={} first={:?}", text.lines().count(), text.lines().next());
        assert!(text.lines().count() > 3);
    }
}
