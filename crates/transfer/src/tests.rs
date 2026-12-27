//! Офлайн-тесты: фейковый Fetcher в памяти, реальный WAV для AudioVerifier, временные папки.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use core_model::{
    CandidateId, NextAction, ReasonCode, RecordingId, ScannedTrack, TransferId, TransferPhase, TransferProgressItem,
};
use storage::{CacheStatus, CacheTier, Db, NewCachedAsset};

use crate::{
    AudioVerifier, CacheIndex, DbCacheIndex, DiskSpace, DownloadRequest, EnqueueRequest, FetchError, Fetcher,
    OpenedStream, TransferConfig, TransferEvent, TransferManager, VerifyError, VerifyInfo, Verifier,
};

// ---------------------------------------------------------------------------
// Фейки
// ---------------------------------------------------------------------------

/// Фейковый источник: отдаёт `body` кусками, умеет Range, медленную отдачу и один обрыв посреди потока.
struct FakeFetcher {
    body: Vec<u8>,
    range_supported: bool,
    chunk: usize,
    delay: Duration,
    /// Абсолютное смещение, на котором следующий поток оборвётся ошибкой (одноразово).
    fail_at: Mutex<Option<usize>>,
    /// `range_start` каждого вызова `open`.
    requests: Mutex<Vec<u64>>,
    opens: AtomicUsize,
    active: Arc<AtomicUsize>,
    max_active: AtomicUsize,
}

impl FakeFetcher {
    fn new(body: Vec<u8>) -> Self {
        Self {
            body,
            range_supported: true,
            chunk: 16 * 1024,
            delay: Duration::ZERO,
            fail_at: Mutex::new(None),
            requests: Mutex::new(Vec::new()),
            opens: AtomicUsize::new(0),
            active: Arc::new(AtomicUsize::new(0)),
            max_active: AtomicUsize::new(0),
        }
    }

    fn slow(mut self, chunk: usize, delay: Duration) -> Self {
        self.chunk = chunk;
        self.delay = delay;
        self
    }

    fn without_range(mut self) -> Self {
        self.range_supported = false;
        self
    }

    fn failing_at(self, offset: usize) -> Self {
        *self.fail_at.lock().unwrap() = Some(offset);
        self
    }
}

struct FakeReader {
    data: Vec<u8>,
    pos: usize,
    chunk: usize,
    delay: Duration,
    fail_tail: bool,
    active: Arc<AtomicUsize>,
}

impl Read for FakeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.data.len() {
            if self.fail_tail {
                self.fail_tail = false;
                return Err(io::Error::other("injected failure"));
            }
            return Ok(0);
        }
        if !self.delay.is_zero() {
            thread::sleep(self.delay);
        }
        let n = buf.len().min(self.chunk).min(self.data.len() - self.pos);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl Drop for FakeReader {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Fetcher for FakeFetcher {
    fn open(&self, req: &DownloadRequest) -> Result<OpenedStream, FetchError> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        self.requests.lock().unwrap().push(req.range_start);
        let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(now, Ordering::SeqCst);

        let len = self.body.len();
        let start = if self.range_supported { (req.range_start as usize).min(len) } else { 0 };
        let injected = self.fail_at.lock().unwrap().take();
        let (end, fail_tail) = match injected {
            Some(f) if f > start && f < len => (f, true),
            _ => (len, false),
        };
        let reader = FakeReader {
            data: self.body[start..end].to_vec(),
            pos: 0,
            chunk: self.chunk,
            delay: self.delay,
            fail_tail,
            active: Arc::clone(&self.active),
        };
        Ok(OpenedStream {
            total_len: Some(len as u64),
            accepts_range: self.range_supported,
            start_offset: start as u64,
            reader: Box::new(reader),
        })
    }
}

/// Проверка, которая принимает любой файл.
struct AcceptVerifier;

impl Verifier for AcceptVerifier {
    fn verify(&self, _path: &Path, _ext: &str) -> Result<VerifyInfo, VerifyError> {
        Ok(VerifyInfo { codec: "test".into(), duration_ms: Some(1), sample_rate: Some(8000) })
    }
}

/// Проверка, которая запоминает, существовал ли итоговый файл во время проверки (должен не существовать).
struct CheckingVerifier {
    inner: Box<dyn Verifier>,
    final_existed_during_verify: AtomicBool,
}

impl Verifier for CheckingVerifier {
    fn verify(&self, path: &Path, ext: &str) -> Result<VerifyInfo, VerifyError> {
        let text = path.to_string_lossy().into_owned();
        if let Some(final_text) = text.strip_suffix(".part") {
            if Path::new(final_text).exists() {
                self.final_existed_during_verify.store(true, Ordering::SeqCst);
            }
        }
        self.inner.verify(path, ext)
    }
}

struct FixedDisk(u64);

impl DiskSpace for FixedDisk {
    fn available_bytes(&self, _dir: &Path) -> io::Result<u64> {
        Ok(self.0)
    }
}

/// Фейк с паузой: каждый кусок тела отдаётся только после сигнала из `gate`.
/// `true` — отдать кусок, `false` — оборвать поток ошибкой. Конец тела отдаётся без сигнала.
struct GatedFetcher {
    body: Vec<u8>,
    chunk: usize,
    gate: Mutex<Option<Receiver<bool>>>,
}

impl GatedFetcher {
    fn new(body: Vec<u8>, chunk: usize, gate: Receiver<bool>) -> Self {
        Self { body, chunk, gate: Mutex::new(Some(gate)) }
    }
}

struct GatedReader {
    data: Vec<u8>,
    pos: usize,
    chunk: usize,
    gate: Receiver<bool>,
}

impl Read for GatedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.data.len() {
            return Ok(0);
        }
        match self.gate.recv() {
            Ok(true) => {}
            Ok(false) => return Err(io::Error::other("injected failure")),
            Err(_) => return Err(io::Error::other("gate closed")),
        }
        let n = buf.len().min(self.chunk).min(self.data.len() - self.pos);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl Fetcher for GatedFetcher {
    fn open(&self, _req: &DownloadRequest) -> Result<OpenedStream, FetchError> {
        let gate = self.gate.lock().unwrap().take().expect("поток открывается один раз");
        let len = self.body.len() as u64;
        Ok(OpenedStream {
            total_len: Some(len),
            accepts_range: false,
            start_offset: 0,
            reader: Box::new(GatedReader { data: self.body.clone(), pos: 0, chunk: self.chunk, gate }),
        })
    }
}

// ---------------------------------------------------------------------------
// Помощники
// ---------------------------------------------------------------------------

/// WAV PCM 8 кГц, моно, 16 бит, синусоида. Длительность `millis`.
fn wav_bytes(millis: u32) -> Vec<u8> {
    let rate: u32 = 8000;
    let frames = (rate * millis / 1000) as usize;
    let data_len = (frames * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // моно
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for i in 0..frames {
        let t = i as f32 / rate as f32;
        let sample = (f32::sin(t * 440.0 * std::f32::consts::TAU) * 8000.0) as i16;
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

/// Произвольные байты, которые не являются аудио.
fn junk_bytes(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 % 251) as u8).collect()
}

fn blake3_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Временная библиотека: корень `/music` и `n` локальных кандидатов.
fn library(index: &DbCacheIndex, n: usize) -> Vec<(RecordingId, CandidateId)> {
    index.with_db(|db| {
        db.add_root("/music").unwrap();
        (0..n)
            .map(|i| {
                let path = format!("/music/track{i}.mp3");
                let track = ScannedTrack {
                    path: path.clone(),
                    size_bytes: 1000,
                    mtime_ms: 1_700_000_000_000,
                    title: format!("Track {i}"),
                    artist: "Artist".into(),
                    duration_ms: Some(180_000),
                    ..Default::default()
                };
                db.upsert_local_track("/music", &track).unwrap()
            })
            .collect()
    })
}

struct Harness {
    _dir: tempfile::TempDir,
    cache: PathBuf,
    index: Arc<DbCacheIndex>,
    manager: TransferManager,
    events: Receiver<TransferEvent>,
}

impl Harness {
    fn new(
        fetcher: Arc<dyn Fetcher>,
        verifier: Arc<dyn Verifier>,
        candidates: usize,
        tweak: impl FnOnce(&mut TransferConfig),
        disk: Option<Arc<dyn DiskSpace>>,
    ) -> (Self, Vec<(RecordingId, CandidateId)>) {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache").join("audio");
        let index = Arc::new(DbCacheIndex::new(Db::open_in_memory().unwrap()));
        let cands = library(&index, candidates);
        let mut cfg = TransferConfig::new(&cache);
        tweak(&mut cfg);
        let (tx, rx) = channel();
        let store: Arc<dyn CacheIndex> = index.clone();
        let manager = match disk {
            Some(disk) => TransferManager::with_disk_space(cfg, fetcher, verifier, store, disk, tx),
            None => TransferManager::new(cfg, fetcher, verifier, store, tx),
        };
        (Self { _dir: dir, cache, index, manager, events: rx }, cands)
    }

    fn final_path(&self, c: CandidateId, ext: &str) -> PathBuf {
        self.cache.join(format!("objects/{:02x}/{}.{}", c.0 & 0xff, c.0, ext))
    }

    fn part_path(&self, c: CandidateId, ext: &str) -> PathBuf {
        let mut p = self.final_path(c, ext).into_os_string();
        p.push(".part");
        PathBuf::from(p)
    }
}

fn request(rec: RecordingId, cand: CandidateId) -> EnqueueRequest {
    EnqueueRequest {
        candidate_id: cand,
        recording_id: rec,
        source: DownloadRequest {
            url: format!("https://example.test/stream/{}", cand.0),
            headers: vec![("X-Test".into(), "1".into())],
            range_start: 0,
            layout: Default::default(),
        },
        ext: "mp3".into(),
        tier: CacheTier::Ephemeral,
        expected_bytes: None,
    }
}

/// Ждёт событие с элементом, удовлетворяющим `pred`. Просматривает и уже накопленные события.
fn wait_for(rx: &Receiver<TransferEvent>, mut pred: impl FnMut(&TransferProgressItem) -> bool) -> TransferProgressItem {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "таймаут ожидания события");
        match rx.recv_timeout(remaining) {
            Ok(TransferEvent::Updated(items)) => {
                if let Some(item) = items.into_iter().find(|i| pred(i)) {
                    return item;
                }
            }
            Ok(TransferEvent::CacheRemoved(_)) => {}
            Err(e) => panic!("канал событий закрыт: {e}"),
        }
    }
}

fn wait_phase(rx: &Receiver<TransferEvent>, id: TransferId, phase: TransferPhase) -> TransferProgressItem {
    wait_for(rx, |i| i.transfer_id == id && i.phase == phase)
}

/// Опрашивает условие до таймаута (для состояния растущего файла, которое не приходит событиями).
fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !cond() {
        assert!(Instant::now() < deadline, "таймаут ожидания: {what}");
        thread::sleep(Duration::from_millis(2));
    }
}

fn publish_direct(index: &DbCacheIndex, cache: &Path, c: CandidateId, tier: CacheTier, bytes: usize) {
    let rel = format!("objects/{:02x}/{}.mp3", c.0 & 0xff, c.0);
    let path = cache.join(&rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, vec![7u8; bytes]).unwrap();
    index
        .publish(&NewCachedAsset {
            candidate_id: c,
            rel_path: rel,
            tier,
            byte_size: bytes as u64,
            codec: "mp3".into(),
            duration_ms: None,
            blake3_hash: "00".repeat(32),
            sample_rate_hz: None,
        })
        .unwrap();
}

// ---------------------------------------------------------------------------
// AudioVerifier
// ---------------------------------------------------------------------------

#[test]
fn audio_verifier_accepts_real_wav() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tone.mp3.part");
    fs::write(&path, wav_bytes(3000)).unwrap();
    let info = AudioVerifier.verify(&path, "wav").unwrap();
    assert_eq!(info.sample_rate, Some(8000));
    let duration = info.duration_ms.expect("длительность известна");
    assert!((2900..=3100).contains(&duration), "длительность {duration}");
    assert!(!info.codec.is_empty());
}

#[test]
fn frames_to_ms_guards_zero_rate_and_overflow() {
    assert_eq!(crate::verify::frames_to_ms(48_000, 48_000), Some(1000));
    assert_eq!(crate::verify::frames_to_ms(1, 0), None);
    assert_eq!(crate::verify::frames_to_ms(u64::MAX, 44_100), None);
}

#[test]
fn audio_verifier_rejects_junk() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("junk.mp3.part");
    fs::write(&path, junk_bytes(4096)).unwrap();
    let err = AudioVerifier.verify(&path, "mp3").unwrap_err();
    assert!(matches!(err, VerifyError::Unsupported(_) | VerifyError::Corrupt(_)), "{err:?}");
}

#[test]
fn audio_verifier_rejects_truncated_wav_header_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("empty.wav.part");
    // Только заголовок, без единого кадра.
    let mut bytes = wav_bytes(0);
    bytes.truncate(44);
    fs::write(&path, bytes).unwrap();
    assert!(AudioVerifier.verify(&path, "wav").is_err());
}

// ---------------------------------------------------------------------------
// Конвейер
// ---------------------------------------------------------------------------

#[test]
fn happy_path_publishes_atomically() {
    let body = wav_bytes(3000);
    let fetcher = Arc::new(FakeFetcher::new(body.clone()));
    let verifier = Arc::new(CheckingVerifier { inner: Box::new(AudioVerifier), final_existed_during_verify: AtomicBool::new(false) });
    let verifier_ref = Arc::clone(&verifier);
    let (h, cands) = Harness::new(fetcher.clone(), verifier, 1, |_| {}, None);
    let (rec, cand) = cands[0];

    let id = h.manager.enqueue(request(rec, cand)).unwrap();
    wait_phase(&h.events, id, TransferPhase::Ready);

    let final_path = h.final_path(cand, "mp3");
    assert!(!h.part_path(cand, "mp3").exists(), ".part должен исчезнуть после публикации");
    assert_eq!(fs::read(&final_path).unwrap(), body);
    assert!(!verifier_ref.final_existed_during_verify.load(Ordering::SeqCst), "итогового файла не должно быть до коммита");

    let row = h.index.get(cand).unwrap().expect("строка кеша");
    assert_eq!(row.status, CacheStatus::Ready);
    assert_eq!(row.tier, CacheTier::Ephemeral);
    assert_eq!(row.byte_size, body.len() as u64);
    assert_eq!(row.blake3_hash, blake3_hex(&body));
    assert!(!row.codec.is_empty());
    assert_eq!(h.manager.path_for(cand).as_deref(), Some(final_path.as_path()));

    let snap = h.manager.snapshot();
    let item = snap.iter().find(|i| i.transfer_id == id).unwrap();
    assert_eq!(item.phase, TransferPhase::Ready);
    assert_eq!(item.reason_code, ReasonCode::Ok);
    assert_eq!(item.next_action, NextAction::PlayCached);
    assert_eq!(item.received_bytes, body.len() as u64);
}

#[test]
fn resume_after_failure_uses_range() {
    let body = wav_bytes(3000);
    let cut = 20_000;
    let fetcher = Arc::new(FakeFetcher::new(body.clone()).failing_at(cut));
    let (h, cands) = Harness::new(fetcher.clone(), Arc::new(AudioVerifier), 1, |_| {}, None);
    let (rec, cand) = cands[0];

    let first = h.manager.enqueue(request(rec, cand)).unwrap();
    let failed = wait_phase(&h.events, first, TransferPhase::Failed);
    assert_eq!(failed.reason_code, ReasonCode::NetworkError);
    assert_eq!(failed.next_action, NextAction::Retry);
    assert_eq!(fs::metadata(h.part_path(cand, "mp3")).unwrap().len(), cut as u64, ".part хранит полученное");
    assert!(!h.final_path(cand, "mp3").exists());
    assert!(h.index.get(cand).unwrap().is_none());

    let second = h.manager.enqueue(request(rec, cand)).unwrap();
    assert_ne!(first, second, "повтор после ошибки — новая загрузка");
    wait_phase(&h.events, second, TransferPhase::Ready);

    assert_eq!(*fetcher.requests.lock().unwrap(), vec![0, cut as u64]);
    assert_eq!(fs::read(h.final_path(cand, "mp3")).unwrap(), body);
    assert_eq!(h.index.get(cand).unwrap().unwrap().blake3_hash, blake3_hex(&body));
}

#[test]
fn resume_without_range_support_restarts_from_zero() {
    let body = wav_bytes(3000);
    let fetcher = Arc::new(FakeFetcher::new(body.clone()).without_range().failing_at(20_000));
    let (h, cands) = Harness::new(fetcher.clone(), Arc::new(AudioVerifier), 1, |_| {}, None);
    let (rec, cand) = cands[0];

    let first = h.manager.enqueue(request(rec, cand)).unwrap();
    wait_phase(&h.events, first, TransferPhase::Failed);
    let second = h.manager.enqueue(request(rec, cand)).unwrap();
    wait_phase(&h.events, second, TransferPhase::Ready);

    // Сервер проигнорировал Range: второй запрос начинается с нуля, и файл собран заново.
    assert_eq!(*fetcher.requests.lock().unwrap(), vec![0, 20_000]);
    assert_eq!(fs::read(h.final_path(cand, "mp3")).unwrap(), body);
}

#[test]
fn cancel_removes_part() {
    let body = junk_bytes(1024 * 1024);
    let fetcher = Arc::new(FakeFetcher::new(body).slow(1024, Duration::from_millis(2)));
    let (h, cands) = Harness::new(fetcher, Arc::new(AcceptVerifier), 1, |_| {}, None);
    let (rec, cand) = cands[0];

    let id = h.manager.enqueue(request(rec, cand)).unwrap();
    wait_for(&h.events, |i| i.transfer_id == id && i.phase == TransferPhase::Downloading && i.received_bytes > 0);
    assert!(h.part_path(cand, "mp3").exists());

    h.manager.cancel(id).unwrap();
    wait_phase(&h.events, id, TransferPhase::Cancelled);

    assert!(!h.part_path(cand, "mp3").exists(), ".part удалён при отмене");
    assert!(!h.final_path(cand, "mp3").exists());
    assert!(h.index.get(cand).unwrap().is_none());
    assert!(h.manager.path_for(cand).is_none());
}

#[test]
fn enqueue_after_cancel_starts_new_download() {
    let body = junk_bytes(256 * 1024);
    let fetcher = Arc::new(FakeFetcher::new(body).slow(1024, Duration::from_millis(2)));
    let (h, cands) = Harness::new(fetcher, Arc::new(AcceptVerifier), 1, |_| {}, None);
    let (rec, cand) = cands[0];

    let first = h.manager.enqueue(request(rec, cand)).unwrap();
    wait_for(&h.events, |i| i.transfer_id == first && i.phase == TransferPhase::Downloading && i.received_bytes > 0);
    h.manager.cancel(first).unwrap();
    // Фаза ещё Downloading, но отмена выставлена: повторный запрос не должен вернуть эту загрузку.
    let second = h.manager.enqueue(request(rec, cand)).unwrap();
    assert_ne!(second, first, "отменённая загрузка не переиспользуется");

    wait_phase(&h.events, second, TransferPhase::Ready);
    assert!(h.final_path(cand, "mp3").exists(), "новая загрузка доведена до конца");
    assert!(!h.part_path(cand, "mp3").exists());
}

#[test]
fn cancel_of_queued_transfer_is_immediate() {
    let fetcher = Arc::new(FakeFetcher::new(junk_bytes(256 * 1024)).slow(1024, Duration::from_millis(5)));
    let (h, cands) = Harness::new(fetcher.clone(), Arc::new(AcceptVerifier), 3, |c| c.max_parallel = 1, None);
    let (r0, c0) = cands[0];
    let (r1, c1) = cands[1];
    let first = h.manager.enqueue(request(r0, c0)).unwrap();
    let queued = h.manager.enqueue(request(r1, c1)).unwrap();
    wait_for(&h.events, |i| i.transfer_id == first && i.received_bytes > 0);

    h.manager.cancel(queued).unwrap();
    wait_phase(&h.events, queued, TransferPhase::Cancelled);
    assert_eq!(fetcher.opens.load(Ordering::SeqCst), 1, "отменённая в очереди загрузка не стартует");
    h.manager.cancel(first).unwrap();
    wait_phase(&h.events, first, TransferPhase::Cancelled);
}

/// Проверка, которая падает паникой (как может случиться с кривым файлом в декодере).
struct PanickingVerifier;

impl Verifier for PanickingVerifier {
    fn verify(&self, _path: &Path, _ext: &str) -> Result<VerifyInfo, VerifyError> {
        panic!("тест: паника декодера");
    }
}

#[test]
fn verifier_panic_fails_transfer_and_frees_slot() {
    let fetcher = Arc::new(FakeFetcher::new(junk_bytes(16 * 1024)));
    let (h, cands) = Harness::new(fetcher, Arc::new(PanickingVerifier), 2, |c| c.max_parallel = 1, None);
    let (rec0, cand0) = cands[0];
    let (rec1, cand1) = cands[1];

    // Один слот: если паника оставит его занятым, второй трек не стартует и тест упрётся в таймаут.
    let first = h.manager.enqueue(request(rec0, cand0)).unwrap();
    let item = wait_phase(&h.events, first, TransferPhase::Failed);
    assert_eq!(item.reason_code, ReasonCode::CorruptedAudio);
    assert!(!h.part_path(cand0, "mp3").exists(), "после паники .part удалён");

    let second = h.manager.enqueue(request(rec1, cand1)).unwrap();
    assert_ne!(first, second, "повторная заявка создаёт новую загрузку, а не возвращает мёртвую");
    wait_phase(&h.events, second, TransferPhase::Failed);
}

#[test]
fn verify_failure_publishes_nothing() {
    let fetcher = Arc::new(FakeFetcher::new(junk_bytes(64 * 1024)));
    let (h, cands) = Harness::new(fetcher, Arc::new(AudioVerifier), 1, |_| {}, None);
    let (rec, cand) = cands[0];

    let id = h.manager.enqueue(request(rec, cand)).unwrap();
    let item = wait_phase(&h.events, id, TransferPhase::Failed);
    assert!(
        matches!(item.reason_code, ReasonCode::UnsupportedFormat | ReasonCode::CorruptedAudio),
        "{:?}",
        item.reason_code
    );
    assert_eq!(item.next_action, NextAction::SelectOtherCandidate);
    assert!(!h.part_path(cand, "mp3").exists(), "битый .part удалён");
    assert!(!h.final_path(cand, "mp3").exists());
    assert!(h.index.get(cand).unwrap().is_none());
    assert!(h.manager.path_for(cand).is_none());
}

#[test]
fn dedupe_returns_existing_transfer_and_ready_file() {
    let body = wav_bytes(3000);
    let fetcher = Arc::new(FakeFetcher::new(body).slow(4096, Duration::from_millis(1)));
    let (h, cands) = Harness::new(fetcher.clone(), Arc::new(AudioVerifier), 1, |_| {}, None);
    let (rec, cand) = cands[0];

    let a = h.manager.enqueue(request(rec, cand)).unwrap();
    let b = h.manager.enqueue(request(rec, cand)).unwrap();
    assert_eq!(a, b, "повторная заявка на активного кандидата");

    wait_phase(&h.events, a, TransferPhase::Ready);
    let c = h.manager.enqueue(request(rec, cand)).unwrap();
    assert_eq!(a, c, "готовый кандидат не скачивается заново");
    assert_eq!(fetcher.opens.load(Ordering::SeqCst), 1);
}

#[test]
fn file_cached_before_restart_is_ready_without_download() {
    // Файл лежит в кеше с прошлого запуска: индекс и диск уже согласованы.
    let fetcher = Arc::new(FakeFetcher::new(junk_bytes(4096)));
    let (h, cands) = Harness::new(fetcher.clone(), Arc::new(AcceptVerifier), 1, |_| {}, None);
    let (rec, cand) = cands[0];
    publish_direct(&h.index, &h.cache, cand, CacheTier::Ephemeral, 4096);

    let id = h.manager.enqueue(request(rec, cand)).unwrap();
    let item = h.manager.snapshot().into_iter().find(|i| i.transfer_id == id).unwrap();
    assert_eq!(item.phase, TransferPhase::Ready, "кешированный файл не качается заново");
    assert!(!matches!(item.phase, TransferPhase::Queued | TransferPhase::Downloading | TransferPhase::Verifying));
    assert_eq!(fetcher.opens.load(Ordering::SeqCst), 0);
    assert!(h.manager.path_for(cand).is_some());
}

#[test]
fn parallel_limit_is_two() {
    let body = junk_bytes(64 * 1024);
    let fetcher = Arc::new(FakeFetcher::new(body).slow(4096, Duration::from_millis(3)));
    let (h, cands) = Harness::new(fetcher.clone(), Arc::new(AcceptVerifier), 4, |_| {}, None);

    let ids: Vec<TransferId> = cands.iter().map(|(r, c)| h.manager.enqueue(request(*r, *c)).unwrap()).collect();
    // Одно ожидание на все загрузки: события, которые прочитал предыдущий wait, не теряются.
    let mut ready: HashSet<TransferId> = HashSet::new();
    while ready.len() < ids.len() {
        let item = wait_for(&h.events, |i| i.phase == TransferPhase::Ready && ids.contains(&i.transfer_id));
        ready.insert(item.transfer_id);
    }
    assert_eq!(fetcher.max_active.load(Ordering::SeqCst), 2);
    assert_eq!(fetcher.opens.load(Ordering::SeqCst), 4);
}

#[test]
fn free_space_guard_blocks_start() {
    let fetcher = Arc::new(FakeFetcher::new(wav_bytes(1000)));
    let disk: Arc<dyn DiskSpace> = Arc::new(FixedDisk(100 * 1024 * 1024));
    let (h, cands) = Harness::new(fetcher.clone(), Arc::new(AcceptVerifier), 1, |_| {}, Some(disk));
    let (rec, cand) = cands[0];

    let id = h.manager.enqueue(request(rec, cand)).unwrap();
    let item = wait_phase(&h.events, id, TransferPhase::Failed);
    assert_eq!(item.reason_code, ReasonCode::CacheLimitExceeded);
    assert_eq!(item.next_action, NextAction::FreeCacheSpace);
    assert_eq!(fetcher.opens.load(Ordering::SeqCst), 0, "сеть не трогаем при нехватке места");
    assert!(!h.part_path(cand, "mp3").exists());
}

#[test]
fn enough_free_space_allows_download() {
    let fetcher = Arc::new(FakeFetcher::new(wav_bytes(1000)));
    let disk: Arc<dyn DiskSpace> = Arc::new(FixedDisk(10 * 1024 * 1024 * 1024));
    let (h, cands) = Harness::new(fetcher, Arc::new(AcceptVerifier), 1, |_| {}, Some(disk));
    let (rec, cand) = cands[0];
    let id = h.manager.enqueue(request(rec, cand)).unwrap();
    wait_phase(&h.events, id, TransferPhase::Ready);
}

#[test]
fn pin_survives_publish_and_checks_candidate() {
    let fetcher = Arc::new(FakeFetcher::new(wav_bytes(1000)));
    let (h, cands) = Harness::new(fetcher, Arc::new(AcceptVerifier), 2, |_| {}, None);
    let (rec, cand) = cands[0];
    let (_, other) = cands[1];

    // Закрепление не кешированного и не загружаемого кандидата — ошибка.
    assert!(h.manager.pin(other, true).is_err());

    let mut req = request(rec, cand);
    req.tier = CacheTier::Pinned;
    let id = h.manager.enqueue(req).unwrap();
    wait_phase(&h.events, id, TransferPhase::Ready);
    assert_eq!(h.index.get(cand).unwrap().unwrap().tier, CacheTier::Pinned);

    h.manager.pin(cand, false).unwrap();
    assert_eq!(h.index.get(cand).unwrap().unwrap().tier, CacheTier::Ephemeral);
}

// ---------------------------------------------------------------------------
// Кеш: вытеснение, сверка
// ---------------------------------------------------------------------------

#[test]
fn lru_eviction_respects_pinned_and_protected() {
    let (h, cands) = Harness::new(Arc::new(FakeFetcher::new(Vec::new())), Arc::new(AcceptVerifier), 4, |c| c.ephemeral_limit_bytes = 150, None);
    let (c1, c2, c3, c4) = (cands[0].1, cands[1].1, cands[2].1, cands[3].1);
    publish_direct(&h.index, &h.cache, c1, CacheTier::Pinned, 100);
    publish_direct(&h.index, &h.cache, c2, CacheTier::Ephemeral, 100);
    publish_direct(&h.index, &h.cache, c3, CacheTier::Ephemeral, 100);
    publish_direct(&h.index, &h.cache, c4, CacheTier::Ephemeral, 100);
    h.index.touch(c2, 1).unwrap();
    h.index.touch(c3, 2).unwrap();
    h.index.touch(c4, 3).unwrap();

    let protected: HashSet<CandidateId> = [c2].into_iter().collect();
    let report = h.manager.evict_if_needed(&protected).unwrap();

    assert_eq!(report.removed, vec![c3, c4]);
    assert!(report.skipped.is_empty());
    assert_eq!(report.freed_bytes, 200);
    assert!(h.final_path(c1, "mp3").exists(), "закреплённый не трогаем");
    assert!(h.final_path(c2, "mp3").exists(), "защищённый не трогаем");
    assert!(!h.final_path(c3, "mp3").exists());
    assert!(!h.final_path(c4, "mp3").exists());
    assert!(h.index.get(c3).unwrap().is_none());
    assert!(h.index.get(c4).unwrap().is_none());
    assert_eq!(h.index.get(c1).unwrap().unwrap().tier, CacheTier::Pinned);

    let removed: Vec<CandidateId> = h
        .events
        .try_iter()
        .filter_map(|e| match e {
            TransferEvent::CacheRemoved(c) => Some(c),
            _ => None,
        })
        .collect();
    assert_eq!(removed, vec![c3, c4]);
}

#[test]
fn eviction_below_limit_is_noop() {
    let (h, cands) = Harness::new(Arc::new(FakeFetcher::new(Vec::new())), Arc::new(AcceptVerifier), 1, |_| {}, None);
    publish_direct(&h.index, &h.cache, cands[0].1, CacheTier::Ephemeral, 100);
    let report = h.manager.evict_if_needed(&HashSet::new()).unwrap();
    assert!(report.removed.is_empty());
    assert!(h.final_path(cands[0].1, "mp3").exists());
}

#[cfg(windows)]
#[test]
fn eviction_failure_returns_row_to_ready() {
    use std::os::windows::fs::OpenOptionsExt;

    // Открытый без FILE_SHARE_DELETE дескриптор не даёт удалить файл (как проигрыватель, держащий трек).
    let (h, cands) = Harness::new(Arc::new(FakeFetcher::new(Vec::new())), Arc::new(AcceptVerifier), 1, |c| c.ephemeral_limit_bytes = 10, None);
    let c = cands[0].1;
    publish_direct(&h.index, &h.cache, c, CacheTier::Ephemeral, 100);
    let path = h.final_path(c, "mp3");
    const FILE_SHARE_READ: u32 = 0x1;
    const FILE_SHARE_WRITE: u32 = 0x2;
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(&path)
        .unwrap();

    let report = h.manager.evict_if_needed(&HashSet::new()).unwrap();
    drop(held);

    assert_eq!(report.skipped, vec![c]);
    assert!(report.removed.is_empty());
    assert!(path.exists());
    assert_eq!(h.index.get(c).unwrap().unwrap().status, CacheStatus::Ready);
    assert!(h.manager.path_for(c).is_some());
}

#[test]
fn reconcile_removes_orphans_and_finishes_pending_delete() {
    let (h, cands) = Harness::new(Arc::new(FakeFetcher::new(Vec::new())), Arc::new(AcceptVerifier), 4, |_| {}, None);
    let (c_ok, c_missing, c_pending, c_orphan_row) = (cands[0].1, cands[1].1, cands[2].1, cands[3].1);

    // Хороший файл с строкой.
    publish_direct(&h.index, &h.cache, c_ok, CacheTier::Ephemeral, 50);
    // Строка без файла.
    publish_direct(&h.index, &h.cache, c_missing, CacheTier::Ephemeral, 50);
    fs::remove_file(h.final_path(c_missing, "mp3")).unwrap();
    // Строка в pending_delete с файлом: удаление не было доведено.
    publish_direct(&h.index, &h.cache, c_pending, CacheTier::Ephemeral, 50);
    h.index.set_status(c_pending, CacheStatus::PendingDelete).unwrap();
    // Файл без строки.
    let orphan_file = h.cache.join("objects/ff/999999.mp3");
    fs::create_dir_all(orphan_file.parent().unwrap()).unwrap();
    fs::write(&orphan_file, b"orphan").unwrap();
    // .part без активной загрузки.
    let part = h.cache.join(format!("objects/{:02x}/{}.mp3.part", c_orphan_row.0 & 0xff, c_orphan_row.0));
    fs::create_dir_all(part.parent().unwrap()).unwrap();
    fs::write(&part, b"partial").unwrap();

    let report = h.manager.reconcile().unwrap();
    assert_eq!(report.part_files_removed, 1);
    assert_eq!(report.orphan_files_removed, 2, "файл без строки и файл pending_delete");
    assert_eq!(report.rows_removed, 2, "строка без файла и pending_delete");

    assert!(!orphan_file.exists());
    assert!(!part.exists());
    assert!(!h.final_path(c_pending, "mp3").exists());
    assert!(h.index.get(c_pending).unwrap().is_none());
    assert!(h.index.get(c_missing).unwrap().is_none());
    assert!(h.manager.path_for(c_ok).is_some(), "нормальная запись сохраняется");

    // Повторная сверка ничего не меняет.
    assert_eq!(h.manager.reconcile().unwrap(), crate::ReconcileReport::default());
}

#[test]
fn reconcile_removes_size_mismatch() {
    let (h, cands) = Harness::new(Arc::new(FakeFetcher::new(Vec::new())), Arc::new(AcceptVerifier), 1, |_| {}, None);
    let c = cands[0].1;
    publish_direct(&h.index, &h.cache, c, CacheTier::Ephemeral, 50);
    fs::write(h.final_path(c, "mp3"), vec![1u8; 10]).unwrap(); // файл обрезан

    let report = h.manager.reconcile().unwrap();
    assert_eq!(report.orphan_files_removed, 1);
    assert_eq!(report.rows_removed, 1);
    assert!(h.index.get(c).unwrap().is_none());
}

#[test]
fn reconcile_keeps_file_of_active_download() {
    // Повторная заявка поверх кешированного файла: пока она идёт, сверка не должна удалять файл кандидата.
    let (gate_tx, gate_rx) = channel::<bool>();
    let fetcher = Arc::new(GatedFetcher::new(wav_bytes(3000), 4096, gate_rx));
    let (h, cands) = Harness::new(fetcher, Arc::new(AcceptVerifier), 1, |_| {}, None);
    let (rec, cand) = cands[0];

    let id = h.manager.enqueue(request(rec, cand)).unwrap();
    wait_phase(&h.events, id, TransferPhase::Downloading);
    publish_direct(&h.index, &h.cache, cand, CacheTier::Ephemeral, 50);

    h.manager.reconcile().unwrap();
    assert!(h.final_path(cand, "mp3").exists(), "файл идущей загрузки не удаляется");
    assert!(h.index.get(cand).unwrap().is_some(), "строка кеша сохраняется");
    drop(gate_tx); // обрываем загрузку, чтобы её поток завершился
}

#[test]
fn ready_records_are_bounded_by_history() {
    // Много уже кешированных треков: записи `ready` не копятся в памяти бесконечно (история — 64).
    let (h, cands) = Harness::new(Arc::new(FakeFetcher::new(Vec::new())), Arc::new(AcceptVerifier), 80, |_| {}, None);
    for (rec, cand) in cands.iter().copied() {
        publish_direct(&h.index, &h.cache, cand, CacheTier::Ephemeral, 50);
        h.manager.enqueue(request(rec, cand)).unwrap();
    }
    assert!(h.manager.snapshot().len() <= 64, "записей {}", h.manager.snapshot().len());
    // Вытесненная из истории готовая запись не ломает повторную заявку: файл всё равно считается готовым.
    let (rec, cand) = cands[0];
    let again = h.manager.enqueue(request(rec, cand)).unwrap();
    assert_eq!(h.manager.snapshot().iter().find(|i| i.transfer_id == again).unwrap().phase, TransferPhase::Ready);
}

#[test]
fn snapshot_reports_queued_and_active_transfers() {
    let fetcher = Arc::new(FakeFetcher::new(junk_bytes(128 * 1024)).slow(4096, Duration::from_millis(2)));
    let (h, cands) = Harness::new(fetcher, Arc::new(AcceptVerifier), 2, |c| c.max_parallel = 1, None);
    let a = h.manager.enqueue(request(cands[0].0, cands[0].1)).unwrap();
    let b = h.manager.enqueue(request(cands[1].0, cands[1].1)).unwrap();
    let snap = h.manager.snapshot();
    assert_eq!(snap.len(), 2);
    assert_eq!(snap[0].transfer_id, a);
    assert_eq!(snap[1].transfer_id, b);
    assert_eq!(snap[1].phase, TransferPhase::Queued);
    assert_eq!(snap[1].candidate_id, cands[1].1);
    assert_eq!(snap[1].recording_id, cands[1].0);
    wait_phase(&h.events, b, TransferPhase::Ready);
}

// ---------------------------------------------------------------------------
// Растущий файл (live)
// ---------------------------------------------------------------------------

#[test]
fn live_file_grows_while_downloading_then_completes() {
    let body = junk_bytes(16 * 1024);
    let (gate_tx, gate_rx) = channel::<bool>();
    let fetcher = Arc::new(GatedFetcher::new(body.clone(), 4096, gate_rx));
    let (h, cands) = Harness::new(fetcher, Arc::new(AcceptVerifier), 1, |_| {}, None);
    let (rec, cand) = cands[0];

    let id = h.manager.enqueue(request(rec, cand)).unwrap();
    wait_until("live появился", || h.manager.live(id).is_some());
    let (path, live) = h.manager.live(id).unwrap();
    assert_eq!(path, h.part_path(cand, "mp3"));
    assert!(path.exists());
    assert_eq!(live.snapshot().written, 0);
    assert!(!live.snapshot().done);

    for k in 1..=4u64 {
        gate_tx.send(true).unwrap();
        wait_until("written растёт", || live.snapshot().written == k * 4096);
        // После последнего куска загрузка может уже уйти в проверку и публикацию:
        // .part переименован, live не отдаётся.
        if k < 4 {
            assert_eq!(fs::metadata(&path).unwrap().len(), k * 4096, "байты видны на диске сразу");
            assert!(h.manager.live(id).is_some(), "во время загрузки live доступен");
        }
    }

    wait_phase(&h.events, id, TransferPhase::Ready);
    let snap = live.snapshot();
    assert!(snap.done, "после Ready растущий файл завершён");
    assert!(!snap.failed);
    assert_eq!(snap.written, body.len() as u64);
    assert_eq!(snap.total, Some(body.len() as u64));
    assert!(h.manager.live(id).is_none(), "после публикации live больше не отдаётся");
    assert!(h.manager.path_for(cand).is_some());
}

#[test]
fn live_file_fails_on_io_error_mid_body() {
    let body = junk_bytes(16 * 1024);
    let (gate_tx, gate_rx) = channel::<bool>();
    let fetcher = Arc::new(GatedFetcher::new(body, 4096, gate_rx));
    let (h, cands) = Harness::new(fetcher, Arc::new(AcceptVerifier), 1, |_| {}, None);
    let (rec, cand) = cands[0];

    let id = h.manager.enqueue(request(rec, cand)).unwrap();
    wait_until("live появился", || h.manager.live(id).is_some());
    let (_, live) = h.manager.live(id).unwrap();

    gate_tx.send(true).unwrap();
    wait_until("written растёт", || live.snapshot().written == 4096);
    gate_tx.send(false).unwrap();

    let item = wait_phase(&h.events, id, TransferPhase::Failed);
    assert_eq!(item.reason_code, ReasonCode::NetworkError);
    let snap = live.snapshot();
    assert!(snap.failed, "обрыв сообщён читателям");
    assert!(!snap.done);
    assert!(h.manager.live(id).is_none());
}

#[test]
fn live_file_fails_on_cancel_during_download() {
    let body = junk_bytes(16 * 1024);
    let (gate_tx, gate_rx) = channel::<bool>();
    let fetcher = Arc::new(GatedFetcher::new(body, 4096, gate_rx));
    let (h, cands) = Harness::new(fetcher, Arc::new(AcceptVerifier), 1, |_| {}, None);
    let (rec, cand) = cands[0];

    let id = h.manager.enqueue(request(rec, cand)).unwrap();
    wait_until("live появился", || h.manager.live(id).is_some());
    let (_, live) = h.manager.live(id).unwrap();

    gate_tx.send(true).unwrap();
    wait_until("written растёт", || live.snapshot().written == 4096);
    h.manager.cancel(id).unwrap();
    // Поток ждёт следующего куска: даём ему один, после него он увидит отмену.
    gate_tx.send(true).unwrap();

    wait_phase(&h.events, id, TransferPhase::Cancelled);
    let snap = live.snapshot();
    assert!(snap.failed, "отмена сообщена читателям");
    assert!(!snap.done);
    assert!(h.manager.live(id).is_none());
    assert!(!h.part_path(cand, "mp3").exists());
}
