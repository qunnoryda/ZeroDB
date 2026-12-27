//! Интеграция обогащения: кеш текстов при старте трека, выключенная сеть, «Обновить»,
//! фоновые обложки. Сеть не используется: вместо неё — фейковый `MetadataSource`.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use core_model::*;
use metadata::deezer::DzTrack;
use metadata::genius::GeniusSong;
use metadata::itunes::ItTrack;
use metadata::musicbrainz::{MbRecording, MbRelease};
use phono_core::enrich::{LyricsQuery, LyricsSummary, MetadataSource};
use phono_core::{CoreConfig, CoreHandle, PlayerPort, spawn_with_source};
use providers::covers::CoverStore;
use storage::{Db, LyricsRow};

const REC_MBID: &str = "11111111-1111-1111-1111-111111111111";
const REL_MBID: &str = "22222222-2222-2222-2222-222222222222";

type Calls = Arc<Mutex<Vec<&'static str>>>;

/// Фейковые сервисы. Записывает обращения; `serve` включает ответы с обложкой.
struct FakeSource {
    calls: Calls,
    serve: Arc<AtomicBool>,
    lyrics: Option<LyricsSummary>,
    cover: Vec<u8>,
}

impl FakeSource {
    fn record(&self, what: &'static str) {
        self.calls.lock().unwrap().push(what);
    }
}

impl MetadataSource for FakeSource {
    fn lyrics(&self, _: &LyricsQuery) -> anyhow::Result<Option<LyricsSummary>> {
        self.record("lyrics");
        Ok(self.lyrics.clone())
    }
    fn mb_search(&self, title: &str, artist: &str, duration_ms: Option<u64>) -> anyhow::Result<Vec<MbRecording>> {
        self.record("mb");
        if !self.serve.load(Ordering::SeqCst) {
            return Ok(Vec::new());
        }
        // Точное совпадение с запросом: вердикт Auto.
        Ok(vec![MbRecording {
            id: REC_MBID.into(),
            title: title.into(),
            artist_credit: artist.into(),
            length_ms: duration_ms,
            isrcs: Vec::new(),
            releases: vec![MbRelease { id: REL_MBID.into(), title: "Album".into(), date: None, release_group_id: None }],
            score: 100,
        }])
    }
    fn caa_front(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
        self.record("caa");
        Ok(self.serve.load(Ordering::SeqCst).then(|| self.cover.clone()))
    }
    fn dz_by_isrc(&self, _: &str) -> anyhow::Result<Option<DzTrack>> {
        self.record("dz_isrc");
        Ok(None)
    }
    fn dz_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<DzTrack>> {
        self.record("dz_search");
        Ok(Vec::new())
    }
    fn itunes_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<ItTrack>> {
        self.record("itunes");
        Ok(Vec::new())
    }
    fn genius_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<GeniusSong>> {
        Ok(Vec::new())
    }
    fn genius_lyrics(&self, _: &str) -> anyhow::Result<Option<String>> {
        Ok(None)
    }
    fn download(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
        self.record("download");
        Ok(None)
    }
}

#[derive(Default)]
struct FakePlayer;

impl PlayerPort for FakePlayer {
    fn open(&mut self, _: &Path) -> anyhow::Result<u64> {
        Ok(1)
    }
    fn play(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn pause(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn stop(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn seek(&mut self, _: u64) -> anyhow::Result<()> {
        Ok(())
    }
    fn set_volume(&mut self, _: f32) {}
    fn set_muted(&mut self, _: bool) {}
}

/// PCM WAV 0,5 с с тегами INAM/IART (RIFF LIST INFO), чтобы сканер прочитал название и исполнителя.
fn write_tagged_wav(path: &Path, title: &str, artist: &str) {
    fn info_item(out: &mut Vec<u8>, id: &[u8; 4], text: &str) {
        let mut value = text.as_bytes().to_vec();
        value.push(0);
        out.extend_from_slice(id);
        out.extend_from_slice(&(value.len() as u32).to_le_bytes());
        out.extend_from_slice(&value);
        if value.len() % 2 == 1 {
            out.push(0);
        }
    }
    let samples = 22_050u32;
    let data_len = samples * 2;
    let mut info = b"INFO".to_vec();
    info_item(&mut info, b"INAM", title);
    info_item(&mut info, b"IART", artist);

    let mut b = Vec::new();
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&0u32.to_le_bytes()); // размер заполним ниже
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&44_100u32.to_le_bytes());
    b.extend_from_slice(&88_200u32.to_le_bytes());
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&16u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data_len.to_le_bytes());
    b.resize(b.len() + data_len as usize, 0);
    b.extend_from_slice(b"LIST");
    b.extend_from_slice(&(info.len() as u32).to_le_bytes());
    b.extend_from_slice(&info);
    let riff_size = (b.len() - 8) as u32;
    b[4..8].copy_from_slice(&riff_size.to_le_bytes());
    std::fs::write(path, b).unwrap();
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64
}

fn wait_for(rx: &Receiver<CoreEvent>, mut pred: impl FnMut(&CoreEvent) -> bool) -> CoreEvent {
    loop {
        let e = rx.recv_timeout(Duration::from_secs(10)).expect("событие не пришло");
        if pred(&e) {
            return e;
        }
    }
}

/// Отправляет запрос снимка и собирает события до ответа: тем самым известно, что актор обработал всё до него.
fn sync(core: &CoreHandle, rx: &Receiver<CoreEvent>) -> Vec<CoreEvent> {
    core.send(UiCommand::RequestFreshSnapshot);
    let mut seen = Vec::new();
    loop {
        let e = rx.recv_timeout(Duration::from_secs(10)).expect("снимок не пришёл");
        let done = matches!(e, CoreEvent::FullSnapshot { .. });
        seen.push(e);
        if done {
            return seen;
        }
    }
}

fn wait_until(mut cond: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while !cond() {
        assert!(start.elapsed() < Duration::from_secs(10), "условие не выполнилось");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn count(calls: &Calls, what: &str) -> usize {
    calls.lock().unwrap().iter().filter(|c| **c == what).count()
}

struct Harness {
    core: CoreHandle,
    join: JoinHandle<()>,
    rx: Receiver<CoreEvent>,
    calls: Calls,
    serve: Arc<AtomicBool>,
}

fn start(db_path: &Path, covers: &Path, lyrics: Option<LyricsSummary>, cover: Vec<u8>, serve: bool) -> Harness {
    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let serve = Arc::new(AtomicBool::new(serve));
    let source = FakeSource { calls: calls.clone(), serve: serve.clone(), lyrics, cover };
    let (tx, rx) = mpsc::channel();
    let config = CoreConfig { db_path: db_path.to_path_buf(), covers_dir: covers.to_path_buf() };
    let (core, join) = spawn_with_source(
        config,
        Box::new(FakePlayer),
        Box::new(move |e| {
            let _ = tx.send(e);
        }),
        Box::new(source),
    )
    .unwrap();
    wait_for(&rx, |e| matches!(e, CoreEvent::FullSnapshot { .. }));
    Harness { core, join, rx, calls, serve }
}

/// Добавляет папку с файлами и ждёт окончания сканирования; возвращает id записей по названию.
fn scan_and_ids(h: &Harness, music: &Path, titles: &[&str]) -> Vec<RecordingId> {
    h.core.send(UiCommand::Library(LibraryCommand::AddRoot { path: music.to_string_lossy().into_owned() }));
    wait_for(&h.rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::ScanProgress { done: true, .. })));
    let CoreEvent::Library(LibraryEvent::Tracks { rows, .. }) =
        wait_for(&h.rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::Tracks { .. })))
    else {
        unreachable!()
    };
    titles
        .iter()
        .map(|t| rows.iter().find(|r| r.title == *t).unwrap_or_else(|| panic!("нет трека {t}")).recording_id)
        .collect()
}

fn set_online_setting(db_path: &Path, value: &str) {
    let db = Db::open(db_path).unwrap();
    db.set_setting("metadata.online", value).unwrap();
}

fn lyrics_row(plain: &str, fetched_at_ms: i64) -> LyricsRow {
    LyricsRow {
        plain: Some(plain.into()),
        synced: Some("[00:01.50]first line\n[00:03.00]second line".into()),
        instrumental: false,
        source: "LRCLIB".into(),
        fetched_at_ms,
    }
}

#[test]
fn lyrics_come_from_cache_on_play_without_network() {
    let tmp = tempfile::tempdir().unwrap();
    let music = tmp.path().join("music");
    std::fs::create_dir_all(&music).unwrap();
    write_tagged_wav(&music.join("a.wav"), "Song A", "Artist A");
    let db_path = tmp.path().join("library.db");
    let h = start(&db_path, &tmp.path().join("covers"), None, Vec::new(), false);
    let ids = scan_and_ids(&h, &music, &["Song A"]);

    Db::open(&db_path).unwrap().lyrics_put(ids[0], &lyrics_row("cached words", now_ms())).unwrap();

    h.core.send(UiCommand::PlayRecording { recording_id: ids[0], candidate_id: None, enqueue_mode: EnqueueMode::PlayNow });
    let CoreEvent::Library(LibraryEvent::Lyrics { lyrics: Some(data), .. }) = wait_for(&h.rx, |e| {
        matches!(e, CoreEvent::Library(LibraryEvent::Lyrics { recording_id, lyrics: Some(_) }) if *recording_id == ids[0])
    }) else {
        unreachable!()
    };
    assert_eq!(data.plain.as_deref(), Some("cached words"));
    assert_eq!(data.source, "LRCLIB");
    assert_eq!(data.synced.len(), 2);
    assert_eq!(data.synced[0], LyricLine { time_ms: 1500, text: "first line".into(), ..Default::default() });
    assert_eq!(data.synced[1].time_ms, 3000);

    sync(&h.core, &h.rx);
    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
    assert_eq!(count(&h.calls, "lyrics"), 0, "свежий кеш не должен идти в сеть");
}

#[test]
fn metadata_off_sends_no_requests() {
    let tmp = tempfile::tempdir().unwrap();
    let music = tmp.path().join("music");
    std::fs::create_dir_all(&music).unwrap();
    write_tagged_wav(&music.join("a.wav"), "Song A", "Artist A");
    let db_path = tmp.path().join("library.db");
    set_online_setting(&db_path, "0");

    let h = start(&db_path, &tmp.path().join("covers"), Some(LyricsSummary { plain: Some("x".into()), ..Default::default() }), vec![1], true);
    let ids = scan_and_ids(&h, &music, &["Song A"]);
    h.core.send(UiCommand::PlayRecording { recording_id: ids[0], candidate_id: None, enqueue_mode: EnqueueMode::PlayNow });
    let events = sync(&h.core, &h.rx);
    let online = events.iter().rev().find_map(|e| match e {
        CoreEvent::FullSnapshot { online_metadata, .. } => Some(*online_metadata),
        _ => None,
    });
    assert_eq!(online, Some(false));
    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
    assert!(h.calls.lock().unwrap().is_empty(), "при выключенной настройке запросов быть не должно");
}

#[test]
fn online_setting_is_saved_and_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("library.db");
    let h = start(&db_path, &tmp.path().join("covers"), None, Vec::new(), false);
    h.core.send(UiCommand::SetOnlineMetadata { enabled: false });
    let events = sync(&h.core, &h.rx);
    assert!(events.iter().any(|e| matches!(e, CoreEvent::FullSnapshot { online_metadata: false, .. })));
    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
    assert_eq!(Db::open(&db_path).unwrap().get_setting("metadata.online").unwrap().as_deref(), Some("0"));
}

#[test]
fn refresh_bypasses_cache() {
    let tmp = tempfile::tempdir().unwrap();
    let music = tmp.path().join("music");
    std::fs::create_dir_all(&music).unwrap();
    write_tagged_wav(&music.join("a.wav"), "Song A", "Artist A");
    let db_path = tmp.path().join("library.db");
    let fresh_text = Some(LyricsSummary { plain: Some("new words".into()), ..Default::default() });
    let h = start(&db_path, &tmp.path().join("covers"), fresh_text, Vec::new(), false);
    let ids = scan_and_ids(&h, &music, &["Song A"]);
    let db = Db::open(&db_path).unwrap();
    db.lyrics_put(ids[0], &lyrics_row("old words", now_ms())).unwrap();
    drop(db);

    h.core.send(UiCommand::PlayRecording { recording_id: ids[0], candidate_id: None, enqueue_mode: EnqueueMode::PlayNow });
    wait_for(&h.rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::Lyrics { lyrics: Some(d), .. }) if d.plain.as_deref() == Some("old words")));
    assert_eq!(count(&h.calls, "lyrics"), 0);

    h.core.send(UiCommand::RefreshMetadata { recording_id: ids[0] });
    wait_for(&h.rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::Lyrics { lyrics: Some(d), .. }) if d.plain.as_deref() == Some("new words")));
    assert_eq!(count(&h.calls, "lyrics"), 1);

    sync(&h.core, &h.rx);
    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
    let row = Db::open(&db_path).unwrap().lyrics_get(ids[0]).unwrap().unwrap();
    assert_eq!(row.plain.as_deref(), Some("new words"));
}

#[test]
fn cover_fills_only_recordings_without_cover() {
    let tmp = tempfile::tempdir().unwrap();
    let music = tmp.path().join("music");
    std::fs::create_dir_all(&music).unwrap();
    write_tagged_wav(&music.join("a.wav"), "Song A", "Artist A");
    write_tagged_wav(&music.join("b.wav"), "Song B", "Artist B");
    let covers = tmp.path().join("covers");
    let db_path = tmp.path().join("library.db");

    let png_b = png(200, 40, [30, 120, 220]);
    let key_b = CoverStore::new(&covers).unwrap().store(&png_b).unwrap().0.0;

    // Сначала сеть отвечает «не найдено»: сканирование проходит без обложек.
    let h = start(&db_path, &covers, None, png_b.clone(), false);
    let ids = scan_and_ids(&h, &music, &["Song A", "Song B"]);
    let (id_a, id_b) = (ids[0], ids[1]);
    // Ждём, пока первый фоновый проход обойдёт обе записи (по одному iTunes-запросу на запись).
    wait_until(|| count(&h.calls, "itunes") >= 2);
    h.core.send(UiCommand::SetOnlineMetadata { enabled: false });
    sync(&h.core, &h.rx);

    // Пока сеть выключена, у A появляется (встроенная) обложка.
    let png_a = png(64, 64, [200, 60, 20]);
    let key_a = CoverStore::new(&covers).unwrap().store(&png_a).unwrap().0.0;
    Db::open(&db_path).unwrap().set_recording_cover(id_a, &key_a, 0x00C8_3C14, "LocalFileTags").unwrap();

    // Включаем: фоновый проход начинается заново. A пропускается (есть обложка), B — негативный
    // ответ свежий в кеше, поэтому сеть не трогается.
    h.calls.lock().unwrap().clear();
    h.serve.store(true, Ordering::SeqCst);
    h.core.send(UiCommand::SetOnlineMetadata { enabled: true });
    let events = sync(&h.core, &h.rx);
    assert!(events.iter().all(|e| !matches!(e, CoreEvent::Library(LibraryEvent::CoverUpdated { .. }))));
    assert_eq!(count(&h.calls, "mb"), 0, "свежий негативный кеш: фоновый проход сеть не трогает");

    // «Обновить» для B мимо кеша: обложка применяется.
    h.core.send(UiCommand::RefreshMetadata { recording_id: id_b });
    let CoreEvent::Library(LibraryEvent::CoverUpdated { recording_id, cover_key }) = wait_for(&h.rx, |e| {
        matches!(e, CoreEvent::Library(LibraryEvent::CoverUpdated { .. }))
    }) else {
        unreachable!()
    };
    assert_eq!(recording_id, id_b);
    assert_eq!(cover_key, key_b);

    let events = sync(&h.core, &h.rx);
    assert!(
        !events.iter().any(|e| matches!(e, CoreEvent::Library(LibraryEvent::CoverUpdated { recording_id, .. }) if *recording_id == id_a)),
        "запись с обложкой не должна получать новую"
    );
    assert_eq!(count(&h.calls, "mb"), 1, "сеть только по явному «Обновить» для B");
    assert_eq!(count(&h.calls, "caa"), 1, "обложка запрашивается только у записи без неё");

    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();

    let db = Db::open(&db_path).unwrap();
    let a = db.recording_meta(id_a).unwrap().unwrap();
    let b = db.recording_meta(id_b).unwrap().unwrap();
    assert_eq!(a.cover_key.as_deref(), Some(key_a.as_str()));
    assert_eq!(b.cover_key.as_deref(), Some(key_b.as_str()));
    assert_eq!(b.mb_recording_id.as_deref(), Some(REC_MBID));
    let origin = db.metadata_origin(id_b).unwrap().unwrap();
    assert!(origin.contains("cover=CoverArtArchive"), "{origin}");
}

/// Треки одного релиза: Cover Art Archive спрашивается один раз, второй трек берёт ту же обложку.
#[test]
fn cover_art_archive_is_asked_once_per_release() {
    let tmp = tempfile::tempdir().unwrap();
    let music = tmp.path().join("music");
    std::fs::create_dir_all(&music).unwrap();
    write_tagged_wav(&music.join("a.wav"), "Song A", "Artist");
    write_tagged_wav(&music.join("b.wav"), "Song B", "Artist");
    let covers = tmp.path().join("covers");
    let db_path = tmp.path().join("library.db");
    let png_r = png(120, 120, [10, 160, 90]);
    let key_r = CoverStore::new(&covers).unwrap().store(&png_r).unwrap().0.0;

    let h = start(&db_path, &covers, None, png_r.clone(), true);
    let ids = scan_and_ids(&h, &music, &["Song A", "Song B"]);
    let db = Db::open(&db_path).unwrap();
    wait_until(|| {
        ids.iter()
            .all(|id| db.recording_meta(*id).unwrap().unwrap().cover_key.as_deref() == Some(key_r.as_str()))
    });
    assert_eq!(count(&h.calls, "mb"), 2, "MusicBrainz — по запросу на трек");
    assert_eq!(count(&h.calls, "caa"), 1, "обложка релиза скачивается один раз");

    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
}

fn png(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb(rgb));
    let mut buf = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .unwrap();
    buf
}

/// Тексты, сохранённые до разметки по словам, один раз запрашиваются заново, но показываются сразу
/// и не пропадают, если сеть ничего не нашла. Свой текст не запрашивается.
#[test]
fn old_lyrics_are_refreshed_once_and_never_lost() {
    let tmp = tempfile::tempdir().unwrap();
    let music = tmp.path().join("music");
    std::fs::create_dir_all(&music).unwrap();
    write_tagged_wav(&music.join("a.wav"), "Song A", "Artist A");
    write_tagged_wav(&music.join("b.wav"), "Song B", "Artist B");
    let db_path = tmp.path().join("library.db");
    let covers = tmp.path().join("covers");
    let h = start(&db_path, &covers, None, Vec::new(), false);
    let ids = scan_and_ids(&h, &music, &["Song A", "Song B"]);
    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();

    {
        let db = Db::open(&db_path).unwrap();
        db.lyrics_put(ids[0], &lyrics_row("old words", now_ms())).unwrap();
        db.lyrics_put(ids[1], &LyricsRow { source: "свой текст".into(), ..lyrics_row("mine", now_ms()) }).unwrap();
        // как у базы прежней версии
        db.set_setting("internal.lyrics_words", "").unwrap();
        assert!(db.lyrics_get(ids[0]).unwrap().unwrap().fetched_at_ms > 0);
        db.lyrics_expire("свой текст").unwrap();
        assert_eq!(db.lyrics_get(ids[0]).unwrap().unwrap().fetched_at_ms, 0);
        assert!(db.lyrics_get(ids[1]).unwrap().unwrap().fetched_at_ms > 0);
    }

    let h = start(&db_path, &covers, None, Vec::new(), false);
    h.core.send(UiCommand::PlayRecording { recording_id: ids[0], candidate_id: None, enqueue_mode: EnqueueMode::PlayNow });
    for _ in 0..2 {
        // сначала сохранённый текст, затем ответ сети «не найден» — текст тот же
        let CoreEvent::Library(LibraryEvent::Lyrics { lyrics, .. }) =
            wait_for(&h.rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::Lyrics { .. })))
        else {
            unreachable!()
        };
        assert_eq!(lyrics.expect("текст на месте").plain.as_deref(), Some("old words"));
    }
    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
    let row = Db::open(&db_path).unwrap().lyrics_get(ids[0]).unwrap().unwrap();
    assert_eq!(row.plain.as_deref(), Some("old words"));
    assert!(row.fetched_at_ms > 0, "второй раз не запрашиваем");
}

/// Свёрнутое окно узнаёт о состоянии плеера и о тексте новой песни: от этого зависят кнопки на миниатюре в панели
/// задач, системный плеер Windows и Discord. Списки фонотеки ждут восстановления окна.
#[test]
fn minimized_window_still_gets_playback_and_lyrics() {
    let tmp = tempfile::tempdir().unwrap();
    let music = tmp.path().join("music");
    std::fs::create_dir_all(&music).unwrap();
    write_tagged_wav(&music.join("a.wav"), "Song A", "Artist A");
    let db_path = tmp.path().join("library.db");
    let h = start(&db_path, &tmp.path().join("covers"), None, Vec::new(), false);
    let ids = scan_and_ids(&h, &music, &["Song A"]);
    Db::open(&db_path).unwrap().lyrics_put(ids[0], &lyrics_row("words", now_ms())).unwrap();
    sync(&h.core, &h.rx);

    h.core.send(UiCommand::SetWindowState { visible: true, minimized: true });
    // хвост снимка, запрошенного до сворачивания: после него ядро молчит
    while h.rx.recv_timeout(Duration::from_millis(300)).is_ok() {}
    h.core.send(UiCommand::PlayRecording { recording_id: ids[0], candidate_id: None, enqueue_mode: EnqueueMode::PlayNow });
    let (mut playback, mut lyrics) = (false, false);
    while !(playback && lyrics) {
        match h.rx.recv_timeout(Duration::from_secs(10)).expect("событие не пришло") {
            CoreEvent::PlaybackUpdated(_) => playback = true,
            CoreEvent::Library(LibraryEvent::Lyrics { .. }) => lyrics = true,
            CoreEvent::QueueDelta { .. } | CoreEvent::Devices(_) => {}
            e => panic!("лишнее событие в свёрнутом окне: {e:?}"),
        }
    }
    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
}
