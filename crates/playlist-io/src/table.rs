//! CSV/TSV-таблицы (Exportify, TuneMyMusic и похожие). Разделитель определяется по заголовку.

use core_model::{ImportedTrackLine, ParsedPlaylist, PlaylistImportFormat};

use crate::ParseError;

const TITLE: &[&str] = &["track name", "title", "name", "song"];
const ARTIST: &[&str] = &[
    "artist name(s)",
    "artist name",
    "artist",
    "artists",
    "creator",
];
const ALBUM: &[&str] = &["album name", "album", "album name"];
const DURATION_MS: &[&str] = &["duration (ms)", "track duration (ms)"];
const DURATION: &[&str] = &["duration"];
const ISRC: &[&str] = &["isrc"];
const URL: &[&str] = &["track uri", "spotify - id", "url", "uri"];

pub(crate) fn parse(content: &str) -> Result<ParsedPlaylist, ParseError> {
    let delimiter = sniff_delimiter(content);
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .has_headers(true)
        .flexible(true)
        .from_reader(content.as_bytes());
    let headers: Vec<String> = reader
        .headers()
        .map_err(|e| ParseError::Malformed(e.to_string()))?
        .iter()
        .map(|h| h.trim().to_lowercase())
        .collect();

    let title = find_column(&headers, TITLE)
        .ok_or_else(|| ParseError::Malformed("нет колонки с названием трека".into()))?;
    let artist = find_column(&headers, ARTIST);
    let album = find_column(&headers, ALBUM);
    let duration_ms = find_column(&headers, DURATION_MS);
    let duration = find_column(&headers, DURATION);
    let isrc = find_column(&headers, ISRC);
    let url = find_column(&headers, URL);

    let mut lines = Vec::new();
    let mut skipped = 0u32;
    for record in reader.records() {
        let record = record.map_err(|e| ParseError::Malformed(e.to_string()))?;
        let cell =
            |col: Option<usize>| col.and_then(|i| record.get(i)).map(str::trim).unwrap_or("");
        let title_value = cell(Some(title));
        if title_value.is_empty() {
            skipped += 1;
            continue;
        }
        let duration_value = match (duration_ms, duration) {
            (Some(_), _) => parse_ms(cell(duration_ms)),
            (None, Some(_)) => parse_duration_column(cell(duration)),
            (None, None) => None,
        };
        lines.push(ImportedTrackLine {
            line_no: lines.len() as u32 + 1,
            title: title_value.to_string(),
            artist: cell(artist).to_string(),
            album: cell(album).to_string(),
            duration_ms: duration_value,
            isrc: non_empty(cell(isrc)),
            path: None,
            url: non_empty(cell(url)),
        });
    }

    Ok(ParsedPlaylist {
        format: PlaylistImportFormat::Csv,
        name: None,
        lines,
        skipped,
    })
}

/// Есть ли в первой строке колонка с названием трека.
pub(crate) fn looks_like_table(content: &str) -> bool {
    let delimiter = sniff_delimiter(content);
    let first = content.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    first.split(delimiter as char).any(|cell| {
        let cell = cell.trim().trim_matches('"').to_lowercase();
        TITLE.contains(&cell.as_str())
    })
}

/// Разделитель — тот, что чаще встречается в первой строке вне кавычек (по умолчанию `,`).
fn sniff_delimiter(content: &str) -> u8 {
    let first = content.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let count = |wanted: char| -> usize {
        let mut in_quotes = false;
        first
            .chars()
            .filter(|&c| {
                if c == '"' {
                    in_quotes = !in_quotes;
                    false
                } else {
                    !in_quotes && c == wanted
                }
            })
            .count()
    };
    let (commas, semicolons, tabs) = (count(','), count(';'), count('\t'));
    if semicolons > commas && semicolons >= tabs {
        b';'
    } else if tabs > commas && tabs > semicolons {
        b'\t'
    } else {
        b','
    }
}

/// Первая колонка из списка синонимов, найденная в заголовке (порядок синонимов — приоритет).
fn find_column(headers: &[String], aliases: &[&str]) -> Option<usize> {
    aliases
        .iter()
        .find_map(|alias| headers.iter().position(|h| h == alias))
}

/// `m:ss` / `h:mm:ss` → мс; число < 10000 — секунды; иначе мс.
fn parse_duration_column(value: &str) -> Option<u32> {
    if value.is_empty() {
        return None;
    }
    if value.contains(':') {
        let mut total_secs = 0f64;
        for part in value.split(':') {
            total_secs = total_secs * 60.0 + part.trim().parse::<f64>().ok()?;
        }
        return finite_ms(total_secs * 1000.0);
    }
    let number = value.parse::<f64>().ok()?;
    if number < 0.0 {
        return None;
    }
    if number < 10_000.0 {
        finite_ms(number * 1000.0)
    } else {
        finite_ms(number)
    }
}

fn parse_ms(value: &str) -> Option<u32> {
    value
        .parse::<f64>()
        .ok()
        .filter(|v| *v >= 0.0)
        .and_then(finite_ms)
}

/// Мс из дробного значения. `inf`/`NaN` (их принимает парсер f64) и значения вне u32 не годятся:
/// `as u32` от них даёт бессмысленные u32::MAX или 0, поэтому длительность не задаётся.
fn finite_ms(value: f64) -> Option<u32> {
    (value.is_finite() && value >= 0.0 && value <= f64::from(u32::MAX)).then(|| value.round() as u32)
}

fn non_empty(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_string())
}
