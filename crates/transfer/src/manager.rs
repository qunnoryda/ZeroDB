//! Менеджер загрузок и аудиокеша.
//!
//! Конвейер: `queued` → `downloading` (`.part`, докачка через Range) → `verifying` (blake3 + проверка)
//! → `rename` в объектное хранилище → `COMMIT` строки кеша → `ready`. Ошибка → `failed` с кодом причины,
//! отмена → `cancelled` и удалённый `.part`.
//!
//! Потоки: до `max_parallel` рабочих потоков, по одному на загрузку; асинхронного рантайма нет.
//! Состояние под одним мьютексом. Порядок блокировок: состояние менеджера → индекс (БД).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use core_model::live::{LIVE_START_BYTES, LiveFile};
use core_model::{CandidateId, NextAction, ReasonCode, RecordingId, TransferId, TransferPhase, TransferProgressItem};
use storage::{CacheStatus, CacheTier, NewCachedAsset};

use crate::disk::{DiskSpace, SystemDiskSpace};
use crate::fetch::{DownloadRequest, FetchError, Fetcher};
use crate::index::CacheIndex;
use crate::verify::{VerifyError, VerifyInfo, Verifier};

/// Лимит параллельных загрузок.
pub const DEFAULT_MAX_PARALLEL: usize = 2;
/// Квота эфемерного кеша по умолчанию.
pub const DEFAULT_EPHEMERAL_LIMIT_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Свободного места должно оставаться не меньше этого, иначе новые загрузки не начинаются.
pub const DEFAULT_MIN_FREE_BYTES: u64 = 512 * 1024 * 1024;

/// Минимальный интервал между событиями прогресса одной загрузки.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
const CHUNK_BYTES: usize = 64 * 1024;
/// Сколько завершённых загрузок (готово/ошибка/отмена) хранится для снимка.
const TERMINAL_HISTORY: usize = 64;

/// Настройки менеджера.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferConfig {
    /// Папка аудиокеша (`<data>/cache/audio`). Внутри — `objects/<shard>/<candidate>.<ext>`.
    pub cache_dir: PathBuf,
    pub max_parallel: usize,
    /// Лимит эфемерного кеша. 0 — не хранить: готовые неприкреплённые файлы вытесняются при `evict_if_needed`.
    pub ephemeral_limit_bytes: u64,
    pub min_free_bytes: u64,
}

impl TransferConfig {
    /// Настройки по умолчанию для папки `cache_dir`.
    pub fn new(cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            cache_dir: cache_dir.into(),
            max_parallel: DEFAULT_MAX_PARALLEL,
            ephemeral_limit_bytes: DEFAULT_EPHEMERAL_LIMIT_BYTES,
            min_free_bytes: DEFAULT_MIN_FREE_BYTES,
        }
    }
}

/// Заявка на загрузку одного кандидата.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnqueueRequest {
    pub candidate_id: CandidateId,
    pub recording_id: RecordingId,
    /// URL и заголовки. `range_start` задаёт менеджер по размеру `.part`.
    pub source: DownloadRequest,
    /// Расширение итогового файла (`mp3`, `flac`, ...). Пустое или странное заменяется на `bin`.
    pub ext: String,
    pub tier: CacheTier,
    /// Ожидаемый размер, если известен: участвует в проверке свободного места и в прогрессе.
    pub expected_bytes: Option<u64>,
}

/// События для ядра. Прогресс приходит батчами; финальные фазы — сразу после очистки.
#[derive(Debug, Clone)]
pub enum TransferEvent {
    Updated(Vec<TransferProgressItem>),
    /// Файл кандидата удалён вытеснением. Ядро должно сбросить кеш-состояние.
    CacheRemoved(CandidateId),
}

#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    #[error("загрузка не найдена: {0:?}")]
    NotFound(TransferId),
    #[error("кандидат не в кеше: {0:?}")]
    NotCached(CandidateId),
    #[error("индекс кеша: {0}")]
    Store(#[from] storage::StorageError),
    #[error("ввод-вывод: {0}")]
    Io(#[from] io::Error),
}

/// Итог вытеснения.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EvictionReport {
    pub removed: Vec<CandidateId>,
    /// Файлы, которые не удалось удалить (например, открыты); строки возвращены в `ready`.
    pub skipped: Vec<CandidateId>,
    pub freed_bytes: u64,
}

/// Итог сверки при старте.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    pub part_files_removed: u32,
    pub orphan_files_removed: u32,
    pub rows_removed: u32,
}

/// Менеджер загрузок и кеша. Клонировать нельзя: создаётся один на приложение.
pub struct TransferManager {
    inner: Arc<Inner>,
}

struct Inner {
    cfg: TransferConfig,
    /// Текущий лимит эфемерного кеша (меняется во время работы через `set_ephemeral_limit_bytes`).
    ephemeral_limit: AtomicU64,
    fetcher: Arc<dyn Fetcher>,
    verifier: Arc<dyn Verifier>,
    store: Arc<dyn CacheIndex>,
    disk: Arc<dyn DiskSpace>,
    events: Sender<TransferEvent>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    last_id: u64,
    /// Ключ — `TransferId.0`.
    records: HashMap<u64, Record>,
    queue: VecDeque<u64>,
    /// Запущенные рабочие потоки.
    running: usize,
    /// Последняя загрузка по каждому кандидату (для дедупликации).
    latest: HashMap<CandidateId, u64>,
}

struct Record {
    candidate_id: CandidateId,
    recording_id: RecordingId,
    tier: CacheTier,
    phase: TransferPhase,
    received: u64,
    total: Option<u64>,
    reason: ReasonCode,
    next: NextAction,
    ext: String,
    cancel: Arc<AtomicBool>,
    /// Заявка до запуска потока; после старта пусто.
    source: Option<DownloadRequest>,
    expected_bytes: Option<u64>,
    last_emit: Option<Instant>,
    /// Растущий файл для воспроизведения во время загрузки; появляется, когда открыт `.part`.
    live: Option<Arc<LiveFile>>,
}

/// Данные, которые нужны рабочему потоку.
struct Job {
    id: u64,
    candidate_id: CandidateId,
    ext: String,
    source: DownloadRequest,
    expected_bytes: Option<u64>,
    cancel: Arc<AtomicBool>,
}

/// Причина остановки конвейера. `keep_part` — оставить `.part`, чтобы докачать позже.
enum Stop {
    Cancelled,
    Failed { reason: ReasonCode, next: NextAction, keep_part: bool },
}

impl Stop {
    fn fail(reason: ReasonCode, next: NextAction, keep_part: bool) -> Self {
        Stop::Failed { reason, next, keep_part }
    }
}

impl TransferManager {
    /// Менеджер с проверкой свободного места на реальном диске.
    pub fn new(
        cfg: TransferConfig,
        fetcher: Arc<dyn Fetcher>,
        verifier: Arc<dyn Verifier>,
        store: Arc<dyn CacheIndex>,
        events: Sender<TransferEvent>,
    ) -> Self {
        Self::with_disk_space(cfg, fetcher, verifier, store, Arc::new(SystemDiskSpace), events)
    }

    /// Менеджер с заданным источником свободного места (тесты, нестандартные диски).
    pub fn with_disk_space(
        cfg: TransferConfig,
        fetcher: Arc<dyn Fetcher>,
        verifier: Arc<dyn Verifier>,
        store: Arc<dyn CacheIndex>,
        disk: Arc<dyn DiskSpace>,
        events: Sender<TransferEvent>,
    ) -> Self {
        let cfg = TransferConfig { max_parallel: cfg.max_parallel.max(1), ..cfg };
        Self {
            inner: Arc::new(Inner {
                ephemeral_limit: AtomicU64::new(cfg.ephemeral_limit_bytes),
                cfg,
                fetcher,
                verifier,
                store,
                disk,
                events,
                state: Mutex::new(State::default()),
            }),
        }
    }

    pub fn cache_dir(&self) -> &Path {
        &self.inner.cfg.cache_dir
    }

    /// Текущий лимит эфемерного кеша в байтах.
    pub fn ephemeral_limit_bytes(&self) -> u64 {
        self.inner.ephemeral_limit.load(Ordering::SeqCst)
    }

    /// Меняет лимит эфемерного кеша. Вытеснение не запускается: его вызывает ядро (`evict_if_needed`).
    pub fn set_ephemeral_limit_bytes(&self, bytes: u64) {
        self.inner.ephemeral_limit.store(bytes, Ordering::SeqCst);
    }

    /// Суммы по кешу (эфемерный и закреплённый).
    pub fn totals(&self) -> Result<storage::CacheTotals, TransferError> {
        Ok(self.inner.store.totals()?)
    }

    /// Удаляет все эфемерные файлы, кроме `protected` и загружаемых сейчас. Закреплённые не трогает.
    pub fn evict_all_ephemeral(&self, protected: &HashSet<CandidateId>) -> Result<EvictionReport, TransferError> {
        self.evict_to(protected, 0)
    }

    /// Ставит загрузку в очередь. Если кандидат уже грузится или уже лежит в кеше, возвращает существующую
    /// загрузку (для готового файла — запись в фазе `ready`). Неудачная загрузка при повторной заявке
    /// создаёт новую и докачивает `.part`.
    pub fn enqueue(&self, req: EnqueueRequest) -> Result<TransferId, TransferError> {
        let inner = &self.inner;
        let cand = req.candidate_id;
        let mut st = inner.lock();

        if let Some(&prev) = st.latest.get(&cand) {
            let phase = st.records.get(&prev).map(|r| r.phase);
            // Загрузка с выставленной отменой уже не будет доведена: новую создаём, а не возвращаем её id.
            let cancelling = st.records.get(&prev).is_some_and(|r| r.cancel.load(Ordering::SeqCst));
            match phase {
                Some(TransferPhase::Queued | TransferPhase::Downloading | TransferPhase::Verifying) if !cancelling => {
                    return Ok(TransferId(prev));
                }
                Some(TransferPhase::Ready) if inner.is_cached_file(cand)? => {
                    if let Some(rec) = st.records.get_mut(&prev)
                        && req.tier == CacheTier::Pinned
                        && rec.tier != CacheTier::Pinned
                    {
                        inner.store.set_tier(cand, CacheTier::Pinned, now_ms())?;
                        rec.tier = CacheTier::Pinned;
                    }
                    return Ok(TransferId(prev));
                }
                _ => {}
            }
        }

        // Файл уже в кеше (например, с прошлого запуска): запись сразу в `ready`, без загрузки.
        if let Some(asset) = inner.store.get(cand)?
            && asset.status == CacheStatus::Ready
            && inner.cfg.cache_dir.join(&asset.rel_path).is_file()
        {
            if req.tier == CacheTier::Pinned && asset.tier != CacheTier::Pinned {
                inner.store.set_tier(cand, CacheTier::Pinned, now_ms())?;
            }
            let id = st.allocate_id();
            let rec = Record {
                candidate_id: cand,
                recording_id: req.recording_id,
                tier: if req.tier == CacheTier::Pinned { CacheTier::Pinned } else { asset.tier },
                phase: TransferPhase::Ready,
                received: asset.byte_size,
                total: Some(asset.byte_size),
                reason: ReasonCode::Ok,
                next: NextAction::PlayCached,
                ext: sanitize_ext(&req.ext),
                cancel: Arc::new(AtomicBool::new(false)),
                source: None,
                expected_bytes: None,
                last_emit: None,
                live: None,
            };
            let item = item_of(id, &rec);
            st.records.insert(id, rec);
            st.latest.insert(cand, id);
            inner.emit(vec![item]);
            prune_terminal(&mut st);
            return Ok(TransferId(id));
        }

        let id = st.allocate_id();
        let rec = Record {
            candidate_id: cand,
            recording_id: req.recording_id,
            tier: req.tier,
            phase: TransferPhase::Queued,
            received: 0,
            total: req.expected_bytes,
            reason: ReasonCode::Ok,
            next: NextAction::None,
            ext: sanitize_ext(&req.ext),
            cancel: Arc::new(AtomicBool::new(false)),
            source: Some(req.source),
            expected_bytes: req.expected_bytes,
            last_emit: None,
            live: None,
        };
        let item = item_of(id, &rec);
        st.records.insert(id, rec);
        st.latest.insert(cand, id);
        st.queue.push_back(id);
        inner.emit(vec![item]);
        pump(inner, &mut st);
        prune_terminal(&mut st);
        Ok(TransferId(id))
    }

    /// Отменяет загрузку. Ожидающая удаляется сразу; идущая получит `cancelled` после очистки `.part`.
    /// Для уже завершённой загрузки ничего не делает.
    pub fn cancel(&self, id: TransferId) -> Result<(), TransferError> {
        let inner = &self.inner;
        let mut st = inner.lock();
        let Some(rec) = st.records.get_mut(&id.0) else {
            return Err(TransferError::NotFound(id));
        };
        match rec.phase {
            TransferPhase::Queued => {
                rec.phase = TransferPhase::Cancelled;
                rec.source = None;
                let part = part_path_for(&inner.cfg.cache_dir, rec.candidate_id, &rec.ext);
                let item = item_of(id.0, rec);
                st.queue.retain(|q| *q != id.0);
                if let Err(e) = remove_file_ok(&part) {
                    log::warn!("не удалён .part отменённой загрузки: {e}");
                }
                inner.emit(vec![item]);
            }
            TransferPhase::Downloading | TransferPhase::Verifying => {
                rec.cancel.store(true, Ordering::SeqCst);
            }
            TransferPhase::Ready | TransferPhase::Failed | TransferPhase::Cancelled => {}
        }
        Ok(())
    }

    /// Закрепляет (`true`) или открепляет (`false`) кандидата. Файл не перемещается.
    /// Для загрузки в процессе выставляется уровень, с которым файл будет опубликован.
    pub fn pin(&self, candidate: CandidateId, pinned: bool) -> Result<(), TransferError> {
        let inner = &self.inner;
        let tier = if pinned { CacheTier::Pinned } else { CacheTier::Ephemeral };
        let mut st = inner.lock();
        let mut in_flight = false;
        for rec in st.records.values_mut() {
            if rec.candidate_id == candidate {
                rec.tier = tier;
                in_flight |= is_active(rec.phase);
            }
        }
        let updated = inner.store.set_tier(candidate, tier, now_ms())?;
        if !updated && !in_flight {
            return Err(TransferError::NotCached(candidate));
        }
        Ok(())
    }

    /// Отмечает файл как использованный сейчас (для LRU).
    pub fn touch(&self, candidate: CandidateId) -> Result<bool, TransferError> {
        Ok(self.inner.store.touch(candidate, now_ms())?)
    }

    /// Если эфемерные байты превышают лимит, удаляет самые давно использованные файлы, пока не уложится.
    /// Пропускаются закреплённые, `protected` (активный трек, очередь предзагрузки), загружаемые сейчас.
    pub fn evict_if_needed(&self, protected: &HashSet<CandidateId>) -> Result<EvictionReport, TransferError> {
        self.evict_to(protected, self.ephemeral_limit_bytes())
    }

    /// Вытесняет эфемерные файлы до `limit` байт (см. `evict_if_needed`).
    fn evict_to(&self, protected: &HashSet<CandidateId>, limit: u64) -> Result<EvictionReport, TransferError> {
        let inner = &self.inner;
        // Под блокировкой состояния: новая загрузка того же кандидата не должна успеть между «pending» и «delete».
        let st = inner.lock();
        let mut report = EvictionReport::default();
        let totals = inner.store.totals()?;
        if totals.ephemeral_bytes <= limit {
            return Ok(report);
        }
        let mut exclude = protected.clone();
        exclude.extend(active_candidates(&st));
        let mut bytes = totals.ephemeral_bytes;
        for asset in inner.store.eviction_candidates(&exclude)? {
            if bytes <= limit {
                break;
            }
            let c = asset.candidate_id;
            inner.store.set_status(c, CacheStatus::PendingDelete)?;
            let path = inner.cfg.cache_dir.join(&asset.rel_path);
            match remove_file_ok(&path) {
                Ok(()) => {
                    inner.store.delete(c)?;
                    bytes = bytes.saturating_sub(asset.byte_size);
                    report.freed_bytes += asset.byte_size;
                    report.removed.push(c);
                    inner.send(TransferEvent::CacheRemoved(c));
                }
                Err(e) => {
                    log::warn!("вытеснение пропущено, файл не удалён: {e}");
                    inner.store.set_status(c, CacheStatus::Ready)?;
                    report.skipped.push(c);
                }
            }
        }
        Ok(report)
    }

    /// Сверка с диском при старте: удаляет `.part` без загрузки, файлы без строки, строки без файла
    /// и строки в `pending_delete` (доводит двухфазное удаление до конца).
    pub fn reconcile(&self) -> Result<ReconcileReport, TransferError> {
        let inner = &self.inner;
        let st = inner.lock();
        let active = active_candidates(&st);
        let rows = inner.store.list()?;
        let rows_by_rel: HashMap<&str, &storage::CachedAsset> =
            rows.iter().map(|r| (r.rel_path.as_str(), r)).collect();
        let mut report = ReconcileReport::default();

        let mut files = Vec::new();
        collect_files(&inner.cfg.cache_dir.join("objects"), &mut files)?;
        let mut keep: HashSet<String> = HashSet::new();
        for path in files {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_owned();
            if name.ends_with(".part") {
                if candidate_from_part_name(&name).is_some_and(|c| active.contains(&c)) {
                    continue;
                }
                remove_counted(&path, &mut report.part_files_removed);
                continue;
            }
            let rel = rel_path_of(&inner.cfg.cache_dir, &path);
            // Файл кандидата, которого грузят сейчас (повторная заявка поверх готового), не трогаем:
            // он может быть рабочим файлом кеша, и его удаление оставило бы строку без файла.
            if rows_by_rel.get(rel.as_str()).is_some_and(|row| active.contains(&row.candidate_id)) {
                keep.insert(rel);
                continue;
            }
            let valid = rows_by_rel.get(rel.as_str()).is_some_and(|row| {
                row.status == CacheStatus::Ready && fs::metadata(&path).is_ok_and(|m| m.len() == row.byte_size)
            });
            if valid {
                keep.insert(rel);
            } else {
                remove_counted(&path, &mut report.orphan_files_removed);
            }
        }

        for row in &rows {
            if active.contains(&row.candidate_id) || keep.contains(&row.rel_path) {
                continue;
            }
            inner.store.delete(row.candidate_id)?;
            report.rows_removed += 1;
        }
        Ok(report)
    }

    /// Путь к готовому файлу кандидата. None, если файла нет или он не готов.
    pub fn path_for(&self, candidate: CandidateId) -> Option<PathBuf> {
        let asset = self.inner.store.get(candidate).ok().flatten()?;
        if asset.status != CacheStatus::Ready {
            return None;
        }
        let path = self.inner.cfg.cache_dir.join(&asset.rel_path);
        path.is_file().then_some(path)
    }

    /// Снимок всех загрузок (активные и недавно завершённые), по порядку создания.
    pub fn snapshot(&self) -> Vec<TransferProgressItem> {
        let st = self.inner.lock();
        let mut items: Vec<TransferProgressItem> = st.records.iter().map(|(id, r)| item_of(*id, r)).collect();
        items.sort_by_key(|i| i.transfer_id.0);
        items
    }

    /// Путь к `.part` и растущий файл загрузки, пока она в фазе `downloading`. Иначе None.
    /// Читатель должен открыть путь, пока загрузка идёт: после публикации файл переименован,
    /// но уже открытый дескриптор продолжает работать (на Windows std открывает файлы с FILE_SHARE_DELETE).
    pub fn live(&self, id: TransferId) -> Option<(PathBuf, Arc<LiveFile>)> {
        let st = self.inner.lock();
        let rec = st.records.get(&id.0)?;
        if rec.phase != TransferPhase::Downloading {
            return None;
        }
        let live = rec.live.as_ref()?;
        let part = part_path_for(&self.inner.cfg.cache_dir, rec.candidate_id, &rec.ext);
        Some((part, Arc::clone(live)))
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn send(&self, event: TransferEvent) {
        // Получатель может уже не слушать (закрыто приложение): это не ошибка менеджера.
        let _ = self.events.send(event);
    }

    fn emit(&self, items: Vec<TransferProgressItem>) {
        if !items.is_empty() {
            self.send(TransferEvent::Updated(items));
        }
    }

    /// Есть ли готовый файл кандидата на диске (строка `ready` и сам файл).
    fn is_cached_file(&self, candidate: CandidateId) -> storage::Result<bool> {
        Ok(match self.store.get(candidate)? {
            Some(asset) => asset.status == CacheStatus::Ready && self.cfg.cache_dir.join(&asset.rel_path).is_file(),
            None => false,
        })
    }
}

impl State {
    fn allocate_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }
}

/// Запускает загрузки, пока есть свободные слоты и заявки в очереди.
fn pump(inner: &Arc<Inner>, st: &mut State) {
    // заявки, чей кандидат ещё занят отменённой загрузкой: вернутся в очередь после прохода
    let mut deferred = Vec::new();
    while st.running < inner.cfg.max_parallel {
        let Some(id) = st.queue.pop_front() else { break };
        let Some(rec) = st.records.get_mut(&id) else { continue };
        if rec.phase != TransferPhase::Queued {
            continue;
        }
        // Отменённая, но ещё не остановившаяся загрузка того же кандидата держит `.part`: ждём её конца.
        let cand = rec.candidate_id;
        let busy = st.records.iter().any(|(o, r)| {
            *o != id && r.candidate_id == cand && matches!(r.phase, TransferPhase::Downloading | TransferPhase::Verifying)
        });
        if busy {
            deferred.push(id);
            continue;
        }
        let Some(rec) = st.records.get_mut(&id) else { continue };
        let Some(source) = rec.source.take() else { continue };
        rec.phase = TransferPhase::Downloading;
        let job = Job {
            id,
            candidate_id: rec.candidate_id,
            ext: rec.ext.clone(),
            source,
            expected_bytes: rec.expected_bytes,
            cancel: Arc::clone(&rec.cancel),
        };
        let item = item_of(id, rec);
        st.running += 1;
        inner.emit(vec![item]);

        let worker_inner = Arc::clone(inner);
        let spawned = thread::Builder::new()
            .name(format!("transfer-{id}"))
            .spawn(move || run_worker(worker_inner, job));
        if let Err(e) = spawned {
            log::error!("не удалось запустить поток загрузки: {e}");
            st.running -= 1;
            if let Some(rec) = st.records.get_mut(&id) {
                rec.phase = TransferPhase::Failed;
                rec.reason = ReasonCode::NetworkError;
                rec.next = NextAction::Retry;
                let item = item_of(id, rec);
                inner.emit(vec![item]);
            }
        }
    }
    // отложенные — снова в начало очереди, в прежнем порядке; их запустит следующий pump (после finish)
    for id in deferred.into_iter().rev() {
        st.queue.push_front(id);
    }
}

fn run_worker(inner: Arc<Inner>, job: Job) {
    // Паника в декодере или проверке (битый файл) не должна оставить загрузку в «downloading» навсегда:
    // слот занят, а повторная заявка вернула бы эту же мёртвую загрузку.
    let result = match panic::catch_unwind(AssertUnwindSafe(|| run_pipeline(&inner, &job))) {
        Ok(result) => result,
        Err(_) => {
            log::error!("паника в конвейере загрузки {}", job.id);
            Err(Stop::fail(ReasonCode::CorruptedAudio, NextAction::SelectOtherCandidate, false))
        }
    };
    finish(&inner, &job, result);
}

/// Завершает загрузку: чистит `.part` по итогу, выставляет финальную фазу и запускает следующие.
fn finish(inner: &Arc<Inner>, job: &Job, result: Result<(), Stop>) {
    let part = part_path_for(&inner.cfg.cache_dir, job.candidate_id, &job.ext);
    let mut st = inner.lock();
    st.running -= 1;
    match result {
        Ok(()) => {}
        Err(Stop::Cancelled) => {
            if let Err(e) = remove_file_ok(&part) {
                log::warn!("не удалён .part после отмены: {e}");
            }
            if let Some(rec) = st.records.get_mut(&job.id) {
                rec.phase = TransferPhase::Cancelled;
                rec.reason = ReasonCode::Ok;
                rec.next = NextAction::None;
                // no-op, если загрузка уже завершена (ошибка на проверке)
                if let Some(live) = &rec.live {
                    live.fail();
                }
            }
        }
        Err(Stop::Failed { reason, next, keep_part }) => {
            if !keep_part
                && let Err(e) = remove_file_ok(&part)
            {
                log::warn!("не удалён .part после ошибки: {e}");
            }
            if let Some(rec) = st.records.get_mut(&job.id) {
                rec.phase = TransferPhase::Failed;
                rec.reason = reason;
                rec.next = next;
                // читатели растущего файла получат ошибку (no-op после finish)
                if let Some(live) = &rec.live {
                    live.fail();
                }
            }
        }
    }
    let item = st.records.get(&job.id).map(|r| item_of(job.id, r));
    inner.emit(item.into_iter().collect());
    pump(inner, &mut st);
    prune_terminal(&mut st);
}

fn run_pipeline(inner: &Arc<Inner>, job: &Job) -> Result<(), Stop> {
    let cancel = &job.cancel;
    check_cancel(cancel)?;

    let final_path = inner.cfg.cache_dir.join(rel_path(job.candidate_id, &job.ext));
    let part = part_path_for(&inner.cfg.cache_dir, job.candidate_id, &job.ext);
    if let Some(dir) = final_path.parent() {
        fs::create_dir_all(dir).map_err(local_io)?;
    }
    let existing = match fs::metadata(&part) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        Err(e) => return Err(local_io(e)),
    };

    let needed = job.expected_bytes.unwrap_or(0).saturating_sub(existing);
    let free = inner.disk.available_bytes(&inner.cfg.cache_dir).map_err(local_io)?;
    if free < inner.cfg.min_free_bytes.saturating_add(needed) {
        log::warn!("мало места на диске: свободно {free} байт");
        return Err(Stop::fail(ReasonCode::CacheLimitExceeded, NextAction::FreeCacheSpace, true));
    }

    // Загрузка.
    let mut request = job.source.clone();
    request.range_start = existing;
    let opened = inner.fetcher.open(&request).map_err(fetch_stop)?;
    let start = opened.start_offset;
    if start > existing {
        return Err(Stop::fail(ReasonCode::NetworkError, NextAction::Retry, false));
    }
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&part)
        .map_err(local_io)?;
    // Сервер проигнорировал Range и прислал объект с начала: старый хвост отбрасываем.
    file.set_len(start).map_err(local_io)?;
    file.seek(SeekFrom::Start(start)).map_err(local_io)?;
    let total = opened.total_len;
    // Создаётся после set_len: старый хвост .part уже отброшен, поэтому written = start.
    let live = LiveFile::new(start, total);
    set_live(inner, job.id, Arc::clone(&live));
    set_progress(inner, job.id, start, total);

    let mut reader = opened.reader;
    let mut buf = vec![0u8; CHUNK_BYTES];
    let mut received = start;
    // Локальная метка времени, чтобы не брать мьютекс состояния на каждые 64 КиБ.
    let mut last_emit = Instant::now();
    loop {
        check_cancel(cancel)?;
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(stream_stop(e)),
        };
        file.write_all(&buf[..n]).map_err(local_io)?;
        received += n as u64;
        // write_all пишет сразу в ОС, другой дескриптор уже видит байты; буферизации нет.
        live.advance(received);
        // рубеж начала воспроизведения сообщаем сразу: ядро ждёт именно его
        let playable = received >= LIVE_START_BYTES && received - (n as u64) < LIVE_START_BYTES;
        if playable || last_emit.elapsed() >= PROGRESS_INTERVAL {
            let now = Instant::now();
            last_emit = now;
            throttled_progress(inner, job.id, received, now);
        }
    }
    drop(reader);
    file.sync_all().map_err(local_io)?;
    drop(file);
    if let Some(total) = total
        && received != total
    {
        log::warn!("загрузка оборвана: получено {received} из {total}");
        return Err(Stop::fail(ReasonCode::NetworkError, NextAction::Retry, true));
    }
    // Все байты на диске и длина сходится: растущий файл больше не растёт.
    live.finish();

    // Проверка.
    check_cancel(cancel)?;
    set_phase(inner, job.id, TransferPhase::Verifying, received, Some(received));
    let hash = hash_file(&part).map_err(local_io)?;
    let info = inner.verifier.verify(&part, &job.ext).map_err(verify_stop)?;
    check_cancel(cancel)?;

    publish(inner, job, &part, &final_path, received, hash, info)
}

/// Переименование в объектное хранилище и `COMMIT` строки кеша под блокировкой состояния:
/// отмена не может прийти между ними.
fn publish(
    inner: &Arc<Inner>,
    job: &Job,
    part: &Path,
    final_path: &Path,
    size: u64,
    hash: String,
    info: VerifyInfo,
) -> Result<(), Stop> {
    let mut st = inner.lock();
    check_cancel(&job.cancel)?;
    let tier = st.records.get(&job.id).map_or(CacheTier::Ephemeral, |r| r.tier);

    // rename на Windows заменяет существующий файл (MoveFileExW + MOVEFILE_REPLACE_EXISTING), предварительное
    // удаление не нужно: при сбое rename старый файл остаётся на месте, а не теряется.
    fs::rename(part, final_path).map_err(local_io)?;
    let asset = NewCachedAsset {
        candidate_id: job.candidate_id,
        rel_path: rel_path(job.candidate_id, &job.ext),
        tier,
        byte_size: size,
        codec: info.codec,
        duration_ms: info.duration_ms,
        blake3_hash: hash,
        sample_rate_hz: info.sample_rate,
    };
    if let Err(e) = inner.store.publish(&asset) {
        // Строки нет, значит файл без записи: убираем его, чтобы не копить мусор до сверки.
        log::error!("не записана строка кеша: {e}");
        let _ = remove_file_ok(final_path);
        return Err(Stop::fail(ReasonCode::LocalStorageError, NextAction::Retry, false));
    }
    if let Some(rec) = st.records.get_mut(&job.id) {
        rec.phase = TransferPhase::Ready;
        rec.received = size;
        rec.total = Some(size);
        rec.reason = ReasonCode::Ok;
        rec.next = NextAction::PlayCached;
    }
    Ok(())
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), Stop> {
    if cancel.load(Ordering::SeqCst) { Err(Stop::Cancelled) } else { Ok(()) }
}

/// Сохраняет растущий файл в записи загрузки, чтобы менеджер отдал его через `live`.
fn set_live(inner: &Inner, id: u64, live: Arc<LiveFile>) {
    let mut st = inner.lock();
    if let Some(rec) = st.records.get_mut(&id) {
        rec.live = Some(live);
    }
}

fn set_progress(inner: &Inner, id: u64, received: u64, total: Option<u64>) {
    let mut st = inner.lock();
    if let Some(rec) = st.records.get_mut(&id) {
        rec.received = received;
        rec.total = total;
        rec.last_emit = Some(Instant::now());
        let item = item_of(id, rec);
        inner.emit(vec![item]);
    }
}

fn set_phase(inner: &Inner, id: u64, phase: TransferPhase, received: u64, total: Option<u64>) {
    let mut st = inner.lock();
    if let Some(rec) = st.records.get_mut(&id) {
        rec.phase = phase;
        rec.received = received;
        rec.total = total;
        rec.last_emit = Some(Instant::now());
        let item = item_of(id, rec);
        inner.emit(vec![item]);
    }
}

/// Обновляет прогресс и шлёт событие; вызывается не чаще `PROGRESS_INTERVAL`.
fn throttled_progress(inner: &Inner, id: u64, received: u64, now: Instant) {
    let mut st = inner.lock();
    if let Some(rec) = st.records.get_mut(&id) {
        rec.received = received;
        rec.last_emit = Some(now);
        let item = item_of(id, rec);
        inner.emit(vec![item]);
    }
}

fn fetch_stop(e: FetchError) -> Stop {
    log::warn!("загрузка не открыта: {e}");
    match e {
        FetchError::Timeout(_) => Stop::fail(ReasonCode::NetworkTimeout, NextAction::Retry, true),
        FetchError::Network(_) => Stop::fail(ReasonCode::NetworkError, NextAction::Retry, true),
        FetchError::Http(401) => Stop::fail(ReasonCode::AuthRequired, NextAction::SignInServer, true),
        FetchError::Http(403) => Stop::fail(ReasonCode::SourceForbidsDownload, NextAction::SelectOtherCandidate, true),
        FetchError::Http(451) => Stop::fail(ReasonCode::GeoBlocked, NextAction::SelectOtherCandidate, false),
        // 416: диапазон не подходит (например, .part длиннее объекта). Начинаем заново.
        FetchError::Http(416) => Stop::fail(ReasonCode::NetworkError, NextAction::Retry, false),
        FetchError::Http(404 | 410) => Stop::fail(ReasonCode::NetworkError, NextAction::SelectOtherCandidate, false),
        FetchError::Http(_) => Stop::fail(ReasonCode::NetworkError, NextAction::Retry, true),
    }
}

fn stream_stop(e: io::Error) -> Stop {
    log::warn!("обрыв загрузки: {e}");
    if e.kind() == io::ErrorKind::TimedOut {
        Stop::fail(ReasonCode::NetworkTimeout, NextAction::Retry, true)
    } else {
        Stop::fail(ReasonCode::NetworkError, NextAction::Retry, true)
    }
}

fn verify_stop(e: VerifyError) -> Stop {
    log::warn!("проверка файла не пройдена: {e}");
    match e {
        VerifyError::Unsupported(_) => Stop::fail(ReasonCode::UnsupportedFormat, NextAction::SelectOtherCandidate, false),
        VerifyError::Corrupt(_) => Stop::fail(ReasonCode::CorruptedAudio, NextAction::SelectOtherCandidate, false),
    }
}

/// Ошибка локальной файловой системы. Нехватка места на диске получает свой код,
/// остальные ошибки чтения/записи — `LocalStorageError`.
fn local_io(e: io::Error) -> Stop {
    log::warn!("ошибка файловой системы: {e}");
    // ERROR_DISK_FULL (112) на Windows, ENOSPC (28) на Unix.
    if matches!(e.raw_os_error(), Some(112 | 28)) {
        Stop::fail(ReasonCode::CacheLimitExceeded, NextAction::FreeCacheSpace, true)
    } else {
        Stop::fail(ReasonCode::LocalStorageError, NextAction::Retry, true)
    }
}

#[cfg(test)]
mod local_io_tests {
    use super::*;

    /// Возвращает (причина, действие) для ошибки `local_io`.
    fn mapped(e: io::Error) -> (ReasonCode, NextAction) {
        match local_io(e) {
            Stop::Failed { reason, next, keep_part } => {
                assert!(keep_part, "локальная ошибка оставляет .part");
                (reason, next)
            }
            Stop::Cancelled => panic!("local_io не должен давать отмену"),
        }
    }

    #[test]
    fn disk_full_maps_to_cache_limit() {
        // ERROR_DISK_FULL на Windows, ENOSPC на Unix.
        #[cfg(windows)]
        let full = io::Error::from_raw_os_error(112);
        #[cfg(not(windows))]
        let full = io::Error::from_raw_os_error(28);
        assert_eq!(mapped(full), (ReasonCode::CacheLimitExceeded, NextAction::FreeCacheSpace));
    }

    #[test]
    fn permission_denied_maps_to_local_storage_error() {
        let e = io::Error::from(io::ErrorKind::PermissionDenied);
        assert_eq!(mapped(e), (ReasonCode::LocalStorageError, NextAction::Retry));
    }
}

fn item_of(id: u64, r: &Record) -> TransferProgressItem {
    TransferProgressItem {
        transfer_id: TransferId(id),
        candidate_id: r.candidate_id,
        recording_id: r.recording_id,
        phase: r.phase,
        received_bytes: r.received,
        total_bytes: r.total,
        reason_code: r.reason,
        next_action: r.next,
    }
}

fn is_active(phase: TransferPhase) -> bool {
    matches!(phase, TransferPhase::Queued | TransferPhase::Downloading | TransferPhase::Verifying)
}

fn active_candidates(st: &State) -> HashSet<CandidateId> {
    st.records.values().filter(|r| is_active(r.phase)).map(|r| r.candidate_id).collect()
}

/// Не даёт снимку расти бесконечно: оставляет последние `TERMINAL_HISTORY` завершённых записей.
/// Записи `Ready` тоже обрезаются: готовый файл и без записи находится через индекс кеша
/// (`enqueue` для уже лежащего в кеше кандидата заводит новую запись `ready`).
fn prune_terminal(st: &mut State) {
    let mut terminal: Vec<u64> =
        st.records.iter().filter(|(_, r)| !is_active(r.phase)).map(|(id, _)| *id).collect();
    let excess = terminal.len().saturating_sub(TERMINAL_HISTORY);
    if excess == 0 {
        return;
    }
    terminal.sort_unstable();
    for id in terminal.into_iter().take(excess) {
        if let Some(rec) = st.records.remove(&id)
            && st.latest.get(&rec.candidate_id) == Some(&id)
        {
            st.latest.remove(&rec.candidate_id);
        }
    }
}

/// Имя объектного файла: `objects/<shard>/<candidate>.<ext>`, разделители `/`.
fn rel_path(candidate: CandidateId, ext: &str) -> String {
    format!("objects/{}/{}.{}", shard(candidate), candidate.0, ext)
}

/// Два hex-символа по `candidate_id`, чтобы в одной папке не было тысяч файлов.
fn shard(candidate: CandidateId) -> String {
    format!("{:02x}", candidate.0.rem_euclid(256))
}

fn part_path_for(cache_dir: &Path, candidate: CandidateId, ext: &str) -> PathBuf {
    let mut name = cache_dir.join(rel_path(candidate, ext)).into_os_string();
    name.push(".part");
    PathBuf::from(name)
}

fn sanitize_ext(ext: &str) -> String {
    let clean: String = ext
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect::<String>()
        .to_ascii_lowercase();
    if clean.is_empty() { "bin".to_string() } else { clean }
}

/// `<candidate>.<ext>.part` → candidate id.
fn candidate_from_part_name(name: &str) -> Option<CandidateId> {
    let head = name.split('.').next()?;
    head.parse::<i64>().ok().map(CandidateId)
}

fn rel_path_of(cache_dir: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(cache_dir).unwrap_or(path);
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// Рекурсивно собирает файлы; отсутствующая папка — пустой список.
fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            collect_files(&path, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}

fn remove_counted(path: &Path, counter: &mut u32) {
    match remove_file_ok(path) {
        Ok(()) => *counter += 1,
        Err(e) => log::warn!("не удалён файл кеша {}: {e}", path.display()),
    }
}

/// Удаляет файл; отсутствие файла — не ошибка.
fn remove_file_ok(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// blake3 всего файла, hex.
pub(crate) fn hash_file(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; CHUNK_BYTES];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}
