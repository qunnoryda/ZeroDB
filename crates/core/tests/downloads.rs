//! Удалённые записи в ядре: ожидание загрузки, кеш, отмена, закрепление, лимит и рассылка загрузок.
//! Фейки: резолвер без сети, источник байтов из памяти (WAV, который проверяет настоящий `AudioVerifier`),
//! плеер, который запоминает открытые файлы. Метаданные отключены настройкой `metadata.online = 0`.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use core_model::*;
use metadata::deezer::DzTrack;
use metadata::genius::GeniusSong;
use metadata::itunes::ItTrack;
use metadata::musicbrainz::MbRecording;
use phono_core::enrich::{LyricsQuery, LyricsSummary, MetadataSource};
use phono_core::{
    CoreConfig, CoreHandle, DownloadDeps, FetchSpec, PlayerPort, SpecResolver, spawn_with_downloads,
};
use storage::{CacheTier, Db};
use transfer::{AudioVerifier, DiskSpace, DownloadRequest, FetchError, Fetcher, OpenedStream};

// ---------------------------------------------------------------------------
// Фейки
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
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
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

struct FakeResolver {
    calls: Arc<AtomicUsize>,
}

impl SpecResolver for FakeResolver {
    fn resolve(&self, candidate: CandidateId, _for_download: bool) -> anyhow::Result<FetchSpec> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(FetchSpec {
            source: DownloadRequest {
                url: format!("fake://track/{}", candidate.0),
                headers: Vec::new(),
                range_start: 0,
                layout: Default::default(),
            },
            ext: "wav".into(),
            expected_bytes: None,
        })
    }
}

/// Отдаёт `body` кусками; при `fail` каждый запрос получает HTTP 404.
struct FakeFetcher {
    body: Arc<Vec<u8>>,
    chunk: usize,
    delay: Duration,
    opens: Arc<AtomicUsize>,
    fail: bool,
}

struct FakeReader {
    data: Arc<Vec<u8>>,
    pos: usize,
    chunk: usize,
    delay: Duration,
}

impl Read for FakeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.data.len() {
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

impl Fetcher for FakeFetcher {
    fn open(&self, _req: &DownloadRequest) -> Result<OpenedStream, FetchError> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            return Err(FetchError::Http(404));
        }
        Ok(OpenedStream {
            total_len: Some(self.body.len() as u64),
            accepts_range: false,
            start_offset: 0,
            reader: Box::new(FakeReader {
                data: Arc::clone(&self.body),
                pos: 0,
                chunk: self.chunk,
                delay: self.delay,
            }),
        })
    }
}

struct RoomyDisk;

impl DiskSpace for RoomyDisk {
    fn available_bytes(&self, _dir: &Path) -> io::Result<u64> {
        Ok(u64::MAX)
    }
}

/// Снимки `(записано, готово)` при открытии растущего файла.
type LiveOpens = Arc<Mutex<Vec<(u64, bool)>>>;

#[derive(Default)]
struct FakePlayer {
    opened: Arc<Mutex<Vec<PathBuf>>>,
    seq: u64,
    /// Умеет играть ещё скачиваемый файл; снимок `(записано, готово)` в момент открытия.
    live: Option<LiveOpens>,
}

impl PlayerPort for FakePlayer {
    fn supports_live(&self) -> bool {
        self.live.is_some()
    }
    fn open_live(&mut self, path: &Path, feed: Arc<core_model::live::LiveFile>) -> anyhow::Result<u64> {
        let snap = feed.snapshot();
        self.live.as_ref().expect("live").lock().unwrap().push((snap.written, snap.done));
        self.open(path)
    }
    fn open(&mut self, path: &Path) -> anyhow::Result<u64> {
        self.opened.lock().unwrap().push(path.to_path_buf());
        self.seq += 1;
        Ok(self.seq)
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
    fn seek(&mut self, _position_ms: u64) -> anyhow::Result<()> {
        Ok(())
    }
    fn set_volume(&mut self, _volume: f32) {}
    fn set_muted(&mut self, _muted: bool) {}
}

/// Метаданные не нужны: сеть отключена настройкой, а все методы отвечают пусто.
struct SilentMeta;

impl MetadataSource for SilentMeta {
    fn lyrics(&self, _: &LyricsQuery) -> anyhow::Result<Option<LyricsSummary>> {
        Ok(None)
    }
    fn mb_search(&self, _: &str, _: &str, _: Option<u64>) -> anyhow::Result<Vec<MbRecording>> {
        Ok(Vec::new())
    }
    fn caa_front(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(None)
    }
    fn dz_by_isrc(&self, _: &str) -> anyhow::Result<Option<DzTrack>> {
        Ok(None)
    }
    fn dz_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<DzTrack>> {
        Ok(Vec::new())
    }
    fn itunes_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<ItTrack>> {
        Ok(Vec::new())
    }
    fn genius_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<GeniusSong>> {
        Ok(Vec::new())
    }
    fn genius_lyrics(&self, _: &str) -> anyhow::Result<Option<String>> {
        Ok(None)
    }
    fn download(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(None)
    }
}

// ---------------------------------------------------------------------------
// Харнес
// ---------------------------------------------------------------------------

struct Options {
    body: Vec<u8>,
    chunk: usize,
    delay: Duration,
    fail: bool,
    live: bool,
}

impl Options {
    fn serving(body: Vec<u8>) -> Self {
        Self {
            body,
            chunk: 4096,
            delay: Duration::ZERO,
            fail: false,
            live: false,
        }
    }
}

struct Harness {
    core: CoreHandle,
    join: Option<JoinHandle<()>>,
    log: Arc<Mutex<Vec<CoreEvent>>>,
    opened: Arc<Mutex<Vec<PathBuf>>>,
    live_opens: LiveOpens,
    fetch_opens: Arc<AtomicUsize>,
    resolve_calls: Arc<AtomicUsize>,
    cache_dir: PathBuf,
    db_path: PathBuf,
    _dir: tempfile::TempDir,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.core.send(UiCommand::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn start(opts: Options) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let db_path = data.join("library.db");
    Db::open(&db_path)
        .unwrap()
        .set_setting("metadata.online", "0")
        .unwrap();

    let log = Arc::new(Mutex::new(Vec::new()));
    let opened = Arc::new(Mutex::new(Vec::new()));
    let fetch_opens = Arc::new(AtomicUsize::new(0));
    let resolve_calls = Arc::new(AtomicUsize::new(0));
    let deps = DownloadDeps {
        fetcher: Arc::new(FakeFetcher {
            body: Arc::new(opts.body),
            chunk: opts.chunk,
            delay: opts.delay,
            opens: Arc::clone(&fetch_opens),
            fail: opts.fail,
        }),
        verifier: Arc::new(AudioVerifier),
        disk: Arc::new(RoomyDisk),
        resolver: Some(Arc::new(FakeResolver {
            calls: Arc::clone(&resolve_calls),
        })),
    };
    let sink_log = Arc::clone(&log);
    let live_opens = Arc::new(Mutex::new(Vec::new()));
    let player = FakePlayer {
        opened: Arc::clone(&opened),
        seq: 0,
        live: opts.live.then(|| Arc::clone(&live_opens)),
    };
    let config = CoreConfig {
        db_path: db_path.clone(),
        covers_dir: data.join("covers"),
    };
    let (core, join) = spawn_with_downloads(
        config,
        Box::new(player),
        Box::new(move |e| sink_log.lock().unwrap().push(e)),
        Box::new(SilentMeta),
        deps,
    )
    .unwrap();
    let cache_dir = data.join("cache").join("audio");
    let harness = Harness {
        core,
        join: Some(join),
        log,
        opened,
        live_opens,
        fetch_opens,
        resolve_calls,
        cache_dir,
        db_path,
        _dir: dir,
    };
    wait_until(|| {
        let evs = harness.log.lock().unwrap();
        evs.iter()
            .any(|e| matches!(e, CoreEvent::FullSnapshot { .. }))
            .then_some(())
    });
    harness
}

/// Ждёт, пока `f` вернёт значение. Таймаут — паника, чтобы тест не висел.
fn wait_until<T>(mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "таймаут ожидания");
        thread::sleep(Duration::from_millis(5));
    }
}

fn insert_remote(db_path: &Path, title: &str, external_id: &str) -> (RecordingId, CandidateId) {
    Db::open(db_path)
        .unwrap()
        .insert_remote_candidate(title, "Remote Artist", Some(1000), "fake", external_id)
        .unwrap()
}

/// Фаза загрузки кандидата: есть ли событие `TransfersUpdated` с этой фазой.
fn transfer_seen(
    h: &Harness,
    transfer: Option<TransferId>,
    candidate: CandidateId,
    phase: TransferPhase,
) -> bool {
    h.log.lock().unwrap().iter().any(|e| match e {
        CoreEvent::TransfersUpdated { items, .. } => items.iter().any(|i| {
            i.candidate_id == candidate
                && i.phase == phase
                && transfer.is_none_or(|t| t == i.transfer_id)
        }),
        _ => false,
    })
}

fn wait_transfer(h: &Harness, candidate: CandidateId, phase: TransferPhase) {
    wait_until(|| transfer_seen(h, None, candidate, phase).then_some(()));
}

fn pending_transfer(h: &Harness) -> Option<TransferId> {
    h.log
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find_map(|e| match e {
            CoreEvent::PlaybackUpdated(p) => Some(p.pending_transfer_id),
            _ => None,
        })
        .flatten()
}

fn cache_stats(h: &Harness) -> Option<(u64, u64, u64)> {
    h.log.lock().unwrap().iter().rev().find_map(|e| match e {
        CoreEvent::CacheStats {
            ephemeral_bytes,
            pinned_bytes,
            limit_bytes,
        } => Some((*ephemeral_bytes, *pinned_bytes, *limit_bytes)),
        _ => None,
    })
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.extend(files_under(&path));
            } else {
                out.push(path);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Сценарии
// ---------------------------------------------------------------------------

#[test]
fn remote_play_waits_for_download_then_opens_cached_file() {
    let h = start(Options::serving(wav_bytes(1000)));
    let (rid, cid) = insert_remote(&h.db_path, "Remote track", "ext-1");
    h.core.send(UiCommand::PlayRecording {
        recording_id: rid,
        candidate_id: Some(cid),
        enqueue_mode: EnqueueMode::PlayNow,
    });

    // Пока файл грузится, плеер ничего не открыл, а статус — «готовится» с ожидающей загрузкой.
    let tid = wait_until(|| {
        let evs = h.log.lock().unwrap();
        evs.iter().rev().find_map(|e| match e {
            CoreEvent::PlaybackUpdated(p)
                if p.status == PlaybackStatus::PreparingPending
                    && p.pending_candidate_id == Some(cid) =>
            {
                p.pending_transfer_id
            }
            _ => None,
        })
    });
    wait_until(|| transfer_seen(&h, Some(tid), cid, TransferPhase::Ready).then_some(()));
    let opened = wait_until(|| {
        let v = h.opened.lock().unwrap();
        (!v.is_empty()).then(|| v.clone())
    });
    assert_eq!(opened.len(), 1);
    let path = &opened[0];
    assert!(path.starts_with(&h.cache_dir), "путь вне кеша: {path:?}");
    assert_eq!(
        path.file_name().unwrap().to_string_lossy(),
        format!("{}.wav", cid.0)
    );
    assert!(path.is_file());
    assert_eq!(h.fetch_opens.load(Ordering::SeqCst), 1);
    wait_until(|| cache_stats(&h).filter(|(eph, _, _)| *eph > 0));
}

#[test]
fn remote_play_starts_before_download_finishes() {
    // 30 с WAV 8 кГц ≈ 480 КБ, кусками по 16 КБ с паузой: загрузка идёт ~0,6 с.
    let mut opts = Options::serving(wav_bytes(30_000));
    opts.chunk = 16 * 1024;
    opts.delay = Duration::from_millis(20);
    opts.live = true;
    let h = start(opts);
    let (rid, cid) = insert_remote(&h.db_path, "Live track", "ext-live");
    h.core.send(UiCommand::PlayRecording {
        recording_id: rid,
        candidate_id: Some(cid),
        enqueue_mode: EnqueueMode::PlayNow,
    });

    let opened = wait_until(|| {
        let v = h.opened.lock().unwrap();
        (!v.is_empty()).then(|| v.clone())
    });
    let name = opened[0].file_name().unwrap().to_string_lossy().into_owned();
    assert_eq!(name, format!("{}.wav.part", cid.0), "играет ещё скачиваемый файл");
    let (written, done) = h.live_opens.lock().unwrap()[0];
    assert!(written >= phono_core::LIVE_START_BYTES, "начали слишком рано: {written}");
    assert!(!done, "файл должен был ещё качаться");

    // Перемотка дальше скачанной части отклоняется сообщением.
    h.core.send(UiCommand::Seek { position_ms: 29_000 });
    wait_until(|| {
        let evs = h.log.lock().unwrap();
        evs.iter().any(|e| matches!(e, CoreEvent::Error { message } if message.contains("ещё загружается"))).then_some(())
    });

    // Загрузка доходит до конца, а плеер не переоткрывает готовый файл.
    wait_transfer(&h, cid, TransferPhase::Ready);
    thread::sleep(Duration::from_millis(200));
    assert_eq!(h.opened.lock().unwrap().len(), 1);
    assert_eq!(h.fetch_opens.load(Ordering::SeqCst), 1);
}

#[test]
fn cached_candidate_plays_without_redownload() {
    let h = start(Options::serving(wav_bytes(500)));
    let (rid, cid) = insert_remote(&h.db_path, "Cached track", "ext-2");
    h.core.send(UiCommand::StartCandidateDownload {
        candidate_id: cid,
        pin_offline: false,
    });
    wait_transfer(&h, cid, TransferPhase::Ready);

    h.core.send(UiCommand::PlayRecording {
        recording_id: rid,
        candidate_id: Some(cid),
        enqueue_mode: EnqueueMode::PlayNow,
    });
    wait_until(|| (!h.opened.lock().unwrap().is_empty()).then_some(()));
    assert_eq!(
        h.fetch_opens.load(Ordering::SeqCst),
        1,
        "повторная загрузка не нужна"
    );
    let saw_pending =
        h.log.lock().unwrap().iter().any(
            |e| matches!(e, CoreEvent::PlaybackUpdated(p) if p.pending_candidate_id == Some(cid)),
        );
    assert!(!saw_pending, "готовый файл не должен переводить в ожидание");
}

#[test]
fn cancel_pending_play_restores_previous_status() {
    let h = start(Options {
        body: wav_bytes(10_000),
        chunk: 1024,
        delay: Duration::from_millis(5),
        fail: false,
        live: false,
    });
    let (rid, cid) = insert_remote(&h.db_path, "Slow track", "ext-3");
    h.core.send(UiCommand::PlayRecording {
        recording_id: rid,
        candidate_id: Some(cid),
        enqueue_mode: EnqueueMode::PlayNow,
    });
    let tid = wait_until(|| pending_transfer(&h));

    h.core.send(UiCommand::CancelTransfer { transfer_id: tid });
    wait_until(|| transfer_seen(&h, Some(tid), cid, TransferPhase::Cancelled).then_some(()));
    wait_until(|| {
        let evs = h.log.lock().unwrap();
        evs.iter()
            .rev()
            .find_map(|e| match e {
                CoreEvent::PlaybackUpdated(p) => {
                    Some(p.status == PlaybackStatus::Stopped && p.pending_transfer_id.is_none())
                }
                _ => None,
            })
            .filter(|ok| *ok)
    });
    assert!(h.opened.lock().unwrap().is_empty());
    let leftovers: Vec<_> = files_under(&h.cache_dir)
        .into_iter()
        .filter(|p| p.to_string_lossy().ends_with(".part"))
        .collect();
    assert!(leftovers.is_empty(), "остался .part: {leftovers:?}");
}

#[test]
fn pinned_candidate_survives_clear_ephemeral_cache() {
    let h = start(Options::serving(wav_bytes(300)));
    let (_, a) = insert_remote(&h.db_path, "Pinned", "ext-a");
    let (_, b) = insert_remote(&h.db_path, "Ephemeral", "ext-b");

    h.core
        .send(UiCommand::PinCandidateOffline { candidate_id: a });
    wait_transfer(&h, a, TransferPhase::Ready);
    h.core.send(UiCommand::StartCandidateDownload {
        candidate_id: b,
        pin_offline: false,
    });
    wait_transfer(&h, b, TransferPhase::Ready);

    h.core.send(UiCommand::ClearEphemeralAudioCache);
    wait_until(|| cache_stats(&h).filter(|(eph, _, _)| *eph == 0).map(|_| ()));

    let db = Db::open(&h.db_path).unwrap();
    let kept = db
        .cached_asset_get(a)
        .unwrap()
        .expect("закреплённый файл потерян");
    assert_eq!(kept.tier, CacheTier::Pinned);
    assert!(h.cache_dir.join(&kept.rel_path).is_file());
    assert!(
        db.cached_asset_get(b).unwrap().is_none(),
        "эфемерный файл должен быть удалён"
    );
    let (_, pinned_bytes, _) = cache_stats(&h).unwrap();
    assert_eq!(pinned_bytes, kept.byte_size);
}

#[test]
fn lowering_cache_limit_evicts_least_recently_used() {
    let body = wav_bytes(300);
    let size = body.len() as u64;
    let h = start(Options::serving(body));
    let (_, a) = insert_remote(&h.db_path, "Older", "ext-old");
    let (_, b) = insert_remote(&h.db_path, "Newer", "ext-new");

    h.core.send(UiCommand::StartCandidateDownload {
        candidate_id: a,
        pin_offline: false,
    });
    wait_transfer(&h, a, TransferPhase::Ready);
    h.core.send(UiCommand::StartCandidateDownload {
        candidate_id: b,
        pin_offline: false,
    });
    wait_transfer(&h, b, TransferPhase::Ready);

    h.core
        .send(UiCommand::SetAudioCacheLimitBytes { limit_bytes: size });
    wait_until(|| {
        cache_stats(&h)
            .filter(|(eph, _, limit)| *eph == size && *limit == size)
            .map(|_| ())
    });

    let db = Db::open(&h.db_path).unwrap();
    assert!(
        db.cached_asset_get(a).unwrap().is_none(),
        "самый давний файл должен быть вытеснен"
    );
    assert!(
        db.cached_asset_get(b).unwrap().is_some(),
        "свежий файл должен остаться"
    );
    assert!(
        files_under(&h.cache_dir)
            .iter()
            .all(|p| !p.ends_with(format!("{}.wav", a.0)))
    );
}

#[test]
fn transfer_updates_are_throttled_to_four_per_second() {
    // ~1 МиБ по 4 КиБ с задержкой: прогресс идёт заметно дольше интервала рассылки.
    let h = start(Options {
        body: wav_bytes(65_000),
        chunk: 4096,
        delay: Duration::from_millis(2),
        fail: false,
        live: false,
    });
    let (_, cid) = insert_remote(&h.db_path, "Big", "ext-big");
    let started = Instant::now();
    h.core.send(UiCommand::StartCandidateDownload {
        candidate_id: cid,
        pin_offline: false,
    });
    wait_transfer(&h, cid, TransferPhase::Ready);
    let elapsed = started.elapsed().as_secs_f64();

    let updates = h
        .log
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, CoreEvent::TransfersUpdated { items, .. } if items.iter().any(|i| i.candidate_id == cid)))
        .count();
    // Не чаще 4 раз в секунду, плюс финальные фазы (очередь и готово) сразу.
    let allowed = (elapsed * 4.0).ceil() as usize + 3;
    assert!(
        updates <= allowed,
        "рассылок {updates} за {elapsed:.2} с, допустимо {allowed}"
    );
    assert!(updates >= 2, "нет промежуточного прогресса: {updates}");
}

#[test]
fn failed_download_puts_playback_in_error() {
    let h = start(Options {
        body: wav_bytes(300),
        chunk: 4096,
        delay: Duration::ZERO,
        fail: true,
        live: false,
    });
    let (rid, cid) = insert_remote(&h.db_path, "Missing", "ext-fail");
    h.core.send(UiCommand::PlayRecording {
        recording_id: rid,
        candidate_id: Some(cid),
        enqueue_mode: EnqueueMode::PlayNow,
    });

    wait_transfer(&h, cid, TransferPhase::Failed);
    wait_until(|| {
        let evs = h.log.lock().unwrap();
        evs.iter()
            .rev()
            .find_map(|e| match e {
                CoreEvent::PlaybackUpdated(p) => {
                    Some(p.status == PlaybackStatus::Error && p.pending_transfer_id.is_none())
                }
                _ => None,
            })
            .filter(|ok| *ok)
    });
    assert!(h.opened.lock().unwrap().is_empty());
    assert!(
        h.log
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, CoreEvent::Error { .. }))
    );
    assert!(h.resolve_calls.load(Ordering::SeqCst) >= 1);
}

/// «Скачать всё»: прогресс доходит до конца, скачанные кандидаты перечислены, файлы закреплены,
/// а в открытом плейлисте строки отмечены как скачанные.
#[test]
fn download_all_reports_progress_and_marks_rows() {
    let h = start(Options::serving(wav_bytes(300)));
    let (ra, a) = insert_remote(&h.db_path, "One", "ext-a");
    let (rb, b) = insert_remote(&h.db_path, "Two", "ext-b");
    h.core.send(UiCommand::Playlist(PlaylistCommand::Create {
        name: "Сеть".into(),
        recordings: vec![(ra, Some(a)), (rb, Some(b))],
    }));
    let pid = wait_until(|| {
        h.log.lock().unwrap().iter().find_map(|e| match e {
            CoreEvent::Playlist(PlaylistEvent::Created { playlist_id }) => Some(*playlist_id),
            _ => None,
        })
    });
    h.core.send(UiCommand::Playlist(PlaylistCommand::DownloadAll { playlist_id: pid }));
    let downloaded = wait_until(|| {
        let log = h.log.lock().unwrap();
        let mut got = Vec::new();
        let mut finished = false;
        for e in log.iter() {
            if let CoreEvent::Playlist(PlaylistEvent::DownloadProgress { downloaded, running, done, total, failed, .. }) = e {
                got.extend(downloaded.iter().copied());
                if !running && done == total && *total == 2 {
                    assert_eq!(*failed, 0);
                    finished = true;
                }
            }
        }
        finished.then_some(got)
    });
    assert!(downloaded.contains(&a) && downloaded.contains(&b), "{downloaded:?}");
    let db = Db::open(&h.db_path).unwrap();
    assert_eq!(db.cached_asset_get(a).unwrap().unwrap().tier, CacheTier::Pinned);

    h.core.send(UiCommand::Playlist(PlaylistCommand::Open { playlist_id: pid }));
    let badges = wait_until(|| {
        h.log.lock().unwrap().iter().rev().find_map(|e| match e {
            CoreEvent::Playlist(PlaylistEvent::Detail { items, .. }) => {
                Some(items.iter().map(|t| t.badge).collect::<Vec<_>>())
            }
            _ => None,
        })
    });
    assert_eq!(badges, [AvailabilityBadge::CachedReady, AvailabilityBadge::CachedReady]);
}

/// Отмена «Скачать всё» прерывает только свои загрузки: трек, который скачивали отдельно, остаётся.
#[test]
fn cancelling_download_all_keeps_separately_requested_track() {
    let h = start(Options { delay: Duration::from_millis(60), chunk: 4096, ..Options::serving(wav_bytes(2000)) });
    let (ra, a) = insert_remote(&h.db_path, "One", "ext-a");
    let (rb, b) = insert_remote(&h.db_path, "Two", "ext-b");
    h.core.send(UiCommand::Playlist(PlaylistCommand::Create {
        name: "Сеть".into(),
        recordings: vec![(ra, Some(a)), (rb, Some(b))],
    }));
    let pid = wait_until(|| {
        h.log.lock().unwrap().iter().find_map(|e| match e {
            CoreEvent::Playlist(PlaylistEvent::Created { playlist_id }) => Some(*playlist_id),
            _ => None,
        })
    });
    h.core.send(UiCommand::StartCandidateDownload { candidate_id: a, pin_offline: false });
    wait_transfer(&h, a, TransferPhase::Downloading);
    h.core.send(UiCommand::Playlist(PlaylistCommand::DownloadAll { playlist_id: pid }));
    wait_transfer(&h, b, TransferPhase::Downloading);
    h.core.send(UiCommand::Playlist(PlaylistCommand::DownloadAll { playlist_id: pid }));
    wait_transfer(&h, b, TransferPhase::Cancelled);
    wait_transfer(&h, a, TransferPhase::Ready);
}
