//! M3U / M3U8: `#EXTM3U`, `#EXTINF`, `#PLAYLIST`, `#EXTALB`, `#EXTART`; остальные `#` игнорируются.

use std::path::Path;

use core_model::{ImportedTrackLine, ParsedPlaylist, PlaylistImportFormat};

use crate::text::{Location, resolve_location, split_artist_title, stem_of};

/// Данные `#EXTINF`, относящиеся к следующему элементу.
struct ExtInf {
    duration_ms: Option<u32>,
    text: String,
}

pub(crate) fn parse(content: &str, base_dir: Option<&Path>) -> ParsedPlaylist {
    let mut name = None;
    let mut lines: Vec<ImportedTrackLine> = Vec::new();
    let mut info: Option<ExtInf> = None;
    let mut album: Option<String> = None;
    let mut ext_artist: Option<String> = None;

    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            info = Some(parse_extinf(rest));
        } else if let Some(value) = line.strip_prefix("#PLAYLIST:") {
            name = non_empty(value);
        } else if let Some(value) = line.strip_prefix("#EXTALB:") {
            album = non_empty(value);
        } else if let Some(value) = line.strip_prefix("#EXTART:") {
            ext_artist = non_empty(value);
        } else if line.starts_with('#') {
            continue;
        } else {
            let Some(location) = resolve_location(line, base_dir) else {
                // Пропущенная строка не должна унести #EXTINF/#EXTALB/#EXTART к следующему треку.
                info = None;
                album = None;
                ext_artist = None;
                continue;
            };
            let stem = stem_of(line);
            let (duration_ms, artist_from_info, title) = match info.take() {
                Some(ExtInf { duration_ms, text }) if !text.is_empty() => {
                    let (artist, title) = split_artist_title(&text);
                    (duration_ms, artist, title)
                }
                Some(ExtInf { duration_ms, .. }) => (duration_ms, None, stem.clone()),
                None => {
                    let (artist, title) = split_artist_title(&stem);
                    (None, artist, title)
                }
            };
            let title = if title.trim().is_empty() { stem } else { title };
            let (path, url) = match location {
                Location::Path(p) => (Some(p), None),
                Location::Url(u) => (None, Some(u)),
            };
            lines.push(ImportedTrackLine {
                line_no: lines.len() as u32 + 1,
                title,
                artist: artist_from_info
                    .or_else(|| ext_artist.take())
                    .unwrap_or_default(),
                album: album.take().unwrap_or_default(),
                duration_ms,
                isrc: None,
                path,
                url,
            });
            ext_artist = None;
        }
    }

    ParsedPlaylist {
        format: PlaylistImportFormat::M3u,
        name,
        lines,
        skipped: 0,
    }
}

/// `#EXTINF:<секунды>[ атрибуты],<текст>`: запятая разделителя — первая вне кавычек.
fn parse_extinf(rest: &str) -> ExtInf {
    let mut in_quotes = false;
    let mut comma = None;
    for (i, c) in rest.char_indices() {
        match c {
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                comma = Some(i);
                break;
            }
            _ => {}
        }
    }
    let (head, text) = match comma {
        Some(i) => (&rest[..i], rest[i + 1..].trim()),
        None => (rest, ""),
    };
    let seconds = head.split_whitespace().next().unwrap_or("");
    // Проверяем уже миллисекунды: огромная длительность не должна насыщаться до u32::MAX.
    let duration_ms = seconds
        .parse::<f64>()
        .ok()
        .map(|v| (v * 1000.0).round())
        .filter(|ms| ms.is_finite() && *ms >= 0.0 && *ms <= f64::from(u32::MAX))
        .map(|ms| ms as u32);
    ExtInf {
        duration_ms,
        text: text.to_string(),
    }
}

fn non_empty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// Текст M3U8 (UTF-8, без BOM): `#EXTM3U`, `#PLAYLIST`, у каждой строки `#EXTINF`
/// (длительность в секундах, «Исполнитель - Название»), `#EXTALB` и путь. Строки без `path`
/// пропускаются — их отбирает вызывающий код.
pub(crate) fn write(name: &str, lines: &[ImportedTrackLine]) -> String {
    let mut out = String::from("#EXTM3U\n");
    let name = one_line(name);
    if !name.is_empty() {
        out.push_str(&format!("#PLAYLIST:{name}\n"));
    }
    for line in lines {
        let Some(path) = line.path.as_deref().map(one_line).filter(|p| !p.is_empty()) else { continue };
        let secs = line.duration_ms.map_or(-1, |ms| i64::from(ms.div_ceil(1000)));
        let (artist, title) = (one_line(&line.artist), one_line(&line.title));
        let text = match (artist.is_empty(), title.is_empty()) {
            (false, false) => format!("{artist} - {title}"),
            (true, false) => title,
            (false, true) => artist,
            (true, true) => String::new(),
        };
        out.push_str(&format!("#EXTINF:{secs},{text}\n"));
        let album = one_line(&line.album);
        if !album.is_empty() {
            out.push_str(&format!("#EXTALB:{album}\n"));
        }
        out.push_str(&path);
        out.push('\n');
    }
    out
}

/// Перевод строки внутри поля сломал бы M3U: заменяем пробелом.
fn one_line(value: &str) -> String {
    value.split(['\r', '\n']).map(str::trim).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ")
}
