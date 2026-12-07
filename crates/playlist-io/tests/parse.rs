use std::path::{Path, PathBuf};

use core_model::{ParsedPlaylist, PlaylistImportFormat};
use playlist_io::{ParseError, detect_format, parse_bytes, parse_file, source_key};

const BASE: &str = r"F:\music\playlists";

fn data(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("data")
        .join(name)
}

fn parse_fixture(name: &str, format: PlaylistImportFormat) -> ParsedPlaylist {
    let bytes = std::fs::read(data(name)).unwrap();
    parse_bytes(&bytes, format, Some(Path::new(BASE))).unwrap()
}

#[test]
fn m3u_with_extinf_relative_absolute_file_and_http() {
    let parsed = parse_fixture("sample.m3u", PlaylistImportFormat::M3u);
    assert_eq!(parsed.name.as_deref(), Some("Вечерний микс"));
    assert_eq!(parsed.lines.len(), 5);
    assert_eq!(parsed.skipped, 0);

    let a = &parsed.lines[0];
    assert_eq!(a.line_no, 1);
    assert_eq!(a.title, "Song Alpha");
    assert_eq!(a.artist, "Artist One");
    assert_eq!(a.album, "Album A");
    assert_eq!(a.duration_ms, Some(215_000));
    assert_eq!(a.path.as_deref(), Some(r"F:\Music\Artist One\alpha.mp3"));
    assert_eq!(a.url, None);

    // Относительный путь: `..\..` от F:\music\playlists → F:\Music
    let b = &parsed.lines[1];
    assert_eq!(b.title, "Beta Only Title");
    assert_eq!(b.artist, "");
    assert_eq!(b.duration_ms, None);
    assert_eq!(b.path.as_deref(), Some(r"F:\Music\beta.flac"));

    // file:// с percent-кодированием и дробной длительностью
    let c = &parsed.lines[2];
    assert_eq!(c.artist, "Gamma");
    assert_eq!(c.title, "Gamma Song");
    assert_eq!(c.duration_ms, Some(187_500));
    assert_eq!(c.path.as_deref(), Some(r"F:\Music\Gamma Dir\gamma.ogg"));

    // http → url, не path; артист из #EXTART
    let d = &parsed.lines[3];
    assert_eq!(d.path, None);
    assert_eq!(
        d.url.as_deref(),
        Some("https://example.com/stream/delta.mp3")
    );
    assert_eq!(d.artist, "Delta Artist");
    assert_eq!(d.title, "Delta Track");

    let e = &parsed.lines[4];
    assert_eq!(e.path.as_deref(), Some(r"F:\Music\eps.m4a"));
    assert_eq!(e.title, "Eps");
    assert_eq!(e.duration_ms, Some(200_000));
}

#[test]
fn m3u_without_extinf_uses_file_stem() {
    let text = "C:\\a\\Artist - Song.mp3\nsomething.mp3\n";
    let parsed = parse_bytes(text.as_bytes(), PlaylistImportFormat::M3u, None).unwrap();
    assert_eq!(parsed.name, None);
    assert_eq!(parsed.lines.len(), 2);
    assert_eq!(parsed.lines[0].artist, "Artist");
    assert_eq!(parsed.lines[0].title, "Song");
    assert_eq!(parsed.lines[0].duration_ms, None);
    assert_eq!(parsed.lines[1].title, "something");
    assert_eq!(parsed.lines[1].artist, "");
    assert_eq!(parsed.lines[1].path.as_deref(), Some("something.mp3"));
    assert_eq!(parsed.lines[1].line_no, 2);
}

#[test]
fn m3u_utf8_bom() {
    let parsed = parse_fixture("utf8bom.m3u", PlaylistImportFormat::M3u);
    assert_eq!(parsed.lines.len(), 1);
    assert_eq!(parsed.lines[0].artist, "Артист");
    assert_eq!(parsed.lines[0].title, "Имя");
    assert_eq!(parsed.lines[0].path.as_deref(), Some(r"F:\Music\bom.mp3"));
}

#[test]
fn m3u_windows_1251_cyrillic() {
    let parsed = parse_fixture("cp1251.m3u8", PlaylistImportFormat::M3u);
    assert_eq!(parsed.lines.len(), 1);
    assert_eq!(parsed.lines[0].artist, "Кино");
    assert_eq!(parsed.lines[0].title, "Группа крови");
    assert_eq!(
        parsed.lines[0].path.as_deref(),
        Some(r"F:\Музыка\Кино\krovi.mp3")
    );
}

#[test]
fn m3u_utf16_le_bom() {
    let parsed = parse_fixture("utf16le.m3u", PlaylistImportFormat::M3u);
    assert_eq!(parsed.lines.len(), 1);
    assert_eq!(parsed.lines[0].artist, "Тест");
    assert_eq!(parsed.lines[0].title, "Пример");
}

#[test]
fn m3u_crlf_and_cr_line_endings() {
    let text = "#EXTINF:1,A - B\r\nx.mp3\r#EXTINF:2,C - D\ry.mp3";
    let parsed = parse_bytes(text.as_bytes(), PlaylistImportFormat::M3u, None).unwrap();
    assert_eq!(parsed.lines.len(), 2);
    assert_eq!(parsed.lines[1].title, "D");
    assert_eq!(parsed.lines[1].path.as_deref(), Some("y.mp3"));
}

#[test]
fn xspf_entities_isrc_and_skipped_track() {
    let parsed = parse_fixture("sample.xspf", PlaylistImportFormat::Xspf);
    assert_eq!(parsed.name.as_deref(), Some("Rock & Roll Л"));
    assert_eq!(parsed.skipped, 1);
    assert_eq!(parsed.lines.len(), 3);

    let first = &parsed.lines[0];
    assert_eq!(first.title, "Tom & Jerry");
    assert_eq!(first.artist, "Band <X>");
    assert_eq!(first.album, "Live");
    assert_eq!(first.duration_ms, Some(215_000));
    assert_eq!(first.isrc.as_deref(), Some("GBUM70000001"));
    assert_eq!(first.path.as_deref(), Some(r"F:\Music\Rock Dir\one.mp3"));

    let second = &parsed.lines[1];
    assert_eq!(
        second.path.as_deref(),
        Some(r"F:\music\playlists\relative\two.flac")
    );
    assert_eq!(second.line_no, 2);

    let third = &parsed.lines[2];
    assert_eq!(third.url.as_deref(), Some("https://example.com/three.mp3"));
    assert_eq!(third.path, None);
}

#[test]
fn exportify_csv() {
    let parsed = parse_fixture("exportify.csv", PlaylistImportFormat::Csv);
    assert_eq!(parsed.lines.len(), 2);
    let first = &parsed.lines[0];
    assert_eq!(first.title, "Hello, World");
    assert_eq!(first.artist, "Alpha, Beta");
    assert_eq!(first.album, "Big Album");
    assert_eq!(first.duration_ms, Some(215_000));
    assert_eq!(first.isrc.as_deref(), Some("USQX91500001"));
    assert_eq!(first.url.as_deref(), Some("spotify:track:1abc"));
    let second = &parsed.lines[1];
    assert_eq!(second.title, "Multi\nLine Title");
    assert_eq!(second.isrc.as_deref(), Some("GBAAA2100002"));
    assert_eq!(second.duration_ms, Some(187_500));
}

#[test]
fn tunemymusic_csv() {
    let parsed = parse_fixture("tunemymusic.csv", PlaylistImportFormat::Csv);
    assert_eq!(parsed.lines.len(), 2);
    assert_eq!(parsed.lines[0].title, "Кино - Группа крови");
    assert_eq!(parsed.lines[0].artist, "Кино");
    assert_eq!(parsed.lines[0].album, "Группа крови");
    assert_eq!(parsed.lines[0].isrc.as_deref(), Some("RUA117600001"));
    assert_eq!(parsed.lines[1].isrc, None);
    assert_eq!(parsed.lines[1].artist, "Исполнитель");
}

#[test]
fn semicolon_csv_with_duration_formats() {
    let text = "Name;Artist;Duration\nA;X;3:30\nB;Y;215\nC;Z;215000\n;Empty;1\n";
    let parsed = parse_bytes(text.as_bytes(), PlaylistImportFormat::Csv, None).unwrap();
    assert_eq!(parsed.lines.len(), 3);
    assert_eq!(parsed.skipped, 1);
    assert_eq!(parsed.lines[0].duration_ms, Some(210_000));
    assert_eq!(parsed.lines[1].duration_ms, Some(215_000));
    assert_eq!(parsed.lines[2].duration_ms, Some(215_000));
}

#[test]
fn csv_without_title_column_is_malformed() {
    let err = parse_bytes(b"Artist,Album\nx,y\n", PlaylistImportFormat::Csv, None).unwrap_err();
    assert!(matches!(err, ParseError::Malformed(_)));
}

#[test]
fn csv_500_rows() {
    let mut text = String::from("Track name,Artist name,Album\n");
    for i in 0..500 {
        text.push_str(&format!("Song {i},\"Artist, {i}\",Album {i}\n"));
    }
    let parsed = parse_bytes(text.as_bytes(), PlaylistImportFormat::Csv, None).unwrap();
    assert_eq!(parsed.lines.len(), 500);
    assert_eq!(parsed.lines[499].line_no, 500);
    assert_eq!(parsed.lines[499].artist, "Artist, 499");
}

#[test]
fn detect_format_by_content() {
    let exportify = std::fs::read(data("exportify.csv")).unwrap();
    assert_eq!(
        detect_format(Path::new("list.txt"), &exportify),
        Some(PlaylistImportFormat::Csv)
    );
    let xspf = std::fs::read(data("sample.xspf")).unwrap();
    assert_eq!(
        detect_format(Path::new("list.txt"), &xspf),
        Some(PlaylistImportFormat::Xspf)
    );
    let m3u = std::fs::read(data("cp1251.m3u8")).unwrap();
    assert_eq!(
        detect_format(Path::new("list.txt"), &m3u),
        Some(PlaylistImportFormat::M3u)
    );
    assert_eq!(
        detect_format(Path::new("list.txt"), b"plain words only"),
        None
    );
}

#[test]
fn parse_file_uses_stem_when_no_name() {
    let parsed = parse_file(&data("exportify.csv")).unwrap();
    assert_eq!(parsed.format, PlaylistImportFormat::Csv);
    assert_eq!(parsed.name.as_deref(), Some("exportify"));
    let m3u = parse_file(&data("sample.m3u")).unwrap();
    assert_eq!(m3u.name.as_deref(), Some("Вечерний микс"));
}

#[test]
fn parse_file_unknown_format_and_missing_file() {
    let err = parse_file(&data("missing.xyz")).unwrap_err();
    assert!(matches!(err, ParseError::Io(_)));
}

#[test]
fn empty_playlist_is_error() {
    let err = parse_bytes(b"#EXTM3U\n", PlaylistImportFormat::M3u, None).unwrap_err();
    assert!(matches!(err, ParseError::Empty));
    let err =
        parse_bytes(b"Track name,Artist name\n", PlaylistImportFormat::Csv, None).unwrap_err();
    assert!(matches!(err, ParseError::Empty));
}

#[test]
fn source_key_from_parsed_lines() {
    let parsed = parse_fixture("tunemymusic.csv", PlaylistImportFormat::Csv);
    assert_eq!(source_key(&parsed.lines[0]), "isrc:RUA117600001");
    assert_eq!(
        source_key(&parsed.lines[1]),
        "meta:исполнитель\u{1f}песня без isrc"
    );
    let m3u = parse_fixture("sample.m3u", PlaylistImportFormat::M3u);
    assert_eq!(
        source_key(&m3u.lines[0]),
        "path:f:\\music\\artist one\\alpha.mp3"
    );
}
