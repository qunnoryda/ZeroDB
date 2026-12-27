//! Сканер локальных папок: обходит дерево, читает теги через `lofty` и отдаёт `ScannedTrack`.
//!
//! Файлы с неизменившимися (размер, mtime) пропускаются без чтения тегов.
//! Файлы, которые не удалось разобрать, считаются `failed`, но попадают в `seen`,
//! чтобы вызывающий код не удалил их из библиотеки как «пропавшие».

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result, anyhow};
use core_model::{CoverKey, ScannedTrack, TagEdit, TagFields};
use lofty::config::WriteOptions;
use lofty::file::{FileType, TaggedFileExt};
use lofty::picture::{Picture, PictureType};
use lofty::prelude::*;
use lofty::tag::items::Timestamp;
use lofty::tag::Tag;
use walkdir::{DirEntry, WalkDir};

use crate::covers::CoverStore;

/// Расширения аудиофайлов (сравнение в нижнем регистре).
pub const AUDIO_EXTENSIONS: &[&str] = &[
    "flac", "mp3", "m4a", "mp4", "aac", "ogg", "oga", "opus", "wav", "aif", "aiff", "alac",
];

/// Подпись исполнителя для файлов без тега: не настоящее имя, в сетевые запросы не отправляется.
pub const UNKNOWN_ARTIST: &str = "Неизвестный исполнитель";

/// Итоги одного прохода сканера.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanStats {
    pub scanned: u32,
    pub added: u32,
    pub updated: u32,
    pub unchanged: u32,
    pub failed: u32,
}

/// Обходит `root` и отправляет в `on_track` новые/изменённые треки.
///
/// `known` — путь → (размер, mtime_ms) из базы. Возвращает статистику и множество всех
/// встреченных аудиопутей (включая неразобранные и неизменённые).
/// При отмене возвращает ошибку: частичный `seen` нельзя использовать для удаления записей.
pub fn scan_root(
    root: &Path,
    known: &HashMap<String, (u64, i64)>,
    covers: &CoverStore,
    on_track: &mut dyn FnMut(ScannedTrack),
    cancel: &AtomicBool,
) -> Result<(ScanStats, HashSet<String>)> {
    scan_root_reporting(root, known, covers, on_track, &mut |_, _| {}, cancel)
}

/// Как `scan_root`, но сообщает о файлах, которые не удалось прочитать: `on_failed(путь, причина)`.
pub fn scan_root_reporting(
    root: &Path,
    known: &HashMap<String, (u64, i64)>,
    covers: &CoverStore,
    on_track: &mut dyn FnMut(ScannedTrack),
    on_failed: &mut dyn FnMut(&str, &str),
    cancel: &AtomicBool,
) -> Result<(ScanStats, HashSet<String>)> {
    let mut stats = ScanStats::default();
    let mut seen = HashSet::new();

    // Недоступная папка (отключённый диск, удалённая папка) — это ошибка, а не «пустая папка»:
    // иначе ядро сочтёт обход полным и удалит из фонотеки все её треки.
    match std::fs::metadata(root) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(anyhow!("не папка: {}", root.display())),
        Err(err) => return Err(anyhow!("папка недоступна: {}: {err}", root.display())),
    }
    let mut walk_errors = 0u32;

    let walker = WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !is_hidden_or_system(e));

    for entry in walker {
        if cancel.load(Ordering::Relaxed) {
            return Err(anyhow!("сканирование отменено"));
        }
        let entry = match entry {
            Ok(e) => e,
            Err(err) => {
                log::warn!("обход каталога: {err}");
                walk_errors += 1;
                continue;
            }
        };
        if !entry.file_type().is_file() || !is_audio(entry.path()) {
            continue;
        }
        stats.scanned += 1;
        let path = absolute_string(entry.path());

        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(err) => {
                log::warn!("метаданные {path}: {err}");
                on_failed(&path, &err.to_string());
                stats.failed += 1;
                seen.insert(path);
                continue;
            }
        };
        let size = meta.len();
        let mtime = mtime_ms(&meta);

        let known_entry = known.get(&path).copied();
        if known_entry == Some((size, mtime)) {
            stats.unchanged += 1;
            seen.insert(path);
            continue;
        }
        let is_update = known_entry.is_some();

        match read_track(entry.path(), covers) {
            Ok(track) => {
                if is_update {
                    stats.updated += 1;
                } else {
                    stats.added += 1;
                }
                on_track(track);
            }
            Err(err) => {
                log::warn!("не удалось прочитать теги {path}: {err:#}");
                on_failed(&path, &format!("файл повреждён или формат не распознан ({})", err.root_cause()));
                stats.failed += 1;
            }
        }
        seen.insert(path);
    }

    if walk_errors > 0 {
        // Часть подпапок не прочитана: `seen` неполный, удалять по нему нельзя.
        return Err(anyhow!("часть папок недоступна ({walk_errors}); удаление пропущенных треков отложено"));
    }
    Ok((stats, seen))
}

/// Текущие теги файла для редактора (пустые строки, если тега нет).
pub fn read_tag_fields(path: &Path) -> Result<TagFields> {
    let tagged = lofty::read_from_path(path).with_context(|| format!("разбор {}", path.display()))?;
    let mut f = TagFields::default();
    if let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) {
        f.title = tag.title().map(|s| s.into_owned()).unwrap_or_default();
        f.artist = tag.artist().map(|s| s.into_owned()).unwrap_or_default();
        f.album = tag.album().map(|s| s.into_owned()).unwrap_or_default();
        f.album_artist = tag.get_string(ItemKey::AlbumArtist).unwrap_or_default().to_owned();
        f.year = tag.date().map(|d| d.year.to_string()).unwrap_or_default();
        f.genre = tag.genre().map(|s| s.into_owned()).unwrap_or_default();
        f.track_no = tag.track().map(|n| n.to_string()).unwrap_or_default();
    }
    Ok(f)
}

/// Записывает правку тегов в файл (основной тег формата; создаётся, если его нет).
/// Поля `None` не трогаются, пустая строка удаляет поле. Обложка заменяет переднюю.
pub fn write_tags(path: &Path, edit: &TagEdit) -> Result<()> {
    let cover = match &edit.cover_path {
        Some(p) => {
            let mut file = std::fs::File::open(p).with_context(|| format!("картинка {p}"))?;
            let mut pic = Picture::from_reader(&mut file).map_err(|e| anyhow!("картинка {p}: {e}"))?;
            pic.set_pic_type(PictureType::CoverFront);
            Some(pic)
        }
        None => None,
    };
    let year = match edit.year.as_deref().map(str::trim) {
        Some("") => Some(None),
        Some(y) => Some(Some(y.parse::<u16>().map_err(|_| anyhow!("год должен быть числом: {y}"))?)),
        None => None,
    };
    let track_no = match edit.track_no.as_deref().map(str::trim) {
        Some("") => Some(None),
        Some(n) => Some(Some(n.parse::<u32>().map_err(|_| anyhow!("номер трека должен быть числом: {n}"))?)),
        None => None,
    };

    let mut tagged = lofty::read_from_path(path).with_context(|| format!("разбор {}", path.display()))?;
    if tagged.primary_tag().is_none() {
        // Основного тега нет, но может быть другой (например ID3v1): переносим его поля,
        // иначе название, исполнитель и альбом пропадут при записи.
        let tag_type = tagged.primary_tag_type();
        let mut tag = Tag::new(tag_type);
        if let Some(old) = tagged.first_tag() {
            for item in old.items() {
                tag.insert(item.clone());
            }
            for pic in old.pictures() {
                tag.push_picture(pic.clone());
            }
        }
        tagged.insert_tag(tag);
    }
    let tag = tagged.primary_tag_mut().ok_or_else(|| anyhow!("формат не поддерживает теги"))?;

    fn text(tag: &mut Tag, value: &Option<String>, set: fn(&mut Tag, String), remove: fn(&mut Tag)) {
        match value.as_deref().map(str::trim) {
            Some("") => remove(tag),
            Some(v) => set(tag, v.to_owned()),
            None => {}
        }
    }
    text(tag, &edit.title, |t, v| t.set_title(v), |t| t.remove_title());
    text(tag, &edit.artist, |t, v| t.set_artist(v), |t| t.remove_artist());
    text(tag, &edit.album, |t, v| t.set_album(v), |t| t.remove_album());
    text(tag, &edit.genre, |t, v| t.set_genre(v), |t| t.remove_genre());
    text(
        tag,
        &edit.album_artist,
        |t, v| {
            t.insert_text(ItemKey::AlbumArtist, v);
        },
        |t| t.remove_key(ItemKey::AlbumArtist),
    );
    match year {
        Some(Some(y)) => tag.set_date(Timestamp { year: y, ..Timestamp::default() }),
        Some(None) => tag.remove_date(),
        None => {}
    }
    match track_no {
        Some(Some(n)) => tag.set_track(n),
        Some(None) => tag.remove_track(),
        None => {}
    }
    if let Some(pic) = cover {
        tag.remove_picture_type(PictureType::CoverFront);
        tag.push_picture(pic);
    }
    tagged
        .save_to_path(path, WriteOptions::default())
        .with_context(|| format!("запись {}", path.display()))?;
    Ok(())
}

/// Читает теги, техданные и обложку одного файла.
/// Обложка: `CoverFront`, иначе первая картинка. Ошибка сохранения обложки не валит трек.
/// Паника внутри разбора (lofty, декодер картинок на битом файле) становится ошибкой этого
/// файла: иначе она оборвала бы весь скан папки.
pub fn read_track(path: &Path, covers: &CoverStore) -> Result<ScannedTrack> {
    guard_panic(|| read_track_unguarded(path, covers))
}

/// Выполняет `f`, превращая панику в ошибку.
fn guard_panic<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|payload| {
        let text = payload
            .downcast_ref::<&str>()
            .map(|s| (*s).to_owned())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        Err(anyhow!("паника при разборе файла: {text}"))
    })
}

fn read_track_unguarded(path: &Path, covers: &CoverStore) -> Result<ScannedTrack> {
    let meta = std::fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    let tagged =
        lofty::read_from_path(path).with_context(|| format!("разбор {}", path.display()))?;

    let file_type = tagged.file_type();
    let props = tagged.properties();
    let duration_ms = u32::try_from(props.duration().as_millis())
        .ok()
        .filter(|&d| d > 0);
    let sample_rate_hz = props.sample_rate();
    let bitrate_kbps = props.audio_bitrate().or_else(|| props.overall_bitrate());

    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();

    let mut track = ScannedTrack {
        path: absolute_string(path),
        size_bytes: meta.len(),
        mtime_ms: mtime_ms(&meta),
        duration_ms,
        codec: Some(codec_name(file_type)),
        sample_rate_hz,
        bitrate_kbps,
        ..Default::default()
    };

    if let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) {
        track.title = non_empty(tag.title().map(|s| s.into_owned())).unwrap_or(stem);
        track.artist = non_empty(tag.artist().map(|s| s.into_owned()))
            .unwrap_or_else(|| UNKNOWN_ARTIST.to_owned());
        track.album = tag.album().map(|s| s.into_owned()).unwrap_or_default();
        track.album_artist = tag
            .get_string(ItemKey::AlbumArtist)
            .unwrap_or_default()
            .to_owned();
        track.track_no = tag.track();
        track.disc_no = tag.disk();
        track.year = tag.date().map(|d| i32::from(d.year));
        track.genre = tag.genre().map(|s| s.into_owned()).unwrap_or_default();
        track.isrc = non_empty(tag.get_string(ItemKey::Isrc).map(str::to_owned));
        track.mb_recording_id = non_empty(
            tag.get_string(ItemKey::MusicBrainzRecordingId)
                .map(str::to_owned),
        );
        track.replaygain_track_gain_db = tag
            .get_string(ItemKey::ReplayGainTrackGain)
            .and_then(parse_gain_db);
        track.replaygain_track_peak = tag
            .get_string(ItemKey::ReplayGainTrackPeak)
            .and_then(parse_f32);
        track.replaygain_album_gain_db = tag
            .get_string(ItemKey::ReplayGainAlbumGain)
            .and_then(parse_gain_db);
        track.replaygain_album_peak = tag
            .get_string(ItemKey::ReplayGainAlbumPeak)
            .and_then(parse_f32);

        let pictures = tag.pictures();
        let picked = pictures
            .iter()
            .find(|p| p.pic_type() == PictureType::CoverFront)
            .or_else(|| pictures.first());
        if let Some(pic) = picked {
            match covers.store(pic.data()) {
                Ok((key, accent)) => {
                    track.cover_key = Some(CoverKey(key.0));
                    track.accent_rgb = Some(accent);
                }
                Err(err) => log::warn!("обложка {}: {err:#}", path.display()),
            }
        }
    } else {
        track.title = stem;
        track.artist = UNKNOWN_ARTIST.to_owned();
    }

    // Файл с картинками больше не нужен: освобождаем его до возврата.
    drop(tagged);
    Ok(track)
}

fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .is_some_and(|e| AUDIO_EXTENSIONS.contains(&e.as_str()))
}

fn is_hidden_or_system(entry: &DirEntry) -> bool {
    let name = entry.file_name().to_string_lossy();
    name.starts_with('.') || name.starts_with('$') || name == "System Volume Information"
}

fn absolute_string(path: &Path) -> String {
    std::path::absolute(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn mtime_ms(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn codec_name(ft: FileType) -> String {
    match ft {
        FileType::Mpeg => "mp3".to_owned(),
        FileType::Mpc => "musepack".to_owned(),
        other => format!("{other:?}").to_ascii_lowercase(),
    }
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

/// Конечное число: «NaN» и «inf» из битых тегов не попадают в базу и в расчёт громкости.
fn parse_f32(s: &str) -> Option<f32> {
    s.trim().parse().ok().filter(|v: &f32| v.is_finite())
}

/// ReplayGain-гейн вида `-6.48 dB`.
fn parse_gain_db(s: &str) -> Option<f32> {
    let t = s.trim();
    let t = t
        .strip_suffix("dB")
        .or_else(|| t.strip_suffix("db"))
        .unwrap_or(t);
    parse_f32(t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;

    use lofty::config::WriteOptions;
    use lofty::picture::{MimeType, Picture};
    use lofty::probe::Probe;
    use lofty::tag::{Tag, TagType};

    /// Минимальный корректный WAV: PCM 44.1 кГц, моно, 16 бит, тишина заданной длины.
    fn write_silence_wav(path: &Path, seconds: u32) {
        let sr: u32 = 44_100;
        let channels: u16 = 1;
        let bits: u16 = 16;
        let block_align = channels * bits / 8;
        let data_len = sr * seconds * u32::from(block_align);
        let mut v = Vec::with_capacity(44 + data_len as usize);
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&(36 + data_len).to_le_bytes());
        v.extend_from_slice(b"WAVE");
        v.extend_from_slice(b"fmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&channels.to_le_bytes());
        v.extend_from_slice(&sr.to_le_bytes());
        v.extend_from_slice(&(sr * u32::from(block_align)).to_le_bytes());
        v.extend_from_slice(&block_align.to_le_bytes());
        v.extend_from_slice(&bits.to_le_bytes());
        v.extend_from_slice(b"data");
        v.extend_from_slice(&data_len.to_le_bytes());
        v.resize(44 + data_len as usize, 0);
        fs::write(path, v).unwrap();
    }

    fn png_bytes(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(w, h, image::Rgb(rgb));
        let mut buf = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .unwrap();
        buf
    }

    /// Пишет в WAV теги ID3v2: название, исполнитель, альбом, ISRC, ReplayGain и (опц.) обложку.
    fn tag_wav(path: &Path, cover: Option<Vec<u8>>) {
        let mut tagged = Probe::open(path).unwrap().read().unwrap();
        let mut tag = Tag::new(TagType::Id3v2);
        tag.set_title("Тестовый трек".to_owned());
        tag.set_artist("Тестовый исполнитель".to_owned());
        tag.set_album("Тестовый альбом".to_owned());
        tag.set_genre("Ambient".to_owned());
        tag.insert_text(ItemKey::Isrc, "USRC17607839".to_owned());
        tag.insert_text(
            ItemKey::MusicBrainzRecordingId,
            "11111111-2222-3333-4444-555555555555".to_owned(),
        );
        tag.insert_text(ItemKey::ReplayGainTrackGain, "-6.48 dB".to_owned());
        tag.insert_text(ItemKey::ReplayGainTrackPeak, "0.988525".to_owned());
        if let Some(png) = cover {
            tag.push_picture(
                Picture::unchecked(png)
                    .pic_type(PictureType::CoverFront)
                    .mime_type(MimeType::Png)
                    .build(),
            );
        }
        tagged.insert_tag(tag);
        tagged.save_to_path(path, WriteOptions::default()).unwrap();
    }

    #[test]
    fn read_track_extracts_tags_and_cover() {
        let tmp = tempfile::tempdir().unwrap();
        let covers = CoverStore::new(tmp.path().join("covers")).unwrap();
        let wav = tmp.path().join("song.wav");
        write_silence_wav(&wav, 1);
        tag_wav(&wav, Some(png_bytes(600, 600, [200, 40, 40])));

        let t = read_track(&wav, &covers).unwrap();
        assert_eq!(t.title, "Тестовый трек");
        assert_eq!(t.artist, "Тестовый исполнитель");
        assert_eq!(t.album, "Тестовый альбом");
        assert_eq!(t.genre, "Ambient");
        assert_eq!(t.isrc.as_deref(), Some("USRC17607839"));
        assert_eq!(
            t.mb_recording_id.as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        assert_eq!(t.replaygain_track_gain_db, Some(-6.48));
        assert!((t.replaygain_track_peak.unwrap() - 0.988525).abs() < 1e-5);
        assert_eq!(t.sample_rate_hz, Some(44_100));
        let dur = t.duration_ms.unwrap();
        assert!((990..=1010).contains(&dur), "длительность {dur}");
        assert_eq!(t.codec.as_deref(), Some("wav"));
        assert!(t.size_bytes > 0 && t.mtime_ms > 0);

        let key = t.cover_key.expect("обложка должна сохраниться");
        assert!(t.accent_rgb.is_some());
        for size in [64u32, 128, 256, 512] {
            assert!(crate::covers::thumb_file(&tmp.path().join("covers"), &key.0, size).is_file());
        }
    }

    #[test]
    fn write_tags_keeps_fields_of_non_primary_tag() {
        // У WAV основной тег — RIFF INFO, а здесь есть только ID3v2: при правке поля ID3v2 не должны пропасть.
        let tmp = tempfile::tempdir().unwrap();
        let covers = CoverStore::new(tmp.path().join("covers")).unwrap();
        let wav = tmp.path().join("song.wav");
        write_silence_wav(&wav, 1);
        tag_wav(&wav, None);

        let edit = TagEdit { album: Some("Новый альбом".into()), ..Default::default() };
        write_tags(&wav, &edit).unwrap();

        let t = read_track(&wav, &covers).unwrap();
        assert_eq!(t.album, "Новый альбом");
        assert_eq!(t.title, "Тестовый трек", "название из ID3v2 не должно потеряться");
        assert_eq!(t.artist, "Тестовый исполнитель", "исполнитель из ID3v2 не должен потеряться");
    }

    #[test]
    fn read_track_without_tags_falls_back_to_stem() {
        let tmp = tempfile::tempdir().unwrap();
        let covers = CoverStore::new(tmp.path().join("covers")).unwrap();
        let wav = tmp.path().join("Без тегов.wav");
        write_silence_wav(&wav, 1);
        let t = read_track(&wav, &covers).unwrap();
        assert_eq!(t.title, "Без тегов");
        assert_eq!(t.artist, UNKNOWN_ARTIST);
        assert!(t.cover_key.is_none());
    }

    #[test]
    fn scan_counts_added_then_unchanged_and_ignores_non_audio() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("music");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(root.join(".hidden")).unwrap();
        let covers = CoverStore::new(tmp.path().join("covers")).unwrap();

        write_silence_wav(&root.join("a.wav"), 1);
        write_silence_wav(&root.join("sub").join("b.WAV"), 1);
        write_silence_wav(&root.join(".hidden").join("c.wav"), 1);
        fs::write(root.join("readme.txt"), b"hello").unwrap();
        fs::write(root.join("bad.mp3"), b"definitely not mp3 data").unwrap();

        let cancel = AtomicBool::new(false);
        let mut tracks = Vec::new();
        let (stats, seen) = scan_root(
            &root,
            &HashMap::new(),
            &covers,
            &mut |t| tracks.push(t),
            &cancel,
        )
        .unwrap();
        assert_eq!(
            stats,
            ScanStats {
                scanned: 3,
                added: 2,
                updated: 0,
                unchanged: 0,
                failed: 1
            }
        );
        assert_eq!(seen.len(), 3, "неразобранный файл тоже в seen");
        assert_eq!(tracks.len(), 2);

        let known: HashMap<String, (u64, i64)> = tracks
            .iter()
            .map(|t| (t.path.clone(), (t.size_bytes, t.mtime_ms)))
            .collect();
        let mut emitted = 0;
        let (stats, _) = scan_root(&root, &known, &covers, &mut |_| emitted += 1, &cancel).unwrap();
        assert_eq!(
            stats,
            ScanStats {
                scanned: 3,
                added: 0,
                updated: 0,
                unchanged: 2,
                failed: 1
            }
        );
        assert_eq!(emitted, 0);
    }

    #[test]
    fn scan_detects_updated_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("music");
        fs::create_dir_all(&root).unwrap();
        let covers = CoverStore::new(tmp.path().join("covers")).unwrap();
        let wav = root.join("a.wav");
        write_silence_wav(&wav, 1);
        let cancel = AtomicBool::new(false);
        let mut known = HashMap::new();
        known.insert(absolute_string(&wav), (1, 1));
        let (stats, _) = scan_root(&root, &known, &covers, &mut |_| {}, &cancel).unwrap();
        assert_eq!(stats.updated, 1);
        assert_eq!(stats.added, 0);
    }

    #[test]
    fn cancel_before_start_is_error() {
        let tmp = tempfile::tempdir().unwrap();
        let covers = CoverStore::new(tmp.path().join("covers")).unwrap();
        write_silence_wav(&tmp.path().join("a.wav"), 1);
        let cancel = AtomicBool::new(true);
        let mut called = 0;
        let r = scan_root(
            tmp.path(),
            &HashMap::new(),
            &covers,
            &mut |_| called += 1,
            &cancel,
        );
        assert!(r.is_err());
        assert_eq!(called, 0);
    }

    #[test]
    fn cancel_mid_scan_stops_after_current_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root: PathBuf = tmp.path().join("music");
        fs::create_dir_all(&root).unwrap();
        let covers = CoverStore::new(tmp.path().join("covers")).unwrap();
        write_silence_wav(&root.join("a.wav"), 1);
        write_silence_wav(&root.join("b.wav"), 1);
        let cancel = AtomicBool::new(false);
        let mut called = 0;
        let r = scan_root(
            &root,
            &HashMap::new(),
            &covers,
            &mut |_| {
                called += 1;
                cancel.store(true, Ordering::Relaxed);
            },
            &cancel,
        );
        assert!(r.is_err());
        assert_eq!(called, 1);
    }

    #[test]
    fn gain_parsing() {
        assert_eq!(parse_gain_db("-6.48 dB"), Some(-6.48));
        assert_eq!(parse_gain_db("+1.20 dB"), Some(1.2));
        assert_eq!(parse_gain_db("junk"), None);
        assert_eq!(parse_gain_db("NaN dB"), None);
        assert_eq!(parse_gain_db("inf dB"), None);
    }

    #[test]
    fn panic_inside_reader_becomes_error() {
        assert_eq!(guard_panic(|| Ok(5)).unwrap(), 5);
        let err = guard_panic::<u32>(|| panic!("битый тег")).unwrap_err();
        assert!(format!("{err:#}").contains("битый тег"));
        let err = guard_panic::<u32>(|| std::panic::panic_any(7u8)).unwrap_err();
        assert!(format!("{err:#}").contains("паника"));
    }

    #[test]
    fn missing_root_is_an_error_not_an_empty_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let covers = CoverStore::new(tmp.path().join("covers")).unwrap();
        let cancel = AtomicBool::new(false);
        let missing = tmp.path().join("unplugged-drive");
        let result = scan_root(&missing, &HashMap::new(), &covers, &mut |_| {}, &cancel);
        assert!(result.is_err(), "отсутствующая папка не должна давать пустой полный обход");
    }
}
