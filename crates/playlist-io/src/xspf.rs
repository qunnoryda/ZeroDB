//! XSPF: `<playlist><title>`, `<trackList><track>` с `location`, `title`, `creator`, `album`,
//! `duration` (мс), `identifier` (`isrc:`).

use std::path::Path;

use core_model::{ImportedTrackLine, ParsedPlaylist, PlaylistImportFormat};
use quick_xml::events::Event;
use quick_xml::reader::Reader;

use crate::ParseError;
use crate::text::{Location, resolve_location, stem_of};

#[derive(Default)]
struct TrackAcc {
    location: Option<String>,
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    duration_ms: Option<u32>,
    isrc: Option<String>,
}

pub(crate) fn parse(content: &str, base_dir: Option<&Path>) -> Result<ParsedPlaylist, ParseError> {
    let mut reader = Reader::from_str(content);
    reader.config_mut().trim_text(false);

    let mut stack: Vec<String> = Vec::new();
    let mut buf = String::new();
    let mut name = None;
    let mut track: Option<TrackAcc> = None;
    let mut lines: Vec<ImportedTrackLine> = Vec::new();
    let mut skipped = 0u32;

    loop {
        let event = reader
            .read_event()
            .map_err(|e| ParseError::Malformed(e.to_string()))?;
        match event {
            Event::Eof => break,
            Event::Start(e) => {
                stack.push(String::from_utf8_lossy(e.local_name().as_ref()).into_owned());
                buf.clear();
                if stack.len() == 3 && stack[2] == "track" {
                    track = Some(TrackAcc::default());
                }
            }
            Event::End(e) => {
                let local = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                let depth = stack.len();
                let value = buf.trim().to_string();
                buf.clear();
                if depth == 2 && local == "title" && name.is_none() {
                    name = non_empty(&value);
                } else if depth == 4 {
                    if let Some(acc) = track.as_mut() {
                        match local.as_str() {
                            "location" if acc.location.is_none() => {
                                acc.location = non_empty(&value)
                            }
                            "title" => acc.title = non_empty(&value),
                            "creator" => acc.artist = non_empty(&value),
                            "album" => acc.album = non_empty(&value),
                            "duration" => acc.duration_ms = value.parse().ok(),
                            "identifier" => acc.isrc = isrc_from_identifier(&value),
                            _ => {}
                        }
                    }
                } else if depth == 3
                    && local == "track"
                    && let Some(acc) = track.take()
                {
                    if acc.title.is_none() && acc.location.is_none() {
                        skipped += 1;
                    } else {
                        lines.push(build_line(acc, lines.len() as u32 + 1, base_dir));
                    }
                }
                stack.pop();
            }
            Event::Text(t) => {
                let text = t
                    .decode()
                    .map_err(|e| ParseError::Malformed(e.to_string()))?;
                buf.push_str(&text);
            }
            Event::GeneralRef(r) => {
                let raw = r.into_inner();
                let reference = String::from_utf8_lossy(&raw);
                let reference: &str = &reference;
                match resolve_reference(reference) {
                    Some(ch) => buf.push_str(&ch),
                    None => {
                        buf.push('&');
                        buf.push_str(reference);
                        buf.push(';');
                    }
                }
            }
            Event::CData(c) => {
                buf.push_str(&String::from_utf8_lossy(&c.into_inner()));
            }
            _ => {}
        }
    }

    Ok(ParsedPlaylist {
        format: PlaylistImportFormat::Xspf,
        name,
        lines,
        skipped,
    })
}

fn build_line(acc: TrackAcc, line_no: u32, base_dir: Option<&Path>) -> ImportedTrackLine {
    let (path, url) = match acc
        .location
        .as_deref()
        .and_then(|loc| resolve_location(loc, base_dir))
    {
        Some(Location::Path(p)) => (Some(p), None),
        Some(Location::Url(u)) => (None, Some(u)),
        None => (None, None),
    };
    let title = acc
        .title
        .or_else(|| acc.location.as_deref().map(stem_of))
        .unwrap_or_default();
    ImportedTrackLine {
        line_no,
        title,
        artist: acc.artist.unwrap_or_default(),
        album: acc.album.unwrap_or_default(),
        duration_ms: acc.duration_ms,
        isrc: acc.isrc,
        path,
        url,
    }
}

fn isrc_from_identifier(value: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    let pos = lower.find("isrc:")?;
    non_empty(&value[pos + 5..])
}

/// Числовая ссылка (`&#...;`) или предопределённая/XML-сущность.
fn resolve_reference(reference: &str) -> Option<String> {
    if let Some(num) = reference.strip_prefix('#') {
        let code = match num.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => num.parse::<u32>().ok()?,
        };
        return char::from_u32(code).map(|c| c.to_string());
    }
    quick_xml::escape::resolve_xml_entity(reference).map(str::to_string)
}

fn non_empty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}
