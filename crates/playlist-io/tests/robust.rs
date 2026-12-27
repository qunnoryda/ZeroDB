//! Кривые входные файлы не должны ронять разбор: нечисловые длительности и пустые ссылки.

use core_model::PlaylistImportFormat;
use playlist_io::parse_bytes;

#[test]
fn csv_non_finite_durations_are_dropped() {
    // `inf` и `NaN` парсер f64 принимает; без проверки получались бы u32::MAX и 0 мс.
    let csv = "Track Name,Artist Name(s),Duration (ms)\n\
               A,X,inf\n\
               B,X,NaN\n\
               C,X,1500\n";
    let parsed = parse_bytes(csv.as_bytes(), PlaylistImportFormat::Csv, None).unwrap();
    assert_eq!(parsed.lines.len(), 3);
    assert_eq!(parsed.lines[0].duration_ms, None);
    assert_eq!(parsed.lines[1].duration_ms, None);
    assert_eq!(parsed.lines[2].duration_ms, Some(1500));
}

#[test]
fn csv_non_finite_seconds_and_clock_format_are_dropped() {
    let csv = "Title,Artist,Duration\n\
               A,X,inf\n\
               B,X,1:inf\n\
               C,X,NaN\n\
               D,X,2:30\n";
    let parsed = parse_bytes(csv.as_bytes(), PlaylistImportFormat::Csv, None).unwrap();
    assert_eq!(parsed.lines.len(), 4);
    assert_eq!(parsed.lines[0].duration_ms, None);
    assert_eq!(parsed.lines[1].duration_ms, None);
    assert_eq!(parsed.lines[2].duration_ms, None);
    assert_eq!(parsed.lines[3].duration_ms, Some(150_000));
}

#[test]
fn m3u_bare_file_uri_is_not_an_empty_path() {
    // `file:` без пути не задаёт файла: строка пропускается, соседние строки целы.
    let m3u = "#EXTM3U\n#EXTINF:120,Группа - Кровь\nfile:\nF:\\music\\a.mp3\n";
    let parsed = parse_bytes(m3u.as_bytes(), PlaylistImportFormat::M3u, None).unwrap();
    assert_eq!(parsed.lines.len(), 1);
    assert_eq!(parsed.lines[0].path.as_deref(), Some("F:\\music\\a.mp3"));
    assert!(parsed.lines.iter().all(|l| l.path.as_deref() != Some("")));
}

#[test]
fn xspf_bare_file_uri_keeps_title_without_path() {
    let xspf = r#"<?xml version="1.0"?>
<playlist version="1" xmlns="http://xspf.org/ns/0/">
  <trackList>
    <track><location>file://</location><title>Без файла</title></track>
  </trackList>
</playlist>"#;
    let parsed = parse_bytes(xspf.as_bytes(), PlaylistImportFormat::Xspf, None).unwrap();
    assert_eq!(parsed.lines.len(), 1);
    assert_eq!(parsed.lines[0].path, None);
    assert_eq!(parsed.lines[0].title, "Без файла");
}

/// Детерминированный «фаззинг»: случайные смеси кусков формата и мусора не должны ронять разбор.
#[test]
fn random_garbage_never_panics() {
    const PIECES: &[&str] = &[
        "#EXTM3U\n", "#EXTINF:", "-1,", "1e400,", "inf,", "NaN,", "\"", ",", ";", "\t", "\r\n", "\r", "\n",
        "<playlist>", "<trackList>", "<track>", "</track>", "<location>", "</location>", "<title>",
        "</title>", "&amp;", "&#x110000;", "&#xD800;", "&bogus;", "file:", "file://", "file:///C:/",
        "%ZZ", "\\\\", "..\\", "../", "C:", "F:/a/b.mp3", "isrc:", "Track Name,Artist,Duration (ms)\n",
        "Artist - Title", " - ", "\u{feff}", "\u{0}", "Кирилица", "🎵", "/", "\\", ".", "0:0:0:0", "99999999999",
    ];
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let formats = [
        PlaylistImportFormat::M3u,
        PlaylistImportFormat::Xspf,
        PlaylistImportFormat::Csv,
    ];
    for _ in 0..4_000 {
        let mut input = String::new();
        let pieces = 1 + (next() % 40) as usize;
        for _ in 0..pieces {
            input.push_str(PIECES[(next() % PIECES.len() as u64) as usize]);
        }
        let mut bytes = input.into_bytes();
        // Иногда портим байты: обрезаем на середине символа или добавляем невалидный UTF-8.
        if next() % 5 == 0 && !bytes.is_empty() {
            let cut = (next() % bytes.len() as u64) as usize;
            bytes.truncate(cut);
        }
        if next() % 7 == 0 {
            bytes.extend_from_slice(&[0xFF, 0xFE, 0xC3]);
        }
        for format in formats {
            let _ = parse_bytes(&bytes, format, Some(std::path::Path::new("F:\\music\\list")));
            let _ = parse_bytes(&bytes, format, None);
        }
    }
}

#[test]
fn m3u_skipped_line_does_not_leak_extinf_to_next_track() {
    // `file:` без пути пропускается; #EXTINF/#EXTALB/#EXTART относились к нему и не должны уйти к b.mp3.
    let m3u = "#EXTM3U\n#EXTINF:200,Artist A - Song A\n#EXTALB:Album A\n#EXTART:Ext A\nfile:\nb.mp3\n";
    let parsed = parse_bytes(m3u.as_bytes(), PlaylistImportFormat::M3u, None).unwrap();
    assert_eq!(parsed.lines.len(), 1);
    assert_eq!(parsed.lines[0].duration_ms, None);
    assert_eq!(parsed.lines[0].album, "");
    assert_eq!(parsed.lines[0].artist, "");
    assert_eq!(parsed.lines[0].title, "b");
}

#[test]
fn m3u_huge_extinf_duration_is_dropped_not_saturated() {
    // Раньше 5000000 с насыщалось до u32::MAX мс; теперь такая длительность — None.
    let m3u = "#EXTM3U\n#EXTINF:5000000,Big\na.mp3\n#EXTINF:1e308,Huge\nb.mp3\n#EXTINF:12.5,Ok\nc.mp3\n";
    let parsed = parse_bytes(m3u.as_bytes(), PlaylistImportFormat::M3u, None).unwrap();
    assert_eq!(parsed.lines.len(), 3);
    assert_eq!(parsed.lines[0].duration_ms, None);
    assert_eq!(parsed.lines[1].duration_ms, None);
    assert_eq!(parsed.lines[2].duration_ms, Some(12_500));
}

#[test]
fn xspf_first_isrc_is_kept_after_other_identifier() {
    let xspf = r#"<?xml version="1.0"?>
<playlist version="1" xmlns="http://xspf.org/ns/0/">
  <trackList>
    <track>
      <title>Song</title>
      <identifier>isrc:USRC17607839</identifier>
      <identifier>https://musicbrainz.org/recording/1234</identifier>
    </track>
  </trackList>
</playlist>"#;
    let parsed = parse_bytes(xspf.as_bytes(), PlaylistImportFormat::Xspf, None).unwrap();
    assert_eq!(parsed.lines.len(), 1);
    assert_eq!(parsed.lines[0].isrc.as_deref(), Some("USRC17607839"));
}
