//! Загрузки удалённых записей и аудиокеш ядра.
//!
//! Ядро владеет менеджером загрузок крейта `transfer`. Этот модуль:
//! - получает HTTP-запрос и расширение для кандидата (`RemoteSearch::resolve_spec` в ядре, [`SpecResolver`] в тестах);
//! - ставит загрузки (явные, для воспроизведения и фоновые для следующего трека);
//! - коалесцирует события менеджера в `TransfersUpdated` (не чаще 4 Гц, финальные фазы — сразу);
//! - хранит состояние ожидающего воспроизведения [`PendingPlay`].
//!
//! Работа с очередью и плеером остаётся в `service.rs`: здесь нет ссылок на `Core`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use core_model::{
    CandidateId, NextAction, PlaybackStatus, QueueEntryId, ReasonCode, RecordingId, TransferId,
    TransferPhase, TransferProgressItem,
};
use storage::{CacheTier, CacheTotals};
use transfer::{
    AudioVerifier, CacheIndex, DiskSpace, DownloadRequest, EnqueueRequest, EvictionReport, Fetcher,
    HttpFetcher, SystemDiskSpace, TransferConfig, TransferError, TransferEvent, TransferManager,
    Verifier,
};

/// Минимальный интервал между рассылками `TransfersUpdated`.
pub const TRANSFER_EMIT_INTERVAL: Duration = Duration::from_millis(250);
/// Ключ `kv_settings` для лимита эфемерного кеша (байты).
pub const EPHEMERAL_LIMIT_KEY: &str = "cache.ephemeral_limit_bytes";
/// Лимит эфемерного кеша по умолчанию: 2 ГиБ.
pub const DEFAULT_EPHEMERAL_LIMIT_BYTES: u64 = transfer::DEFAULT_EPHEMERAL_LIMIT_BYTES;
/// Сколько записей о загрузках хранить в памяти; старые завершённые отбрасываются.
const MAX_TRACKED_ITEMS: usize = 256;

/// Превращает запись `kv_settings` в лимит; испорченное значение — умолчание.
pub fn parse_limit(value: Option<String>) -> u64 {
    value
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_EPHEMERAL_LIMIT_BYTES)
}

/// Папка аудиокеша рядом с базой: `<data>/cache/audio`.
pub fn audio_cache_dir(db_path: &Path) -> PathBuf {
    db_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("cache")
        .join("audio")
}

/// Всё, что менеджеру нужно знать о загрузке кандидата.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchSpec {
    pub source: DownloadRequest,
    /// Расширение итогового файла без точки.
    pub ext: String,
    pub expected_bytes: Option<u64>,
}

impl From<sources::DownloadSpec> for FetchSpec {
    fn from(spec: sources::DownloadSpec) -> Self {
        Self {
            source: DownloadRequest {
                url: spec.url,
                headers: spec.headers,
                range_start: 0,
                layout: spec.layout,
            },
            ext: spec.ext,
            expected_bytes: spec.expected_size,
        }
    }
}

/// Подмена настоящего резолвера (`RemoteSearch::resolve_spec`) для тестов. Ядро вызывает её
/// вместо настоящего источника, если она задана в `DownloadDeps::resolver`.
///
/// `for_download` — явная загрузка («Скачать»); `false` — потоковое воспроизведение.
pub trait SpecResolver: Send + Sync {
    fn resolve(&self, candidate: CandidateId, for_download: bool) -> anyhow::Result<FetchSpec>;
}

/// Зависимости загрузок. В тестах сюда передаются фейки.
pub struct DownloadDeps {
    pub fetcher: Arc<dyn Fetcher>,
    pub verifier: Arc<dyn Verifier>,
    pub disk: Arc<dyn DiskSpace>,
    /// None — настоящий источник (`RemoteSearch::resolve_spec` в ядре).
    pub resolver: Option<Arc<dyn SpecResolver>>,
}

impl DownloadDeps {
    /// Боевые зависимости: HTTP (ureq), проверка lofty/Symphonia, реальный диск, настоящие источники.
    pub fn system() -> Self {
        Self {
            fetcher: Arc::new(HttpFetcher::new()),
            verifier: Arc::new(AudioVerifier),
            disk: Arc::new(SystemDiskSpace),
            resolver: None,
        }
    }
}

/// Воспроизведение, ждущее готовности файла. Очередь ещё указывает на прежнее активное вхождение.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingPlay {
    pub entry_id: QueueEntryId,
    pub candidate_id: CandidateId,
    pub transfer_id: TransferId,
    /// Статус до ожидания: вернуть, если ожидание отменено.
    pub prev_status: PlaybackStatus,
}

pub fn is_terminal(phase: TransferPhase) -> bool {
    matches!(
        phase,
        TransferPhase::Ready | TransferPhase::Failed | TransferPhase::Cancelled
    )
}

pub fn is_in_flight(phase: TransferPhase) -> bool {
    matches!(
        phase,
        TransferPhase::Queued | TransferPhase::Downloading | TransferPhase::Verifying
    )
}

/// Что сообщить строке очереди о загрузке кандидата.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowTransfer {
    pub phase: TransferPhase,
    pub progress_pct: Option<u8>,
    pub reason: ReasonCode,
    pub next: NextAction,
}

/// Итог разбора одного события менеджера.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Absorbed {
    /// Пришла терминальная фаза: рассылать сразу, а не по расписанию.
    pub urgent: bool,
    /// Кандидаты, чей файл стал готов.
    pub ready: Vec<CandidateId>,
    /// Кандидаты, чей файл удалил вытеснитель.
    pub removed: Vec<CandidateId>,
    /// Кандидаты, чья загрузка сорвалась или отменена.
    pub failed: Vec<CandidateId>,
}

/// Последнее известное состояние загрузок и коалесцирование рассылки. Не зависит от менеджера,
/// поэтому тестируется отдельно.
#[derive(Default)]
pub struct TransferView {
    items: HashMap<TransferId, TransferProgressItem>,
    /// Последняя загрузка по кандидату.
    latest: HashMap<CandidateId, TransferId>,
    /// Изменились с последней рассылки.
    dirty: HashSet<TransferId>,
    last_emit: Option<Instant>,
}

impl TransferView {
    /// Разбирает событие менеджера и запоминает состояние.
    pub fn absorb(&mut self, ev: TransferEvent) -> Absorbed {
        let mut out = Absorbed::default();
        match ev {
            TransferEvent::Updated(items) => {
                for item in items {
                    if is_terminal(item.phase) {
                        out.urgent = true;
                    }
                    if item.phase == TransferPhase::Ready {
                        out.ready.push(item.candidate_id);
                    } else if is_terminal(item.phase) {
                        out.failed.push(item.candidate_id);
                    }
                    self.store(item);
                }
            }
            TransferEvent::CacheRemoved(c) => out.removed.push(c),
        }
        self.prune();
        out
    }

    /// Запоминает состояние одной загрузки и помечает её для следующей рассылки.
    pub fn store(&mut self, item: TransferProgressItem) {
        let id = item.transfer_id;
        let newer = self
            .latest
            .get(&item.candidate_id)
            .is_none_or(|prev| prev.0 <= id.0);
        if newer {
            self.latest.insert(item.candidate_id, id);
        }
        self.dirty.insert(id);
        self.items.insert(id, item);
    }

    /// Элементы для рассылки, если интервал прошёл (или `force`). Пустой список — рассылать нечего.
    pub fn flush(&mut self, now: Instant, force: bool) -> Vec<TransferProgressItem> {
        if self.dirty.is_empty() {
            return Vec::new();
        }
        let due = self
            .last_emit
            .is_none_or(|t| now.saturating_duration_since(t) >= TRANSFER_EMIT_INTERVAL);
        if !due && !force {
            return Vec::new();
        }
        self.last_emit = Some(now);
        let mut ids: Vec<TransferId> = self.dirty.drain().collect();
        ids.sort_by_key(|id| id.0);
        ids.iter()
            .filter_map(|id| self.items.get(id).cloned())
            .collect()
    }

    pub fn item(&self, id: TransferId) -> Option<&TransferProgressItem> {
        self.items.get(&id)
    }

    /// Состояние строки очереди. Для готового файла — None (строка показывает кеш).
    pub fn row(&self, candidate: CandidateId) -> Option<RowTransfer> {
        let item = self
            .latest
            .get(&candidate)
            .and_then(|id| self.items.get(id))?;
        if item.phase == TransferPhase::Ready {
            return None;
        }
        let progress_pct = item
            .total_bytes
            .filter(|t| *t > 0)
            .map(|t| (item.received_bytes.saturating_mul(100) / t).min(100) as u8);
        Some(RowTransfer {
            phase: item.phase,
            progress_pct,
            reason: item.reason_code,
            next: item.next_action,
        })
    }

    /// Загрузки в процессе, по порядку создания.
    pub fn active(&self) -> Vec<TransferProgressItem> {
        let mut out: Vec<TransferProgressItem> = self
            .items
            .values()
            .filter(|i| is_in_flight(i.phase))
            .cloned()
            .collect();
        out.sort_by_key(|i| i.transfer_id.0);
        out
    }

    /// Держит объём памяти ограниченным: удаляет самые старые завершённые записи, кроме последних у кандидата.
    fn prune(&mut self) {
        if self.items.len() <= MAX_TRACKED_ITEMS {
            return;
        }
        let mut droppable: Vec<TransferId> = self
            .items
            .iter()
            .filter(|(id, i)| is_terminal(i.phase) && self.latest.get(&i.candidate_id) != Some(*id))
            .map(|(id, _)| *id)
            .collect();
        droppable.sort_by_key(|id| id.0);
        let excess = self.items.len() - MAX_TRACKED_ITEMS;
        for id in droppable.into_iter().take(excess) {
            self.items.remove(&id);
        }
    }
}

/// Загрузки и кеш ядра: менеджер, резолвер и последнее состояние.
pub struct Downloads {
    manager: Arc<TransferManager>,
    resolver: Option<Arc<dyn SpecResolver>>,
    view: TransferView,
    /// Загрузки, которые пользователь запросил явно: отмена ожидания их не трогает.
    explicit: HashSet<TransferId>,
    /// Кандидат, фоновая загрузка которого уже поставлена (следующий трек).
    prefetch_for: Option<CandidateId>,
}

impl Downloads {
    /// `store` — индекс `cached_assets`; `events` получает события менеджера (их переправляет ядро).
    pub fn new(
        store: Arc<dyn CacheIndex>,
        cache_dir: PathBuf,
        limit_bytes: u64,
        deps: DownloadDeps,
        events: Sender<TransferEvent>,
    ) -> Self {
        let mut cfg = TransferConfig::new(cache_dir);
        cfg.ephemeral_limit_bytes = limit_bytes;
        let manager = TransferManager::with_disk_space(
            cfg,
            deps.fetcher,
            deps.verifier,
            store,
            deps.disk,
            events,
        );
        Self {
            manager: Arc::new(manager),
            resolver: deps.resolver,
            view: TransferView::default(),
            explicit: HashSet::new(),
            prefetch_for: None,
        }
    }

    /// `.part` и «растущий файл» идущей загрузки (воспроизведение по мере скачивания).
    pub fn live(&self, id: TransferId) -> Option<(PathBuf, Arc<core_model::live::LiveFile>)> {
        self.manager.live(id)
    }

    /// Общий доступ к менеджеру (для сверки при старте в фоновом потоке).
    pub fn manager(&self) -> Arc<TransferManager> {
        Arc::clone(&self.manager)
    }

    pub fn limit_bytes(&self) -> u64 {
        self.manager.ephemeral_limit_bytes()
    }

    pub fn set_limit_bytes(&self, bytes: u64) {
        self.manager.set_ephemeral_limit_bytes(bytes);
    }

    /// Путь к готовому файлу кандидата; отмечает доступ для LRU.
    pub fn cached_path(&self, candidate: CandidateId) -> Option<PathBuf> {
        let path = self.manager.path_for(candidate)?;
        if let Err(e) = self.manager.touch(candidate) {
            log::warn!("кеш не отмечен как использованный: {e}");
        }
        Some(path)
    }

    /// Есть ли готовый файл (без отметки доступа).
    pub fn is_cached(&self, candidate: CandidateId) -> bool {
        self.manager.path_for(candidate).is_some()
    }

    /// Подмена резолвера из `DownloadDeps` (тесты); None — ядро спрашивает настоящий источник.
    pub fn resolver(&self) -> Option<Arc<dyn SpecResolver>> {
        self.resolver.clone()
    }

    /// Ставит загрузку кандидата. Готовый или идущий файл возвращается существующей загрузкой.
    pub fn enqueue(
        &mut self,
        candidate: CandidateId,
        recording: RecordingId,
        spec: FetchSpec,
        pinned: bool,
    ) -> anyhow::Result<TransferId> {
        let tier = if pinned {
            CacheTier::Pinned
        } else {
            CacheTier::Ephemeral
        };
        let id = self.manager.enqueue(EnqueueRequest {
            candidate_id: candidate,
            recording_id: recording,
            source: spec.source,
            ext: spec.ext,
            tier,
            expected_bytes: spec.expected_bytes,
        })?;
        if pinned {
            let _ = self.manager.pin(candidate, true);
        }
        // Состояние сразу, не дожидаясь события: ядро решает, играть ли файл, уже в этом вызове.
        if let Some(item) = self
            .manager
            .snapshot()
            .into_iter()
            .find(|i| i.transfer_id == id)
        {
            self.view.store(item);
        }
        Ok(id)
    }

    /// Нужна ли фоновая загрузка следующего трека. True один раз на кандидата: повтор не ставится,
    /// даже если прежняя попытка сорвалась.
    pub fn begin_prefetch(&mut self, candidate: CandidateId) -> bool {
        if self.prefetch_for == Some(candidate) {
            return false;
        }
        self.prefetch_for = Some(candidate);
        true
    }

    pub fn mark_explicit(&mut self, id: TransferId) {
        self.explicit.insert(id);
    }

    /// Отмена по запросу пользователя.
    pub fn cancel(&mut self, id: TransferId) -> Result<(), TransferError> {
        self.explicit.remove(&id);
        self.manager.cancel(id)
    }

    /// Отказ от ожидания воспроизведения: отменяет загрузку, если её не запрашивали явно.
    pub fn abandon(&self, id: TransferId) {
        if self.explicit.contains(&id) {
            return;
        }
        if let Err(e) = self.manager.cancel(id) {
            log::warn!("загрузка не отменена: {e}");
        }
    }

    pub fn set_pinned(&self, candidate: CandidateId, pinned: bool) -> Result<(), TransferError> {
        self.manager.pin(candidate, pinned)
    }

    /// Вытесняет эфемерные файлы сверх лимита, кроме `protected`.
    pub fn evict(&self, protected: &HashSet<CandidateId>) -> Result<EvictionReport, TransferError> {
        self.manager.evict_if_needed(protected)
    }

    /// Удаляет все эфемерные файлы, кроме `protected`. Закреплённые не трогает.
    pub fn clear_ephemeral(
        &self,
        protected: &HashSet<CandidateId>,
    ) -> Result<EvictionReport, TransferError> {
        self.manager.evict_all_ephemeral(protected)
    }

    pub fn totals(&self) -> Result<CacheTotals, TransferError> {
        self.manager.totals()
    }

    pub fn absorb(&mut self, ev: TransferEvent) -> Absorbed {
        let out = self.view.absorb(ev);
        for id in self.explicit_finished() {
            self.explicit.remove(&id);
        }
        out
    }

    /// Явные загрузки, уже дошедшие до финальной фазы (чтобы набор не рос).
    fn explicit_finished(&self) -> Vec<TransferId> {
        self.explicit
            .iter()
            .copied()
            .filter(|id| self.view.item(*id).is_some_and(|i| is_terminal(i.phase)))
            .collect()
    }

    pub fn flush(&mut self, now: Instant, force: bool) -> Vec<TransferProgressItem> {
        self.view.flush(now, force)
    }

    /// Есть изменения загрузок, ещё не разосланные `flush`.
    pub fn has_unsent(&self) -> bool {
        !self.view.dirty.is_empty()
    }

    pub fn item(&self, id: TransferId) -> Option<TransferProgressItem> {
        self.view.item(id).cloned()
    }

    pub fn row(&self, candidate: CandidateId) -> Option<RowTransfer> {
        settle_row(self.view.row(candidate), self.is_cached(candidate))
    }

    /// Последняя загрузка кандидата.
    pub fn transfer_for(&self, candidate: CandidateId) -> Option<TransferId> {
        self.view.latest.get(&candidate).copied()
    }

    /// Загрузки в процессе для снимка. Кандидат, чей файл уже в кеше, в список не попадает.
    pub fn active_items(&self) -> Vec<TransferProgressItem> {
        self.view
            .active()
            .into_iter()
            .filter(|i| !self.is_cached(i.candidate_id))
            .collect()
    }
}

/// Статус строки с учётом кеша. Если файл кандидата уже готов на диске, идущая загрузка — это след
/// прошлой попытки, а не реальная закачка: строка не показывает «качается», трек играет из кеша.
/// Ошибка или отмена остаются как есть: они не «в процессе».
pub fn settle_row(row: Option<RowTransfer>, cached: bool) -> Option<RowTransfer> {
    row.filter(|r| !(cached && is_in_flight(r.phase)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: u64, candidate: i64, phase: TransferPhase, received: u64) -> TransferProgressItem {
        TransferProgressItem {
            transfer_id: TransferId(id),
            candidate_id: CandidateId(candidate),
            recording_id: RecordingId(1),
            phase,
            received_bytes: received,
            total_bytes: Some(1000),
            reason_code: ReasonCode::Ok,
            next_action: NextAction::None,
        }
    }

    #[test]
    fn progress_is_throttled_to_four_per_second() {
        let mut view = TransferView::default();
        let start = Instant::now();
        let mut emits = 0;
        // Прогресс приходит каждые 10 мс в течение секунды; рассылка должна быть не чаще 4 раз в секунду.
        for step in 0..=100u64 {
            let now = start + Duration::from_millis(step * 10);
            view.absorb(TransferEvent::Updated(vec![item(
                1,
                7,
                TransferPhase::Downloading,
                step,
            )]));
            if !view.flush(now, false).is_empty() {
                emits += 1;
            }
        }
        assert!((1..=5).contains(&emits), "рассылок за секунду: {emits}");
    }

    #[test]
    fn terminal_phase_is_urgent_and_bypasses_throttle() {
        let mut view = TransferView::default();
        let start = Instant::now();
        view.absorb(TransferEvent::Updated(vec![item(
            1,
            7,
            TransferPhase::Downloading,
            10,
        )]));
        assert_eq!(view.flush(start, false).len(), 1);
        // Сразу после рассылки финальная фаза всё равно уходит по `force`.
        let out = view.absorb(TransferEvent::Updated(vec![item(
            1,
            7,
            TransferPhase::Ready,
            1000,
        )]));
        assert!(out.urgent);
        assert_eq!(out.ready, vec![CandidateId(7)]);
        assert_eq!(view.flush(start + Duration::from_millis(1), true).len(), 1);
    }

    #[test]
    fn stale_in_flight_row_is_settled_by_cache_presence() {
        let mut view = TransferView::default();
        view.absorb(TransferEvent::Updated(vec![item(3, 9, TransferPhase::Downloading, 10)]));
        // Файла в кеше нет: загрузка настоящая, строка показывает прогресс.
        assert!(settle_row(view.row(CandidateId(9)), false).is_some_and(|r| is_in_flight(r.phase)));
        // Файл уже в кеше: «качается» не показываем.
        assert!(settle_row(view.row(CandidateId(9)), true).is_none());
        // Ошибка прошлой попытки при готовом файле остаётся: она не «в процессе».
        view.absorb(TransferEvent::Updated(vec![item(4, 9, TransferPhase::Failed, 0)]));
        let failed = settle_row(view.row(CandidateId(9)), true).unwrap();
        assert_eq!(failed.phase, TransferPhase::Failed);
    }

    #[test]
    fn row_reports_progress_and_hides_ready() {
        let mut view = TransferView::default();
        view.absorb(TransferEvent::Updated(vec![item(
            1,
            7,
            TransferPhase::Downloading,
            250,
        )]));
        let row = view.row(CandidateId(7)).unwrap();
        assert_eq!(row.progress_pct, Some(25));
        assert!(is_in_flight(row.phase));
        view.absorb(TransferEvent::Updated(vec![item(
            1,
            7,
            TransferPhase::Ready,
            1000,
        )]));
        assert!(view.row(CandidateId(7)).is_none());
    }

    #[test]
    fn newer_transfer_wins_for_candidate() {
        let mut view = TransferView::default();
        view.absorb(TransferEvent::Updated(vec![item(
            2,
            7,
            TransferPhase::Failed,
            0,
        )]));
        view.absorb(TransferEvent::Updated(vec![item(
            1,
            7,
            TransferPhase::Downloading,
            0,
        )]));
        assert_eq!(
            view.row(CandidateId(7)).unwrap().phase,
            TransferPhase::Failed
        );
    }

    #[test]
    fn cache_removed_is_reported() {
        let mut view = TransferView::default();
        let out = view.absorb(TransferEvent::CacheRemoved(CandidateId(9)));
        assert_eq!(out.removed, vec![CandidateId(9)]);
        assert!(!out.urgent);
    }

    #[test]
    fn limit_setting_falls_back_to_default() {
        assert_eq!(parse_limit(None), DEFAULT_EPHEMERAL_LIMIT_BYTES);
        assert_eq!(
            parse_limit(Some("garbage".into())),
            DEFAULT_EPHEMERAL_LIMIT_BYTES
        );
        assert_eq!(parse_limit(Some(" 1024 ".into())), 1024);
    }

    #[test]
    fn audio_cache_dir_sits_next_to_database() {
        let dir = audio_cache_dir(Path::new("/data/library.db"));
        assert!(dir.ends_with(Path::new("cache").join("audio")));
        assert!(dir.starts_with("/data"));
    }
}
