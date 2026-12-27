//! Общие помощники интеграционных тестов обогащения: фейковый источник, WAV-файлы и запуск ядра.
//! Сеть не используется: `FakeSource` отвечает из памяти и ведёт журнал обращений.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use core_model::*;
use metadata::deezer::DzTrack;
use metadata::genius::GeniusSong;
use metadata::itunes::ItTrack;
use metadata::musicbrainz::{MbRecording, MbRelease};
use phono_core::enrich::{LyricsQuery, LyricsSummary, MetadataSource};
use phono_core::{CoreConfig, CoreHandle, PlayerPort, spawn_with_source};

pub const REC_MBID: &str = "11111111-1111-1111-1111-111111111111";
pub const REL_MBID: &str = "22222222-2222-2222-2222-222222222222";

pub type Calls = Arc<Mutex<Vec<&'static str>>>;

/// Ответ сервиса текста песни.
#[derive(Clone, Debug)]
pub enum LyricsMode {
    Text(LyricsSummary),
    /// Сервис отвечает «текста нет» (негативный результат).
    Missing,
    /// Сетевой сбой.
    Fail,
}

pub struct FakeSource {
    pub calls: Calls,
    /// Включает ответы MusicBrainz (точное совпадение с запросом) и обложку из CAA.
    pub serve: Arc<AtomicBool>,
    pub lyrics: Arc<Mutex<LyricsMode>>,
    pub cover: Vec<u8>,
    /// Задержка ответа текста песни: позволяет наблюдать состояние «загрузка».
    pub lyrics_delay: Duration,
}

impl FakeSource {
    fn record(&self, what: &'static str) {
        self.calls.lock().unwrap().push(what);
    }
}

impl MetadataSource for FakeSource {
    fn lyrics(&self, _: &LyricsQuery) -> anyhow::Result<Option<LyricsSummary>> {
        self.record("lyrics");
        std::thread::sleep(self.lyrics_delay);
        match self.lyrics.lock().unwrap().clone() {
            LyricsMode::Text(t) => Ok(Some(t)),
            LyricsMode::Missing => Ok(None),
            LyricsMode::Fail => Err(anyhow::anyhow!("сеть недоступна")),
        }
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
pub struct FakePlayer;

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

/// PCM WAV 0,5 с. Без `tags` файл без тегов (сканер берёт название из имени, исполнителя — заглушку).
pub fn write_wav(path: &Path, tags: Option<(&str, &str)>) {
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
    let mut b = Vec::new();
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&0u32.to_le_bytes());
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
    if let Some((title, artist)) = tags {
        let mut info = b"INFO".to_vec();
        info_item(&mut info, b"INAM", title);
        info_item(&mut info, b"IART", artist);
        b.extend_from_slice(b"LIST");
        b.extend_from_slice(&(info.len() as u32).to_le_bytes());
        b.extend_from_slice(&info);
    }
    let riff_size = (b.len() - 8) as u32;
    b[4..8].copy_from_slice(&riff_size.to_le_bytes());
    std::fs::write(path, b).unwrap();
}

pub fn png(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb(rgb));
    let mut buf = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .unwrap();
    buf
}

/// Собирает и возвращает путь к заглушке адаптера (бинарники зависимостей cargo test сам не собирает).
pub fn stub_path() -> PathBuf {
    let status = std::process::Command::new(env!("CARGO"))
        .args(["build", "-q", "-p", "adapter-host", "--bin", "adapter-stub"])
        .status()
        .expect("cargo не запустился");
    assert!(status.success(), "заглушка не собралась");
    // Заглушка лежит в target/debug, а сам тест глубже — где именно, зависит от версии cargo.
    let name = if cfg!(windows) { "adapter-stub.exe" } else { "adapter-stub" };
    let exe = std::env::current_exe().unwrap();
    exe.ancestors().map(|dir| dir.join(name)).find(|p| p.is_file()).expect("заглушка не найдена рядом с тестом")
}

pub fn wait_for(rx: &Receiver<CoreEvent>, mut pred: impl FnMut(&CoreEvent) -> bool) -> CoreEvent {
    loop {
        let e = rx.recv_timeout(Duration::from_secs(10)).expect("событие не пришло");
        if pred(&e) {
            return e;
        }
    }
}

/// Отправляет запрос снимка и собирает события до ответа: известно, что актор обработал всё до него.
pub fn sync(core: &CoreHandle, rx: &Receiver<CoreEvent>) -> Vec<CoreEvent> {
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

pub fn wait_until(mut cond: impl FnMut() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(start.elapsed() < Duration::from_secs(10), "условие не выполнилось");
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn count(calls: &Calls, what: &str) -> usize {
    calls.lock().unwrap().iter().filter(|c| **c == what).count()
}

pub struct Harness {
    pub core: CoreHandle,
    pub join: JoinHandle<()>,
    pub rx: Receiver<CoreEvent>,
    pub calls: Calls,
    pub serve: Arc<AtomicBool>,
    pub lyrics: Arc<Mutex<LyricsMode>>,
}

pub struct Options {
    pub serve: bool,
    pub lyrics: LyricsMode,
    pub lyrics_delay: Duration,
    pub cover: Vec<u8>,
}

impl Default for Options {
    fn default() -> Self {
        Self { serve: false, lyrics: LyricsMode::Missing, lyrics_delay: Duration::ZERO, cover: Vec::new() }
    }
}

pub fn start(db_path: &Path, covers: &Path, opts: Options) -> Harness {
    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let serve = Arc::new(AtomicBool::new(opts.serve));
    let lyrics = Arc::new(Mutex::new(opts.lyrics));
    let source = FakeSource {
        calls: calls.clone(),
        serve: serve.clone(),
        lyrics: lyrics.clone(),
        cover: opts.cover,
        lyrics_delay: opts.lyrics_delay,
    };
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
    Harness { core, join, rx, calls, serve, lyrics }
}

/// Добавляет папку и ждёт окончания сканирования.
pub fn add_root_and_scan(h: &Harness, music: &Path) {
    h.core.send(UiCommand::Library(LibraryCommand::AddRoot { path: music.to_string_lossy().into_owned() }));
    wait_for(&h.rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::ScanProgress { done: true, .. })));
}

pub fn set_setting(db_path: &Path, key: &str, value: &str) {
    storage::Db::open(db_path).unwrap().set_setting(key, value).unwrap();
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64
}

/// Id записи по названию (до определения по сети название равно имени файла без расширения).
pub fn recording_titled(db_path: &Path, title: &str) -> RecordingId {
    let db = storage::Db::open(db_path).unwrap();
    let rows = db.list_tracks(0, 1000).unwrap();
    rows.iter().find(|r| r.title == title).unwrap_or_else(|| panic!("нет записи {title}")).recording_id
}
