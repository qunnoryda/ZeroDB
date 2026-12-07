//! Разбор файлов плейлистов (M3U/M3U8, XSPF, CSV/TXT-таблицы) в `ParsedPlaylist`.
//!
//! Без UI и БД: только чтение файла, определение формата и разбор. Сопоставление с фонотекой
//! делает ядро. Ошибки — текст для пользователя на русском языке.

#![forbid(unsafe_code)]

mod m3u;
mod table;
mod text;
mod xspf;

use std::path::Path;

use core_model::{ImportedTrackLine, ParsedPlaylist, PlaylistImportFormat};

/// Ошибка разбора плейлиста.
#[derive(thiserror::Error, Debug)]
pub enum ParseError {
    #[error("Не удалось прочитать файл: {0}")]
    Io(#[from] std::io::Error),
    #[error("Не удалось распознать формат файла")]
    UnknownFormat,
    #[error("Плейлист пуст")]
    Empty,
    #[error("Файл плейлиста повреждён: {0}")]
    Malformed(String),
}

/// Читает файл, определяет формат и разбирает его. Относительные пути разрешаются относительно
/// папки файла. Если в файле нет названия, используется имя файла без расширения.
pub fn parse_file(path: &Path) -> Result<ParsedPlaylist, ParseError> {
    let bytes = std::fs::read(path)?;
    let format = detect_format(path, &bytes).ok_or(ParseError::UnknownFormat)?;
    let base_dir = path.parent();
    let mut parsed = parse_bytes(&bytes, format, base_dir)?;
    if parsed.name.is_none() {
        parsed.name = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.trim().is_empty());
    }
    Ok(parsed)
}

/// Текст плейлиста M3U8 для экспорта (UTF-8). В файл попадают только строки с `path`.
pub fn write_m3u(name: &str, lines: &[ImportedTrackLine]) -> String {
    m3u::write(name, lines)
}

/// Разбирает содержимое уже прочитанного файла заданного формата.
///
/// `base_dir` — папка плейлиста для относительных путей. Пустой плейлист (нет текста или нет
/// ни одной строки) даёт `ParseError::Empty`. `PlaylistImportFormat::Json` не поддерживается.
pub fn parse_bytes(
    bytes: &[u8],
    format: PlaylistImportFormat,
    base_dir: Option<&Path>,
) -> Result<ParsedPlaylist, ParseError> {
    let base_dir = base_dir.filter(|b| !b.as_os_str().is_empty());
    let content = text::normalize_newlines(&text::decode_text(bytes));
    if content.trim().is_empty() {
        return Err(ParseError::Empty);
    }
    let parsed = match format {
        PlaylistImportFormat::M3u => m3u::parse(&content, base_dir),
        PlaylistImportFormat::Xspf => xspf::parse(&content, base_dir)?,
        PlaylistImportFormat::Csv => table::parse(&content)?,
        PlaylistImportFormat::Json => return Err(ParseError::UnknownFormat),
    };
    if parsed.lines.is_empty() {
        return Err(ParseError::Empty);
    }
    Ok(parsed)
}

/// Формат по расширению; для `.txt`, неизвестных и отсутствующих расширений — по содержимому.
pub fn detect_format(path: &Path, bytes: &[u8]) -> Option<PlaylistImportFormat> {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase());
    match ext.as_deref() {
        Some("m3u" | "m3u8") => return Some(PlaylistImportFormat::M3u),
        Some("xspf") => return Some(PlaylistImportFormat::Xspf),
        Some("csv") => return Some(PlaylistImportFormat::Csv),
        _ => {}
    }
    sniff(&text::normalize_newlines(&text::decode_text(bytes)))
}

fn sniff(content: &str) -> Option<PlaylistImportFormat> {
    let trimmed = content.trim_start();
    if trimmed.starts_with("#EXTM3U") || trimmed.starts_with("#EXTINF") {
        return Some(PlaylistImportFormat::M3u);
    }
    if trimmed.starts_with("<?xml") || (trimmed.starts_with('<') && trimmed.contains("<playlist")) {
        return Some(PlaylistImportFormat::Xspf);
    }
    if table::looks_like_table(content) {
        return Some(PlaylistImportFormat::Csv);
    }
    let entry_like = content
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(50)
        .any(text::looks_like_entry);
    if trimmed.starts_with('#') || entry_like {
        return Some(PlaylistImportFormat::M3u);
    }
    None
}

/// Стабильный ключ строки для `track_mappings`:
/// ISRC (`isrc:`), иначе путь (`path:`, нижний регистр, `\`), иначе метаданные (`meta:`).
pub fn source_key(line: &ImportedTrackLine) -> String {
    if let Some(isrc) = line.isrc.as_deref() {
        let normalized: String = isrc
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .flat_map(char::to_uppercase)
            .collect();
        if !normalized.is_empty() {
            return format!("isrc:{normalized}");
        }
    }
    if let Some(path) = line.path.as_deref().filter(|p| !p.trim().is_empty()) {
        return format!("path:{}", path.to_lowercase().replace('/', "\\"));
    }
    format!(
        "meta:{}\u{1f}{}",
        text::normalize_key_part(&line.artist),
        text::normalize_key_part(&line.title)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(
        isrc: Option<&str>,
        path: Option<&str>,
        artist: &str,
        title: &str,
    ) -> ImportedTrackLine {
        ImportedTrackLine {
            line_no: 1,
            title: title.into(),
            artist: artist.into(),
            isrc: isrc.map(str::to_string),
            path: path.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn source_key_isrc_wins_and_is_normalized() {
        let l = line(Some(" us-rc7-12-34567 "), Some("F:/a.mp3"), "A", "T");
        assert_eq!(source_key(&l), "isrc:USRC71234567");
    }

    #[test]
    fn source_key_path_lowercased_with_backslashes() {
        let l = line(None, Some("F:/Music/Artist/Song.MP3"), "A", "T");
        assert_eq!(source_key(&l), "path:f:\\music\\artist\\song.mp3");
    }

    #[test]
    fn source_key_meta_normalizes_whitespace_and_case() {
        let a = line(None, None, "  Кино ", "Группа   КРОВИ ");
        let b = line(Some("  "), Some(""), "кино", "группа крови");
        assert_eq!(source_key(&a), "meta:кино\u{1f}группа крови");
        assert_eq!(source_key(&a), source_key(&b));
    }

    #[test]
    fn detect_by_extension_and_content() {
        assert_eq!(
            detect_format(Path::new("a.M3U8"), b""),
            Some(PlaylistImportFormat::M3u)
        );
        assert_eq!(
            detect_format(Path::new("a.xspf"), b""),
            Some(PlaylistImportFormat::Xspf)
        );
        assert_eq!(
            detect_format(Path::new("a.csv"), b""),
            Some(PlaylistImportFormat::Csv)
        );
        assert_eq!(
            detect_format(Path::new("a.txt"), b"Track name,Artist name,Album\nx,y,z\n"),
            Some(PlaylistImportFormat::Csv)
        );
        assert_eq!(
            detect_format(Path::new("list"), b"<?xml version=\"1.0\"?><playlist/>"),
            Some(PlaylistImportFormat::Xspf)
        );
        assert_eq!(
            detect_format(
                Path::new("list.txt"),
                b"C:\\music\\a.mp3\r\nC:\\music\\b.mp3\r\n"
            ),
            Some(PlaylistImportFormat::M3u)
        );
        assert_eq!(
            detect_format(Path::new("notes.txt"), b"just some text"),
            None
        );
    }

    #[test]
    fn empty_input_is_empty_error() {
        let err = parse_bytes(b"  \r\n ", PlaylistImportFormat::M3u, None).unwrap_err();
        assert!(matches!(err, ParseError::Empty));
    }

    #[test]
    fn write_m3u_round_trips_through_parser() {
        let mut a = line(None, Some("F:/Музыка/a.flac"), "Кино", "Группа крови");
        a.album = "Группа крови".into();
        a.duration_ms = Some(285_400);
        let b = line(None, None, "Нет", "Без файла");
        let mut c = line(None, Some("F:/b.mp3"), "", "Только\nназвание");
        c.duration_ms = None;
        let text = write_m3u("Мой\nплейлист", &[a, b, c]);
        assert!(text.starts_with("#EXTM3U\n#PLAYLIST:Мой плейлист\n"));
        assert!(text.contains("#EXTINF:286,Кино - Группа крови\n#EXTALB:Группа крови\nF:/Музыка/a.flac\n"));
        assert!(text.contains("#EXTINF:-1,Только название\nF:/b.mp3\n"));
        assert!(!text.contains("Без файла"));

        let parsed = parse_bytes(text.as_bytes(), PlaylistImportFormat::M3u, None).unwrap();
        assert_eq!(parsed.name.as_deref(), Some("Мой плейлист"));
        assert_eq!(parsed.lines.len(), 2);
        assert_eq!(parsed.lines[0].artist, "Кино");
        assert_eq!(parsed.lines[0].title, "Группа крови");
        assert_eq!(parsed.lines[0].album, "Группа крови");
        assert_eq!(parsed.lines[0].path.as_deref().map(|p| p.replace('\\', "/")), Some("F:/Музыка/a.flac".to_owned()));
        assert_eq!(parsed.lines[1].title, "Только название");
    }
}
