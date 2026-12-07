//! Декодирование текста и разрешение путей/URL строк плейлиста.

use std::path::Path;

use percent_encoding::percent_decode_str;

/// Что означает ссылка из плейлиста.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Location {
    Path(String),
    Url(String),
}

/// UTF-8 (с BOM или без), UTF-16 LE/BE с BOM; иначе Windows-1251.
pub(crate) fn decode_text(bytes: &[u8]) -> String {
    let encoding = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        encoding_rs::UTF_8
    } else if bytes.starts_with(&[0xFF, 0xFE]) {
        encoding_rs::UTF_16LE
    } else if bytes.starts_with(&[0xFE, 0xFF]) {
        encoding_rs::UTF_16BE
    } else if let Ok(valid) = std::str::from_utf8(bytes) {
        return valid.to_owned();
    } else {
        encoding_rs::WINDOWS_1251
    };
    encoding.decode(bytes).0.into_owned()
}

pub(crate) fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Часть ключа `meta:`: нижний регистр, без краёв, пробелы схлопнуты.
pub(crate) fn normalize_key_part(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub(crate) fn starts_with_ci(value: &str, prefix: &str) -> bool {
    value.len() >= prefix.len()
        && value.is_char_boundary(prefix.len())
        && value[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// Строка похожа на ссылку или путь к аудиофайлу (для определения формата по содержимому).
pub(crate) fn looks_like_entry(line: &str) -> bool {
    if line.contains("://") || starts_with_ci(line, "file:") || starts_with_ci(line, "spotify:") {
        return true;
    }
    if line.starts_with("\\\\") || is_drive_absolute(line) {
        return true;
    }
    let lower = line.to_ascii_lowercase();
    const AUDIO: [&str; 10] = [
        ".mp3", ".flac", ".ogg", ".m4a", ".wav", ".opus", ".aac", ".wma", ".ape", ".wv",
    ];
    AUDIO.iter().any(|ext| lower.ends_with(ext))
}

/// Разрешает ссылку строки плейлиста. Относительные пути соединяются с `base_dir`.
pub(crate) fn resolve_location(raw: &str, base_dir: Option<&Path>) -> Option<Location> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if starts_with_ci(raw, "file:") {
        return Some(Location::Path(file_uri_to_path(raw)));
    }
    if raw.contains("://") || starts_with_ci(raw, "spotify:") {
        return Some(Location::Url(raw.to_string()));
    }
    if raw.starts_with('/') || raw.starts_with('\\') || is_drive_absolute(raw) {
        return Some(Location::Path(normalize_path(raw)));
    }
    let joined = match base_dir
        .map(|b| b.to_string_lossy().into_owned())
        .filter(|b| !b.is_empty())
    {
        Some(base) => format!("{base}\\{raw}"),
        None => raw.to_string(),
    };
    Some(Location::Path(normalize_path(&joined)))
}

/// `file:///C:/a%20b.mp3` → `C:\a b.mp3`; `file://server/share/x` → `\\server\share\x`.
fn file_uri_to_path(raw: &str) -> String {
    let rest = &raw[5..];
    let (had_authority, rest) = match rest.strip_prefix("//") {
        Some(r) => (true, r),
        None => (false, rest),
    };
    let has_drive_after_slash = rest.starts_with('/') && rest.as_bytes().get(2) == Some(&b':');
    let (rest, unc) = if has_drive_after_slash {
        (&rest[1..], false)
    } else {
        (
            rest,
            had_authority && !rest.starts_with('/') && !rest.is_empty(),
        )
    };
    let decoded = percent_decode_str(rest).decode_utf8_lossy().into_owned();
    let normalized = normalize_path(&decoded);
    if unc {
        format!("\\\\{normalized}")
    } else {
        normalized
    }
}

fn is_drive_absolute(value: &str) -> bool {
    let b = value.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

/// Лексическая нормализация Windows-пути: `/` → `\`, убираются `.` и `..`, без обращения к ФС.
pub(crate) fn normalize_path(raw: &str) -> String {
    let s = raw.replace('/', "\\");
    let (prefix, rest): (String, &str) =
        if s.len() >= 2 && s.as_bytes()[1] == b':' && s.as_bytes()[0].is_ascii_alphabetic() {
            (s[..2].to_string(), &s[2..])
        } else if let Some(stripped) = s.strip_prefix("\\\\") {
            ("\\\\".to_string(), stripped)
        } else {
            (String::new(), &s[..])
        };
    let rooted = rest.starts_with('\\');
    let mut parts: Vec<&str> = Vec::new();
    for seg in rest.split('\\') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else if prefix.is_empty() && !rooted {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let root = if rooted { "\\" } else { "" };
    format!("{prefix}{root}{}", parts.join("\\"))
}

/// `Исполнитель - Название` → (исполнитель, название); без разделителя — (None, весь текст).
pub(crate) fn split_artist_title(text: &str) -> (Option<String>, String) {
    let text = text.trim();
    match text.split_once(" - ") {
        Some((artist, title)) if !artist.trim().is_empty() && !title.trim().is_empty() => {
            (Some(artist.trim().to_string()), title.trim().to_string())
        }
        _ => (None, text.to_string()),
    }
}

/// Имя файла (или последний сегмент URL) без расширения.
pub(crate) fn stem_of(raw: &str) -> String {
    let last = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let decoded = percent_decode_str(last).decode_utf8_lossy().into_owned();
    match decoded.rsplit_once('.') {
        Some((stem, ext))
            if !stem.is_empty() && !ext.is_empty() && ext.len() <= 5 && !ext.contains(' ') =>
        {
            stem.to_string()
        }
        _ => decoded,
    }
}
