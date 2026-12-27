//! Единый поиск по источникам и временные записи.
//!
//! # Поток поиска
//! 1. [`RemoteSearch::start_search`] сразу возвращает локальную выдачу (FTS5) как `SearchBatch` с
//!    `provider_id = LocalLibrary` и запускает по потоку на каждый включённый удалённый источник.
//! 2. Поток опрашивает источник с таймаутом ([`SEARCH_TIMEOUT`]) и присылает [`RemoteOutcome`] в поток ядра.
//! 3. [`RemoteSearch::on_outcome`] сопоставляет треки с записями этой выдачи по `metadata::matching`:
//!    объединяются только совпадения с вердиктом `Auto`, и метки версии обязаны совпадать
//!    (Live, Remix, Radio Edit и т.п. — отдельные строки). Ответ — `SearchBatch` этого провайдера;
//!    таймаут или ошибка дают `warning`.
//! 4. Ответ с чужим `request_id` (после нового поиска или `CancelSearch`) отбрасывается.
//!
//! Строка `SearchBatch` — полное текущее состояние записи. Если провайдер добавил кандидата к уже
//! показанной записи, она приходит снова с тем же `recording_id` и новым `candidate_count`:
//! UI должен заменять строку по `recording_id`.
//!
//! # Временные записи и кандидаты
//! Удалённый трек без совпадения становится временной записью (`RecordingId < 0`) с одним
//! временным кандидатом (`CandidateId < 0`). Трек, совпавший с локальной записью, становится
//! удалённым кандидатом этой записи. Все отрицательные id выдаются одним счётчиком и не повторяются.
//! Временные записи хранятся в памяти; их не больше [`MAX_TRANSIENT_GROUPS`], старые вытесняются.
//!
//! # Продвижение в БД
//! [`RemoteSearch::promote_recording`] и [`RemoteSearch::promote_candidate`] сохраняют запись и её
//! удалённых кандидатов в БД (`recordings`, `audio_candidates`) и возвращают постоянные id вместе с
//! событием `RecordingPromoted`. Вызывайте их перед постановкой в очередь, добавлением в избранное
//! или загрузкой. После продвижения старые отрицательные id остаются допустимыми: они переводятся
//! в постоянные через внутренние alias-таблицы.
//!
//! # Для агента загрузок
//! [`RemoteSearch::resolve_spec`] возвращает `DownloadSpec` и `ProviderId` для кандидата.
//! Для временного кандидата сначала вызовите [`RemoteSearch::promote_candidate`] и используйте
//! возвращённый постоянный `CandidateId`: загрузка должна писать строку кеша по постоянному id.

use core_model::i18n::{tr, trf};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use core_model::*;
use metadata::Http;
use metadata::matching::{Candidate, TrackQuery, Verdict, VersionTag, evaluate, version_tags};
use providers::covers::CoverStore;
use sources::{Actions, DownloadSpec, License, ProviderKind, RemoteTrack, Source, SourceError};
use storage::{CacheStatus, CacheTier, CandidateRow, Db, NewRemoteCandidate, NewRemoteRecording};

use crate::sources_cfg::{ActiveSource, parse_provider_key, provider_key};

/// Сколько результатов запрашиваем у одного источника.
pub const SEARCH_LIMIT: usize = 50;
/// Таймаут одного источника на один запрос.
pub const SEARCH_TIMEOUT: Duration = Duration::from_secs(8);
/// Internet Archive отвечает медленнее (карточка на каждую запись); ему дается больший срок.
pub const IA_SEARCH_TIMEOUT: Duration = Duration::from_secs(15);
/// Сервисы адаптера: каждый поиск запускает yt-dlp, SoundCloud обычно отвечает 4–7 с, под нагрузкой дольше.
/// Чуть больше предела самого адаптера, чтобы дошла настоящая причина ошибки, а не наш таймаут.
pub const ADAPTER_SEARCH_TIMEOUT: Duration = Duration::from_secs(adapter_host::TIMEOUT_SEARCH.as_secs() + 2);
/// Сколько локальных записей попадает в выдачу.
const LOCAL_LIMIT: u32 = 200;
/// Предел временных записей в памяти.
const MAX_TRANSIENT_GROUPS: usize = 4000;
/// Для скольких первых записей ответа источника качаем обложки.
const COVER_ROWS: usize = 30;
/// Параллельных загрузок обложек на один ответ.
const COVER_WORKERS: usize = 4;
/// Как часто пачкой отправляем готовые обложки в UI.
const COVER_FLUSH: Duration = Duration::from_millis(300);

/// Запрос ссылки (или файла) у источника, готовый к выполнению в любом потоке.
pub struct ResolveJob {
    track: RemoteTrack,
    source: Arc<dyn Source>,
    provider_id: ProviderId,
    for_download: bool,
    cancel: Arc<AtomicBool>,
}

impl ResolveJob {
    /// Флаг отмены: после установки идущий запрос прерывается, ещё не начатый — не запускается.
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }

    /// Сетевой вызов источника (может быть долгим: адаптер сам качает файл).
    pub fn run(self) -> anyhow::Result<(DownloadSpec, ProviderId)> {
        // Ждал очереди и отменён: обычные источники сами флаг не смотрят.
        if self.cancel.load(Ordering::SeqCst) {
            bail!("запрос отменён");
        }
        let spec = self
            .source
            .resolve_cancellable(&self.track, self.for_download, &self.cancel)
            .map_err(|e| anyhow!("{e}"))?;
        Ok((spec, self.provider_id))
    }
}

/// Результат запроса к одному источнику, присланный из рабочего потока.
#[derive(Debug)]
pub struct RemoteOutcome {
    pub(crate) request_id: SearchRequestId,
    pub(crate) provider_id: ProviderId,
    pub(crate) provider_name: String,
    pub(crate) result: Result<Vec<RemoteTrack>, ReasonCode>,
    /// Не пусто — это не ответ источника, а готовые обложки: (url, ключ в `CoverStore`; `None` — не вышло).
    pub(crate) covers: Vec<(String, Option<CoverKey>)>,
}

/// Удалённая копия внутри группы.
#[derive(Debug, Clone)]
struct RemoteCand {
    /// Временный `CandidateId` (< 0).
    id: i64,
    provider_id: ProviderId,
    provider_name: String,
    track: RemoteTrack,
    /// Эта копия уже сохранена в БД (найдена по провайдеру и внешнему id): её постоянный id.
    persisted: Option<CandidateId>,
}

/// Запись выдачи: локальная (`id > 0`) или временная (`id < 0`) вместе со своими копиями.
#[derive(Debug, Clone)]
struct Group {
    id: i64,
    title: String,
    artist: String,
    album: String,
    version_tag: String,
    duration_ms: Option<u32>,
    isrc: Option<String>,
    query: TrackQuery,
    /// Метки версии без Remaster (как в `metadata::matching`): они должны совпадать.
    tags: Vec<VersionTag>,
    cover_key: Option<CoverKey>,
    is_favorite: bool,
    origin_label: String,
    /// Локальный кандидат (только у локальных записей).
    local: Option<CandidateId>,
    remotes: Vec<RemoteCand>,
    /// Одна из сохранённых копий уже лежит в аудиокеше.
    cached: bool,
}

/// Одна поисковая сессия: по ней отбрасываются устаревшие ответы.
#[derive(Debug)]
struct Session {
    request_id: SearchRequestId,
    /// Провайдеры, от которых ещё ждём ответ.
    pending: Vec<ProviderId>,
    /// Группы этой выдачи (локальные и временные), в порядке появления.
    groups: Vec<i64>,
    query: String,
    /// Отмена сетевых запросов этой выдачи.
    cancel: Arc<AtomicBool>,
}

impl Session {
    fn new(request_id: SearchRequestId, query: &str) -> Self {
        Self { request_id, pending: Vec::new(), groups: Vec::new(), query: query.to_owned(), cancel: Arc::default() }
    }
}

/// Независимые выдачи: экран поиска и «Найти» в отчёте импорта. Новый поиск прерывает только свою.
const MAIN: usize = 0;
const MATCHES: usize = 1;

/// Состояние поиска и временных записей. Живёт в потоке ядра.
pub struct RemoteSearch {
    post: Arc<dyn Fn(RemoteOutcome) + Send + Sync>,
    timeout: Duration,
    sources: Vec<ActiveSource>,
    sessions: [Option<Session>; 2],
    /// Все известные группы: локальные текущей выдачи и временные (по id).
    groups: BTreeMap<i64, Group>,
    /// Временный кандидат → id группы, в которой он лежит.
    cand_owner: BTreeMap<i64, i64>,
    /// Временная запись → постоянная (после продвижения).
    alias_rec: HashMap<i64, RecordingId>,
    /// Временный кандидат → постоянный (после продвижения).
    alias_cand: HashMap<i64, CandidateId>,
    next_id: i64,
    transient_groups: usize,
    /// Хранилище обложек (то же, что у библиотеки); без него обложки сетевых строк не качаются.
    cover_store: Option<CoverStore>,
    http: Option<Http>,
    /// URL обложки → ключ в хранилище (повторные поиски не качают заново).
    cover_cache: HashMap<String, CoverKey>,
    /// URL, которые не удалось скачать, и те, что качаются сейчас.
    cover_failed: HashSet<String>,
    cover_inflight: HashSet<String>,
    /// Запись сохранили, пока её обложка ещё качалась: URL → постоянные записи.
    promoted_wait: HashMap<String, Vec<RecordingId>>,
    /// Миниатюры для сохранённых записей (докачанные после сохранения или найденные в новой выдаче):
    /// ядро пишет их в БД, если у записи нет обложки ([`Self::take_promoted_covers`]).
    promoted_ready: Vec<(RecordingId, CoverKey)>,
}

impl RemoteSearch {
    /// `post` отправляет результат источника в поток ядра; `timeout` — срок ответа одного источника.
    pub fn new(post: Box<dyn Fn(RemoteOutcome) + Send + Sync>, timeout: Duration) -> Self {
        Self {
            post: Arc::from(post),
            timeout,
            sources: Vec::new(),
            sessions: [None, None],
            groups: BTreeMap::new(),
            cand_owner: BTreeMap::new(),
            alias_rec: HashMap::new(),
            alias_cand: HashMap::new(),
            next_id: 0,
            transient_groups: 0,
            cover_store: None,
            http: None,
            cover_cache: HashMap::new(),
            cover_failed: HashSet::new(),
            cover_inflight: HashSet::new(),
            promoted_wait: HashMap::new(),
            promoted_ready: Vec::new(),
        }
    }

    /// Сервис адаптера с id `service` (например, `deezer`): провайдер и название. `None` — не установлен.
    pub fn adapter_service(&self, service: &str) -> Option<(ProviderId, String)> {
        self.sources.iter().find_map(|s| match &s.provider_id {
            ProviderId::ExternalAdapter { adapter_id } if adapter_id.rsplit('/').next() == Some(service) => {
                Some((s.provider_id.clone(), s.name.clone()))
            }
            _ => None,
        })
    }

    /// Треки не из поиска (страница исполнителя, релиз) → временные записи, как строки выдачи:
    /// их можно играть и ставить в очередь. Уже сохранённые копии показываются своими записями.
    /// `covers` — скачанные обложки (URL → ключ), они подставляются в строки. Порядок строк — как у треков.
    pub fn register_tracks(
        &mut self,
        db: &Db,
        tracks: Vec<RemoteTrack>,
        provider_id: &ProviderId,
        provider_name: &str,
        covers: Vec<(String, CoverKey)>,
    ) -> Vec<SearchRecordingRow> {
        for (url, key) in covers {
            self.cover_cache.insert(url, key);
        }
        let mut rows = Vec::with_capacity(tracks.len());
        for track in tracks {
            // Отдельная «выдача» на трек: треки одного списка не склеиваются в одну запись.
            let mut session = Session::new(SearchRequestId(0), "");
            let url = track.cover_url.clone();
            let (mut got, fetch) = self.absorb(db, &mut session, vec![track], provider_id, provider_name);
            // Здесь обложки не качаются: снимаем отметку «уже качается», иначе её потом не скачает никто.
            for u in fetch {
                self.cover_inflight.remove(&u);
            }
            if let Some(mut row) = got.pop() {
                if row.cover_key.is_none() {
                    row.cover_key = url.and_then(|u| self.cover_cache.get(&u).cloned());
                    if let Some(g) = self.groups.get_mut(&row.recording_id.0) {
                        g.cover_key.clone_from(&row.cover_key);
                    }
                }
                rows.push(row);
            }
        }
        self.prune();
        rows
    }

    /// Обложки сохранённых записей по URL из выдачи (импорт плейлиста сервиса): уже скачанные
    /// сразу попадают в [`Self::take_promoted_covers`], остальные качаются в фоне и придут туда же.
    pub fn fetch_saved_covers(&mut self, provider_id: &ProviderId, provider_name: &str, items: Vec<(RecordingId, String)>) {
        let mut fetch = Vec::new();
        for (rec, url) in items {
            if let Some(key) = self.cover_cache.get(&url) {
                self.promoted_ready.push((rec, key.clone()));
                continue;
            }
            if self.cover_failed.contains(&url) {
                continue;
            }
            self.promoted_wait.entry(url.clone()).or_default().push(rec);
            if self.cover_inflight.insert(url.clone()) {
                fetch.push(url);
            }
        }
        let request_id = self.sessions[MAIN].as_ref().map_or(SearchRequestId(0), |s| s.request_id);
        self.spawn_covers(request_id, provider_id, provider_name, fetch);
    }

    /// Обложки записей, сохранённых до того, как докачалась их миниатюра. Ядро пишет их в БД
    /// (`Db::set_recording_cover` с [`storage::SEARCH_COVER_SOURCE`]) и рассылает `CoverUpdated`.
    pub fn take_promoted_covers(&mut self) -> Vec<(RecordingId, CoverKey)> {
        std::mem::take(&mut self.promoted_ready)
    }

    /// Каталог обложек: туда складываются миниатюры обложек сетевых результатов.
    pub fn set_covers_dir(&mut self, dir: &Path) {
        self.cover_store = CoverStore::new(dir).ok();
    }

    /// Текущий набор построенных источников (после старта и после каждого изменения настроек).
    pub fn set_sources(&mut self, sources: Vec<ActiveSource>) {
        self.sources = sources;
    }

    /// Источники для поиска замены загрузки: все включённые, кроме источника с ключом `exclude`.
    pub fn substitute_sources(&self, exclude: &str) -> Vec<ActiveSource> {
        self.sources.iter().filter(|s| provider_key(&s.provider_id) != exclude).cloned().collect()
    }

    /// Источник с ключом `key` включён и построен.
    pub fn source_enabled(&self, key: &str) -> bool {
        self.sources.iter().any(|s| provider_key(&s.provider_id) == key)
    }

    /// Прикрепляет найденный трек другого источника к записи как ещё одну копию (замена для загрузки).
    /// Уже сохранённая копия с тем же провайдером и внешним id возвращается как есть.
    pub fn attach_remote(
        &mut self,
        db: &mut Db,
        recording: RecordingId,
        track: RemoteTrack,
        provider_id: ProviderId,
        provider_name: String,
    ) -> anyhow::Result<CandidateId> {
        if let Some((candidate, _)) = db.candidate_by_external(&provider_key(&provider_id), &track.remote_id)? {
            return Ok(candidate);
        }
        let cand = RemoteCand { id: 0, provider_id, provider_name, track, persisted: None };
        let promoted = db.promote_remote(Some(recording), None, std::slice::from_ref(&new_candidate(&cand)))?;
        promoted.candidates.first().copied().ok_or_else(|| anyhow!(tr("кандидат не сохранён")))
    }

    /// `CancelSearch`: результаты этой выдачи больше не принимаются.
    pub fn cancel(&mut self, request_id: SearchRequestId) {
        if let Some(slot) = self.slot_of(request_id) {
            self.stop_search(slot);
        }
    }

    fn slot_of(&self, request_id: SearchRequestId) -> Option<usize> {
        self.sessions.iter().position(|s| s.as_ref().is_some_and(|s| s.request_id == request_id))
    }

    /// Забывает выдачу и прерывает её запросы: иначе при наборе текста копились бы процессы yt-dlp.
    fn stop_search(&mut self, slot: usize) {
        if let Some(session) = self.sessions[slot].take() {
            session.cancel.store(true, Ordering::SeqCst);
        }
    }

    /// Поиск вариантов для строки отчёта импорта: все источники, основной поиск не прерывается.
    pub fn start_match_search(&mut self, db: &Db, request_id: SearchRequestId, query: &str) -> Vec<CoreEvent> {
        self.start_in(MATCHES, db, request_id, query, None, false)
    }

    /// Повтор одного источника в той же выдаче («не ответил — повторить»).
    pub fn retry_source(&mut self, request_id: SearchRequestId, provider_id: ProviderId) -> Vec<CoreEvent> {
        let Some(slot) = self.slot_of(request_id) else { return Vec::new() };
        let active = self.sources.iter().find(|s| s.provider_id == provider_id).cloned();
        let Some(session) = self.sessions[slot].as_mut() else { return Vec::new() };
        if session.pending.contains(&provider_id) {
            return Vec::new();
        }
        // Источник тем временем выключили: закрываем ожидание пустой пачкой.
        let Some(active) = active else {
            return vec![batch(request_id, provider_id, Vec::new(), session.pending.clone(), None)];
        };
        session.pending.push(provider_id);
        let (query, cancel) = (session.query.clone(), session.cancel.clone());
        self.spawn_remote(request_id, active, query, cancel);
        Vec::new()
    }

    /// `StartSearch`: возвращает события локальной выдачи и запускает удалённые запросы.
    pub fn start_search(
        &mut self,
        db: &Db,
        request_id: SearchRequestId,
        query: &str,
        provider_filter: Option<ProviderId>,
        local_only: bool,
    ) -> Vec<CoreEvent> {
        self.start_in(MAIN, db, request_id, query, provider_filter, local_only)
    }

    fn start_in(
        &mut self,
        slot: usize,
        db: &Db,
        request_id: SearchRequestId,
        query: &str,
        provider_filter: Option<ProviderId>,
        local_only: bool,
    ) -> Vec<CoreEvent> {
        self.stop_search(slot);
        // Локальные группы прошлой выдачи уже не нужны; временные живут до вытеснения.
        // Группы другой выдачи остаются: её строки ещё на экране.
        let kept: HashSet<i64> = self.sessions.iter().flatten().flat_map(|s| s.groups.iter().copied()).collect();
        self.groups.retain(|id, _| *id < 0 || kept.contains(id));
        self.cand_owner.retain(|_, owner| *owner < 0 || kept.contains(owner));

        let filter = provider_filter.as_ref();
        let include_local = filter.is_none_or(|p| *p == ProviderId::LocalLibrary);
        let remote: Vec<ActiveSource> = if local_only {
            Vec::new()
        } else {
            // «Все» — все включённые источники, сервисы адаптеров тоже.
            self.sources
                .iter()
                .filter(|s| filter.is_none_or(|p| *p == s.provider_id))
                .cloned()
                .collect()
        };
        let mut session = Session::new(request_id, query);
        session.pending = remote.iter().map(|s| s.provider_id.clone()).collect();

        let mut events = Vec::new();
        if include_local {
            let rows = match db.search(query, LOCAL_LIMIT) {
                Ok(rows) => self.local_rows(db, rows, &mut session),
                Err(e) => {
                    events.push(CoreEvent::Error { message: trf("Ошибка поиска: {}", &[&e]) });
                    Vec::new()
                }
            };
            events.push(batch(request_id, ProviderId::LocalLibrary, rows, session.pending.clone(), None));
        } else if session.pending.is_empty() {
            // Фильтр указывает на источник, которого нет или который выключен: закрываем выдачу пустой пачкой.
            let provider = provider_filter.unwrap_or(ProviderId::LocalLibrary);
            events.push(batch(request_id, provider, Vec::new(), Vec::new(), None));
        }

        for active in &remote {
            self.spawn_remote(request_id, active.clone(), query.to_owned(), session.cancel.clone());
        }
        self.sessions[slot] = Some(session);
        events
    }

    /// Ответ удалённого источника. Возвращает `SearchBatch` для этого провайдера (или пусто, если устарел).
    pub fn on_outcome(&mut self, db: &Db, outcome: RemoteOutcome) -> Vec<CoreEvent> {
        if !outcome.covers.is_empty() {
            return self.on_covers(outcome);
        }
        let Some(slot) = self.slot_of(outcome.request_id) else { return Vec::new() };
        let Some(mut session) = self.sessions[slot].take() else { return Vec::new() };
        let Some(pos) = session.pending.iter().position(|p| *p == outcome.provider_id) else {
            self.sessions[slot] = Some(session);
            return Vec::new();
        };
        session.pending.remove(pos);
        let (rows, warning) = match outcome.result {
            Ok(tracks) => {
                let (rows, fetch) = self.absorb(db, &mut session, tracks, &outcome.provider_id, &outcome.provider_name);
                self.spawn_covers(outcome.request_id, &outcome.provider_id, &outcome.provider_name, fetch);
                (rows, None)
            }
            Err(reason_code) => (
                Vec::new(),
                Some(SearchSourceWarning {
                    provider_id: outcome.provider_id.clone(),
                    provider_name: outcome.provider_name.clone(),
                    reason_code,
                }),
            ),
        };
        let event = batch(outcome.request_id, outcome.provider_id, rows, session.pending.clone(), warning);
        self.sessions[slot] = Some(session);
        vec![event]
    }

    /// Готовые обложки: запоминаем по URL и повторно отправляем затронутые строки текущей выдачи.
    fn on_covers(&mut self, outcome: RemoteOutcome) -> Vec<CoreEvent> {
        for (url, key) in &outcome.covers {
            self.cover_inflight.remove(url);
            if let Some(recs) = self.promoted_wait.remove(url)
                && let Some(k) = key
            {
                self.promoted_ready.extend(recs.into_iter().map(|rec| (rec, k.clone())));
            }
            match key {
                Some(k) => {
                    self.cover_cache.insert(url.clone(), k.clone());
                }
                None => {
                    self.cover_failed.insert(url.clone());
                }
            }
        }
        let mut events = Vec::new();
        // Обложка могла быть заказана прошлым поиском, а нужна текущему: применяем к открытым выдачам.
        let mut fresh: HashSet<i64> = HashSet::new();
        for session in self.sessions.iter().flatten() {
            let mut rows = Vec::new();
            for gid in &session.groups {
                let Some(group) = self.groups.get_mut(gid) else { continue };
                if group.cover_key.is_some() {
                    // запись есть в обеих выдачах, обложку только что получила через первую
                    if fresh.contains(gid) {
                        rows.push(row_for(group));
                    }
                    continue;
                }
                let found = group
                    .remotes
                    .iter()
                    .filter_map(|r| r.track.cover_url.as_ref())
                    .find_map(|u| self.cover_cache.get(u).cloned());
                if let Some(key) = found {
                    // сохранённая запись без обложки получает миниатюру и в БД
                    if *gid > 0 {
                        self.promoted_ready.push((RecordingId(*gid), key.clone()));
                    }
                    group.cover_key = Some(key);
                    fresh.insert(*gid);
                    rows.push(row_for(group));
                }
            }
            if !rows.is_empty() {
                let provider = outcome.provider_id.clone();
                events.push(batch(session.request_id, provider, rows, session.pending.clone(), None));
            }
        }
        events
    }

    /// Качает обложки в фоне (до [`COVER_WORKERS`] потоков) и присылает готовые пачками.
    fn spawn_covers(&mut self, request_id: SearchRequestId, provider_id: &ProviderId, name: &str, urls: Vec<String>) {
        if urls.is_empty() {
            return;
        }
        let Some(store) = self.cover_store.clone() else {
            for u in &urls {
                self.cover_inflight.remove(u);
            }
            return;
        };
        let http = self.http.get_or_insert_with(Http::new).clone();
        let post = self.post.clone();
        let (provider_id, name) = (provider_id.clone(), name.to_owned());
        let spawned = thread::Builder::new().name("remote-covers".into()).spawn(move || {
            let total = urls.len();
            let queue = Arc::new(Mutex::new(urls.into_iter().collect::<VecDeque<String>>()));
            let (tx, rx) = mpsc::channel::<(String, Option<CoverKey>)>();
            for _ in 0..COVER_WORKERS.min(total) {
                let (queue, tx, store, http) = (queue.clone(), tx.clone(), store.clone(), http.clone());
                let _ = thread::Builder::new().name("remote-cover-get".into()).spawn(move || {
                    loop {
                        let next = queue.lock().ok().and_then(|mut q| q.pop_front());
                        let Some(url) = next else { break };
                        let key = fetch_cover(&http, &store, &url);
                        if tx.send((url, key)).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(tx);
            let flush = |acc: &mut Vec<(String, Option<CoverKey>)>| {
                if !acc.is_empty() {
                    post(RemoteOutcome {
                        request_id,
                        provider_id: provider_id.clone(),
                        provider_name: name.clone(),
                        result: Ok(Vec::new()),
                        covers: std::mem::take(acc),
                    });
                }
            };
            let mut acc = Vec::new();
            let mut last = Instant::now();
            loop {
                match rx.recv_timeout(COVER_FLUSH) {
                    Ok(item) => acc.push(item),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                if last.elapsed() >= COVER_FLUSH {
                    flush(&mut acc);
                    last = Instant::now();
                }
            }
            flush(&mut acc);
        });
        if let Err(e) = spawned {
            log::warn!("загрузка обложек не запущена: {e}");
        }
    }

    /// Название и исполнитель записи из выдачи поиска (временной или сохранённой в этой сессии).
    /// Нужны радио, когда затравка — трек без записи в фонотеке.
    pub fn recording_title_artist(&self, id: RecordingId) -> Option<(String, String)> {
        let rid = self.persistent_rec(id);
        self.groups.get(&rid.0).map(|g| (g.title.clone(), g.artist.clone()))
    }

    /// Возвращает запись для показа: `SearchRecordingRow` строится по текущему состоянию группы.
    /// Детали записи (`GetRecordingDetails`) для локальной, временной или сохранённой записи.
    pub fn recording_details(&self, db: &Db, id: RecordingId) -> CoreEvent {
        let rid = self.persistent_rec(id);
        let mut candidates = Vec::new();
        let mut has_lyrics = false;
        if rid.0 > 0 {
            match db.candidate_rows_for_recording(rid) {
                Ok(rows) => candidates.extend(rows.iter().map(|r| details_from_row(db, r))),
                Err(e) => log::warn!("кандидаты записи не прочитаны: {e}"),
            }
            has_lyrics = db
                .lyrics_get(rid)
                .ok()
                .flatten()
                .is_some_and(|l| l.plain.is_some() || l.synced.is_some() || l.instrumental);
        }
        if let Some(group) = self.groups.get(&rid.0) {
            for c in &group.remotes {
                if !self.alias_cand.contains_key(&c.id) {
                    candidates.push(details_transient(c, rid));
                }
            }
        }
        CoreEvent::RecordingDetailsLoaded { recording_id: id, candidates, has_lyrics }
    }

    /// Детали кандидата (`GetCandidateDetails`). `None`, если кандидата нет в памяти и в БД.
    pub fn candidate_details(&self, db: &Db, id: CandidateId) -> Option<CandidateDetails> {
        if let Some(p) = self.persistent_cand(id) {
            return db.candidate_row(p).ok().flatten().map(|r| details_from_row(db, &r));
        }
        let owner = *self.cand_owner.get(&id.0)?;
        let remote = self.find_remote(owner, id.0)?;
        Some(details_transient(remote, RecordingId(owner)))
    }

    /// Сохраняет временную запись и её удалённых кандидатов в БД. Возвращает постоянный id записи
    /// и событие `RecordingPromoted` (пусто, если запись уже постоянная).
    pub fn promote_recording(&mut self, db: &mut Db, id: RecordingId) -> anyhow::Result<(RecordingId, Vec<CoreEvent>)> {
        if id.0 > 0 {
            return Ok((id, Vec::new()));
        }
        if let Some(&persistent) = self.alias_rec.get(&id.0) {
            return Ok((persistent, Vec::new()));
        }
        let group = self.groups.get(&id.0).ok_or_else(|| anyhow!(tr("временная запись не найдена")))?;
        if group.remotes.is_empty() {
            bail!(tr("у временной записи нет источников"));
        }
        let recording = NewRemoteRecording {
            title: group.title.clone(),
            artist: group.artist.clone(),
            album: group.album.clone(),
            version_tag: group.version_tag.clone(),
            duration_ms: group.duration_ms,
            isrc: group.isrc.clone(),
            origin: format!("remote:{}", provider_key(&group.remotes[0].provider_id)),
        };
        let candidates: Vec<NewRemoteCandidate> = group.remotes.iter().map(new_candidate).collect();
        let transient_ids: Vec<i64> = group.remotes.iter().map(|c| c.id).collect();
        // Миниатюра из выдачи: уже скачанная или URL, по которому её ещё качают или надо скачать.
        let urls: Vec<String> = group.remotes.iter().filter_map(|r| r.track.cover_url.clone()).collect();
        let cover = group.cover_key.clone().or_else(|| urls.iter().find_map(|u| self.cover_cache.get(u).cloned()));
        let provider = (group.remotes[0].provider_id.clone(), group.remotes[0].provider_name.clone());
        let promoted = db.promote_remote(None, Some(&recording), &candidates)?;
        let persistent = promoted.recording_id;

        let mut map = Vec::with_capacity(transient_ids.len());
        for (tid, pid) in transient_ids.into_iter().zip(promoted.candidates.iter().copied()) {
            self.alias_cand.insert(tid, pid);
            map.push((CandidateId(tid), pid));
        }
        self.alias_rec.insert(id.0, persistent);
        self.remove_group(id.0);
        let mut events = vec![CoreEvent::RecordingPromoted {
            transient_recording_id: id,
            persistent_recording_id: persistent,
            candidate_id_map: map,
        }];
        // Обложка строки поиска переходит к сохранённой записи: иначе плеер, очередь и плейлисты
        // показывают заглушку (сетевое обогащение для роликов часто ничего не находит).
        match cover {
            Some(key) => match db.set_recording_cover(persistent, &key.0, 0, storage::SEARCH_COVER_SOURCE) {
                Ok(true) => events.push(CoreEvent::Library(LibraryEvent::CoverUpdated {
                    recording_id: persistent,
                    cover_key: key.0,
                })),
                Ok(false) => {}
                Err(e) => log::warn!("обложка из выдачи не сохранена: {e}"),
            },
            None => {
                if let Some(url) = urls.into_iter().find(|u| !self.cover_failed.contains(u)) {
                    self.promoted_wait.entry(url.clone()).or_default().push(persistent);
                    // строка была ниже первых `COVER_ROWS` — миниатюру ещё никто не качал
                    if !self.cover_inflight.contains(&url)
                        && let Some(request_id) = self.sessions.iter().flatten().next().map(|s| s.request_id)
                    {
                        self.cover_inflight.insert(url.clone());
                        self.spawn_covers(request_id, &provider.0, &provider.1, vec![url]);
                    }
                }
            }
        }
        Ok((persistent, events))
    }

    /// Сохраняет временного кандидата. Если он принадлежит временной записи, продвигается вся
    /// запись (все её кандидаты). Если кандидат привязан к локальной записи, в БД попадает только он.
    /// Возвращает постоянные id записи и кандидата и событие `RecordingPromoted`.
    pub fn promote_candidate(
        &mut self,
        db: &mut Db,
        id: CandidateId,
    ) -> anyhow::Result<(RecordingId, CandidateId, Vec<CoreEvent>)> {
        if id.0 > 0 {
            let row = db.candidate_row(id)?.ok_or_else(|| anyhow!(tr("кандидат не найден")))?;
            return Ok((row.recording_id, id, Vec::new()));
        }
        if let Some(&persistent) = self.alias_cand.get(&id.0) {
            let row = db.candidate_row(persistent)?.ok_or_else(|| anyhow!(tr("кандидат не найден")))?;
            return Ok((row.recording_id, persistent, Vec::new()));
        }
        let owner = *self.cand_owner.get(&id.0).ok_or_else(|| anyhow!(tr("кандидат не найден")))?;
        if owner < 0 {
            let (recording, events) = self.promote_recording(db, RecordingId(owner))?;
            let candidate = *self.alias_cand.get(&id.0).ok_or_else(|| anyhow!(tr("кандидат не сохранён")))?;
            return Ok((recording, candidate, events));
        }
        // Локальная запись: в БД добавляется только этот удалённый кандидат.
        let remote = self.find_remote(owner, id.0).ok_or_else(|| anyhow!(tr("кандидат не найден")))?;
        let new = new_candidate(remote);
        let promoted = db.promote_remote(Some(RecordingId(owner)), None, std::slice::from_ref(&new))?;
        // Одного нового кандидата БД обязана вернуть; при пустом ответе — ошибка, а не паника.
        let candidate = promoted.candidates.first().copied().ok_or_else(|| anyhow!(tr("кандидат не сохранён")))?;
        self.alias_cand.insert(id.0, candidate);
        let event = CoreEvent::RecordingPromoted {
            transient_recording_id: RecordingId(owner),
            persistent_recording_id: RecordingId(owner),
            candidate_id_map: vec![(id, candidate)],
        };
        Ok((RecordingId(owner), candidate, vec![event]))
    }

    /// Для загрузок: `DownloadSpec` кандидата и его провайдер.
    ///
    /// - `candidate_id > 0` — сохранённый удалённый кандидат; провайдер и `remote_id` берутся из БД.
    /// - `candidate_id < 0` — временный (или уже продвинутый, тогда используется его постоянная копия).
    /// - `for_download = true` вызывает `Source::resolve_download`, иначе `Source::resolve_stream`.
    ///
    /// Ошибка: кандидат локальный или неизвестный; источник выключен или не настроен;
    /// источник отказал (лицензия, `actions`).
    /// Для сохранённого кандидата `RemoteTrack.actions` восстанавливаются из флагов БД:
    /// `download = download_allowed`, `stream = stream_allowed`.
    pub fn resolve_spec(
        &self,
        db: &Db,
        candidate_id: CandidateId,
        for_download: bool,
    ) -> anyhow::Result<(DownloadSpec, ProviderId)> {
        self.resolve_job(db, candidate_id, for_download)?.run()
    }

    /// Быстрая часть [`Self::resolve_spec`] (без сети): что и у какого источника спрашивать.
    /// Медленную часть ([`ResolveJob::run`] — адаптер может минуту качать файл) ядро выполняет
    /// в отдельном потоке, чтобы не стоять.
    pub fn resolve_job(&self, db: &Db, candidate_id: CandidateId, for_download: bool) -> anyhow::Result<ResolveJob> {
        let (track, provider_id) = match self.persistent_cand(candidate_id) {
            Some(persistent) => {
                let row = db.candidate_row(persistent)?.ok_or_else(|| anyhow!(tr("кандидат не найден")))?;
                if row.provider_key == "local" {
                    bail!(tr("локальный файл не загружается из источника"));
                }
                let provider_id = parse_provider_key(&row.provider_key)
                    .ok_or_else(|| anyhow!(tr("неизвестный провайдер кандидата")))?;
                (track_from_row(&row)?, provider_id)
            }
            None => {
                let owner = *self.cand_owner.get(&candidate_id.0).ok_or_else(|| anyhow!(tr("кандидат не найден")))?;
                let remote = self.find_remote(owner, candidate_id.0).ok_or_else(|| anyhow!(tr("кандидат не найден")))?;
                (remote.track.clone(), remote.provider_id.clone())
            }
        };
        let active = self
            .sources
            .iter()
            .find(|s| s.provider_id == provider_id)
            .ok_or_else(|| anyhow!(tr("источник выключен или не настроен")))?;
        Ok(ResolveJob { track, source: active.source.clone(), provider_id, for_download, cancel: Arc::default() })
    }

    // ------------------------------------------------------------------ выдача

    /// Строки локальной выдачи. Каждая запись становится группой (`id > 0`), чтобы удалённые копии
    /// можно было к ней присоединить.
    fn local_rows(&mut self, db: &Db, rows: Vec<LibraryTrackRow>, session: &mut Session) -> Vec<SearchRecordingRow> {
        let mut out = Vec::with_capacity(rows.len());
        // ISRC всех записей одним запросом, а не запросом на строку.
        let ids: Vec<RecordingId> = rows.iter().map(|t| t.recording_id).collect();
        let mut metas = db.recording_metas(&ids).unwrap_or_default();
        for t in rows {
            let isrc = metas.remove(&t.recording_id).and_then(|m| m.isrc);
            let duration = t.duration_ms.map(u64::from);
            let group = Group {
                id: t.recording_id.0,
                title: t.title.clone(),
                artist: t.artist.clone(),
                album: t.album.clone(),
                version_tag: version_label(&t.title),
                duration_ms: t.duration_ms,
                isrc: isrc.clone(),
                query: TrackQuery { title: t.title.clone(), artist: t.artist.clone(), duration_ms: duration, isrc },
                tags: penalised_tags(&t.title),
                cover_key: t.cover_key.clone(),
                is_favorite: t.is_favorite,
                origin_label: tr("Теги файла"),
                local: Some(t.candidate_id),
                remotes: Vec::new(),
                cached: false,
            };
            let mut group = group;
            // Эту запись уже показывает другая выдача: найденные ею копии остаются.
            if let Some(prev) = self.groups.remove(&group.id) {
                group.remotes = prev.remotes;
                group.cached = prev.cached;
            }
            out.push(row_for(&group));
            session.groups.push(group.id);
            self.groups.insert(group.id, group);
        }
        out
    }

    /// Раскладывает треки источника по группам и возвращает строки затронутых групп.
    fn absorb(
        &mut self,
        db: &Db,
        session: &mut Session,
        tracks: Vec<RemoteTrack>,
        provider_id: &ProviderId,
        provider_name: &str,
    ) -> (Vec<SearchRecordingRow>, Vec<String>) {
        let mut touched: Vec<i64> = Vec::new();
        let key = provider_key(provider_id);
        for track in tracks {
            // Копия уже сохранена (скачивали, ставили в очередь): показываем её постоянную запись.
            let saved = db.candidate_by_external(&key, &track.remote_id).ok().flatten();
            let gid = match saved {
                Some((candidate, recording)) => {
                    let cached = db
                        .cached_asset_get(candidate)
                        .ok()
                        .flatten()
                        .is_some_and(|a| matches!(a.status, CacheStatus::Ready));
                    let favorite = db.is_favorite(recording).unwrap_or(false);
                    self.place_saved(session, track, provider_id, provider_name, candidate, recording, cached, favorite)
                }
                None => self.place(session, track, provider_id, provider_name),
            };
            if !touched.contains(&gid) {
                touched.push(gid);
            }
        }
        // Обложки первых строк: уже скачанные подставляем сразу, остальные отдаём на загрузку.
        let mut fetch: Vec<String> = Vec::new();
        for gid in touched.iter().take(COVER_ROWS) {
            let Some(group) = self.groups.get_mut(gid) else { continue };
            if group.cover_key.is_some() {
                continue;
            }
            let Some(url) = group.remotes.iter().find_map(|r| r.track.cover_url.clone()) else { continue };
            if let Some(key) = self.cover_cache.get(&url) {
                if *gid > 0 {
                    self.promoted_ready.push((RecordingId(*gid), key.clone()));
                }
                group.cover_key = Some(key.clone());
            } else if !self.cover_failed.contains(&url) && self.cover_inflight.insert(url.clone()) {
                fetch.push(url);
            }
        }
        let rows = touched.iter().filter_map(|gid| self.groups.get(gid)).map(row_for).collect();
        (rows, fetch)
    }

    /// Присоединяет трек к группе выдачи с вердиктом `Auto` и той же меткой версии; иначе создаёт
    /// временную запись. Возвращает id группы.
    fn place(&mut self, session: &mut Session, track: RemoteTrack, provider_id: &ProviderId, provider_name: &str) -> i64 {
        let cand = Candidate {
            title: track.title.clone(),
            artist: track.artist.clone(),
            duration_ms: track.duration_ms,
            isrc: track.isrc.clone(),
        };
        let tags = penalised_tags(&track.title);
        let found = session.groups.iter().copied().find(|gid| {
            self.groups.get(gid).is_some_and(|g| {
                g.tags == tags && evaluate(&g.query, &cand).verdict == Verdict::Auto
            })
        });
        let cand_id = self.alloc();
        let remote = RemoteCand {
            id: cand_id,
            provider_id: provider_id.clone(),
            provider_name: provider_name.to_owned(),
            track,
            persisted: None,
        };
        match found {
            Some(gid) => {
                if let Some(group) = self.groups.get_mut(&gid) {
                    group.remotes.push(remote);
                }
                self.cand_owner.insert(cand_id, gid);
                gid
            }
            None => {
                let gid = self.alloc();
                let group = transient_group(gid, remote);
                self.groups.insert(gid, group);
                session.groups.push(gid);
                self.cand_owner.insert(cand_id, gid);
                self.transient_groups += 1;
                self.prune();
                gid
            }
        }
    }

    /// Сохранённая копия: группа с id постоянной записи (у локальной записи — её же группа).
    /// Временный id кандидата сразу связан с постоянным, так что «Играть»/«Скачать» берут сохранённую копию.
    #[allow(clippy::too_many_arguments)]
    fn place_saved(
        &mut self,
        session: &mut Session,
        track: RemoteTrack,
        provider_id: &ProviderId,
        provider_name: &str,
        candidate: CandidateId,
        recording: RecordingId,
        cached: bool,
        favorite: bool,
    ) -> i64 {
        let cand_id = self.alloc();
        let remote = RemoteCand {
            id: cand_id,
            provider_id: provider_id.clone(),
            provider_name: provider_name.to_owned(),
            track,
            persisted: Some(candidate),
        };
        let gid = recording.0;
        self.alias_cand.insert(cand_id, candidate);
        self.cand_owner.insert(cand_id, gid);
        match self.groups.get_mut(&gid) {
            Some(group) => {
                if !group.remotes.iter().any(|r| r.persisted == Some(candidate)) {
                    // Скачанная копия — первой: `row_for` для «офлайн» берёт первую сохранённую.
                    if cached && !group.cached {
                        group.remotes.insert(0, remote);
                    } else {
                        group.remotes.push(remote);
                    }
                }
                group.cached |= cached;
                // группу могла создать другая выдача
                if !session.groups.contains(&gid) {
                    session.groups.push(gid);
                }
            }
            None => {
                let mut group = transient_group(gid, remote);
                group.cached = cached;
                group.is_favorite = favorite;
                self.groups.insert(gid, group);
                session.groups.push(gid);
            }
        }
        gid
    }

    /// Новый отрицательный id (записи и кандидаты делят счётчик).
    fn alloc(&mut self) -> i64 {
        self.next_id -= 1;
        self.next_id
    }

    /// Вытесняет самые старые временные группы сверх предела.
    fn prune(&mut self) {
        while self.transient_groups > MAX_TRANSIENT_GROUPS {
            let Some(oldest) = self.groups.range(..0).next_back().map(|(id, _)| *id) else { break };
            self.remove_group(oldest);
        }
    }

    fn remove_group(&mut self, gid: i64) -> Option<Group> {
        let group = self.groups.remove(&gid)?;
        for c in &group.remotes {
            self.cand_owner.remove(&c.id);
        }
        if gid < 0 {
            self.transient_groups = self.transient_groups.saturating_sub(1);
        }
        Some(group)
    }

    fn find_remote(&self, owner: i64, cand_id: i64) -> Option<&RemoteCand> {
        self.groups.get(&owner)?.remotes.iter().find(|c| c.id == cand_id)
    }

    /// Постоянный id записи: после продвижения — новый, иначе тот же.
    fn persistent_rec(&self, id: RecordingId) -> RecordingId {
        self.alias_rec.get(&id.0).copied().unwrap_or(id)
    }

    /// Постоянный id кандидата; `None`, если кандидат пока только временный.
    fn persistent_cand(&self, id: CandidateId) -> Option<CandidateId> {
        if id.0 > 0 {
            return Some(id);
        }
        self.alias_cand.get(&id.0).copied()
    }

    fn spawn_remote(&self, request_id: SearchRequestId, active: ActiveSource, query: String, cancel: Arc<AtomicBool>) {
        let post = self.post.clone();
        let ActiveSource { provider_id, name, source } = active;
        let timeout = match provider_id {
            ProviderId::InternetArchive => self.timeout.max(IA_SEARCH_TIMEOUT),
            ProviderId::ExternalAdapter { .. } => self.timeout.max(ADAPTER_SEARCH_TIMEOUT),
            _ => self.timeout,
        };
        let fallback = (provider_id.clone(), name.clone());
        let spawned = thread::Builder::new().name("remote-search".into()).spawn(move || {
            let result = search_with_timeout(source, &query, timeout, &name, cancel);
            post(RemoteOutcome { request_id, provider_id, provider_name: name, result, covers: Vec::new() });
        });
        if let Err(e) = spawned {
            log::warn!("поиск в источнике не запущен: {e}");
            (self.post)(RemoteOutcome {
                request_id,
                provider_id: fallback.0,
                provider_name: fallback.1,
                result: Err(ReasonCode::NetworkError),
                covers: Vec::new(),
            });
        }
    }
}

/// Запрос к источнику с таймаутом; `cancel` прерывает его раньше (адаптер завершает процесс). Зависший запрос доработает в своём потоке и его ответ будет отброшен.
pub(crate) fn search_with_timeout(
    source: Arc<dyn Source>,
    query: &str,
    timeout: Duration,
    name: &str,
    cancel: Arc<AtomicBool>,
) -> Result<Vec<RemoteTrack>, ReasonCode> {
    let (tx, rx) = mpsc::channel();
    let query = query.to_owned();
    let flag = cancel.clone();
    let spawned = thread::Builder::new().name("remote-search-call".into()).spawn(move || {
        let _ = tx.send(source.search_cancellable(&query, SEARCH_LIMIT, &flag));
    });
    if spawned.is_err() {
        return Err(ReasonCode::NetworkError);
    }
    match rx.recv_timeout(timeout) {
        Ok(Ok(tracks)) => Ok(tracks),
        Ok(Err(e)) => {
            let reason = reason_for(&e);
            // прерван новым поиском — не ошибка источника
            if !cancel.load(Ordering::SeqCst) {
                log::warn!("источник {name}: поиск не удался ({reason:?}): {e}");
            }
            Err(reason)
        }
        Err(RecvTimeoutError::Timeout) => {
            log::warn!("источник {name}: таймаут поиска");
            Err(ReasonCode::NetworkTimeout)
        }
        Err(RecvTimeoutError::Disconnected) => Err(ReasonCode::NetworkError),
    }
}

/// Скачивает обложку по URL и кладёт миниатюры в хранилище. Ошибки не важны: строка останется с заглушкой.
pub(crate) fn fetch_cover(http: &Http, store: &CoverStore, url: &str) -> Option<CoverKey> {
    let bytes = http.get_image(url).ok().flatten()?;
    store.store(&bytes).ok().map(|(key, _accent)| key)
}

fn reason_for(e: &SourceError) -> ReasonCode {
    match e {
        SourceError::Http { status: 401 | 403, .. } => ReasonCode::AuthRequired,
        SourceError::Api { code: Some(40), .. } => ReasonCode::AuthRequired,
        _ => ReasonCode::NetworkError,
    }
}

fn batch(
    request_id: SearchRequestId,
    provider_id: ProviderId,
    rows: Vec<SearchRecordingRow>,
    pending: Vec<ProviderId>,
    warning: Option<SearchSourceWarning>,
) -> CoreEvent {
    CoreEvent::SearchBatch {
        request_id,
        provider_id,
        is_final_for_provider: true,
        all_providers_done: pending.is_empty(),
        pending,
        rows,
        warning,
    }
}

/// Строка выдачи по текущему состоянию группы.
fn row_for(g: &Group) -> SearchRecordingRow {
    let (badge, reason_code, next_action) = if g.local.is_some() {
        (AvailabilityBadge::LocalReady, ReasonCode::Ok, NextAction::PlayCached)
    } else if g.cached {
        (AvailabilityBadge::CachedReady, ReasonCode::Ok, NextAction::PlayCached)
    } else if g.remotes.iter().any(|r| r.track.actions.download || r.track.actions.stream) {
        (AvailabilityBadge::Downloadable, ReasonCode::Ok, NextAction::DownloadAndPlay)
    } else if g.remotes.iter().any(|r| r.track.actions.open_source_page) {
        (AvailabilityBadge::Unavailable, ReasonCode::SourceForbidsDownload, NextAction::OpenExternalSource)
    } else {
        (AvailabilityBadge::Unavailable, ReasonCode::SourceForbidsDownload, NextAction::None)
    };
    let preferred = g.local.or_else(|| {
        g.remotes
            .iter()
            .find(|r| g.cached && r.persisted.is_some())
            .or_else(|| g.remotes.iter().find(|r| r.track.actions.download))
            .or_else(|| g.remotes.iter().find(|r| r.track.actions.stream))
            .or(g.remotes.first())
            .map(|r| r.persisted.unwrap_or(CandidateId(r.id)))
    });
    let count = g.remotes.len() + usize::from(g.local.is_some());
    SearchRecordingRow {
        recording_id: RecordingId(g.id),
        preferred_candidate_id: preferred,
        candidate_count: u16::try_from(count).unwrap_or(u16::MAX),
        title: g.title.clone(),
        artist: g.artist.clone(),
        album: g.album.clone(),
        version_tag: g.version_tag.clone(),
        duration_ms: g.duration_ms,
        cover_key: g.cover_key.clone(),
        accent_rgb: 0,
        metadata_origin_label: g.origin_label.clone(),
        badge,
        reason_code,
        next_action,
        is_favorite: g.is_favorite,
    }
}

fn transient_group(gid: i64, remote: RemoteCand) -> Group {
    let t = &remote.track;
    Group {
        id: gid,
        title: t.title.clone(),
        artist: t.artist.clone(),
        album: t.album.clone().unwrap_or_default(),
        version_tag: version_label(&t.title),
        duration_ms: t.duration_ms.and_then(|d| u32::try_from(d).ok()),
        isrc: t.isrc.clone(),
        query: TrackQuery {
            title: t.title.clone(),
            artist: t.artist.clone(),
            duration_ms: t.duration_ms,
            isrc: t.isrc.clone(),
        },
        tags: penalised_tags(&t.title),
        cover_key: None,
        is_favorite: false,
        origin_label: remote.provider_name.clone(),
        local: None,
        remotes: vec![remote],
        cached: false,
    }
}

/// Метки версии, которые учитывает сопоставление. Remaster не различает записи (как в `metadata`).
fn penalised_tags(title: &str) -> Vec<VersionTag> {
    version_tags(title).into_iter().filter(|t| *t != VersionTag::Remaster).collect()
}

/// Метка версии для показа: первая найденная (например, «Live», «Radio Edit»), иначе пусто.
fn version_label(title: &str) -> String {
    version_tags(title).first().map_or_else(String::new, |t| version_name(*t).to_owned())
}

fn version_name(tag: VersionTag) -> &'static str {
    match tag {
        VersionTag::Live => "Live",
        VersionTag::Remix => "Remix",
        VersionTag::Acoustic => "Acoustic",
        VersionTag::RadioEdit => "Radio Edit",
        VersionTag::Remaster => "Remaster",
        VersionTag::Instrumental => "Instrumental",
        VersionTag::Extended => "Extended",
        VersionTag::Demo => "Demo",
        VersionTag::Karaoke => "Karaoke",
        VersionTag::Cover => "Cover",
    }
}

fn new_candidate(c: &RemoteCand) -> NewRemoteCandidate {
    let t = &c.track;
    let key = provider_key(&c.provider_id);
    NewRemoteCandidate {
        origin: format!("remote:{key}"),
        provider_key: key,
        provider_name: c.provider_name.clone(),
        external_id: t.remote_id.clone(),
        codec: t.format.clone(),
        bitrate_kbps: t.bitrate_kbps,
        license_url: t.license.url.clone(),
        license_label: t.license.name.clone(),
        download_allowed: t.actions.download,
        stream_allowed: t.actions.stream,
        external_url: t.page_url.clone(),
    }
}

/// Восстанавливает `RemoteTrack` для resolve по строке БД. Поля для показа остаются пустыми.
fn track_from_row(row: &CandidateRow) -> anyhow::Result<RemoteTrack> {
    let provider = match parse_provider_key(&row.provider_key) {
        Some(ProviderId::OpenSubsonic { .. }) => ProviderKind::Subsonic,
        Some(ProviderId::Jamendo) => ProviderKind::Jamendo,
        Some(ProviderId::InternetArchive) => ProviderKind::InternetArchive,
        Some(ProviderId::Audius) => ProviderKind::Audius,
        Some(ProviderId::ExternalAdapter { .. }) => ProviderKind::External,
        _ => bail!(tr("провайдер кандидата не поддерживает удалённую загрузку")),
    };
    Ok(RemoteTrack {
        provider,
        remote_id: row.external_id.clone(),
        title: String::new(),
        artist: String::new(),
        album: None,
        duration_ms: None,
        isrc: None,
        cover_url: None,
        format: row.codec.clone(),
        bitrate_kbps: row.bitrate_kbps,
        license: License {
            url: row.license_url.clone(),
            name: row.license_label.clone(),
            attribution: None,
        },
        actions: Actions {
            stream: row.stream_allowed,
            download: row.download_allowed,
            open_source_page: row.external_url.is_some(),
        },
        page_url: row.external_url.clone(),
    })
}

fn origin_for(pid: &ProviderId, provider_name: &str) -> MetadataOrigin {
    match pid {
        ProviderId::OpenSubsonic { server_id } => MetadataOrigin::OpenSubsonic {
            server_id: server_id.clone(),
            server_name: provider_name.to_owned(),
        },
        ProviderId::Jamendo => MetadataOrigin::Jamendo,
        ProviderId::InternetArchive => MetadataOrigin::InternetArchive,
        ProviderId::Audius => MetadataOrigin::Audius,
        ProviderId::ExternalAdapter { adapter_id } => MetadataOrigin::ExternalAdapter {
            adapter_id: adapter_id.clone(),
            display_name: provider_name.to_owned(),
        },
        // Локальные записи и импорт плейлистов сюда не попадают; значение безопасно по умолчанию.
        _ => MetadataOrigin::LocalFileTags,
    }
}

fn details_from_row(db: &Db, row: &CandidateRow) -> CandidateDetails {
    let is_local = row.provider_key == "local";
    let provider_id = parse_provider_key(&row.provider_key).unwrap_or(ProviderId::LocalLibrary);
    let cache = if is_local {
        None
    } else {
        db.cached_asset_get(row.candidate_id)
            .ok()
            .flatten()
            .filter(|a| matches!(a.status, CacheStatus::Ready))
    };
    let local_copy = if is_local {
        LocalCopyState::LocalLibrary { verified: true }
    } else {
        match &cache {
            Some(a) if matches!(a.tier, CacheTier::Pinned) => LocalCopyState::PinnedOffline {
                bytes: a.byte_size,
                verified_at: a.created_at_ms,
            },
            Some(a) => LocalCopyState::CachedEphemeral { bytes: a.byte_size, verified_at: a.created_at_ms },
            None => LocalCopyState::NotCached,
        }
    };
    let pinned = matches!(local_copy, LocalCopyState::PinnedOffline { .. });
    let cached = cache.is_some();
    let source_availability = if is_local {
        SourceAvailability::LocalDirect
    } else if row.download_allowed {
        SourceAvailability::Downloadable { expected_bytes: None, license_label: row.license_label.clone() }
    } else if row.stream_allowed {
        SourceAvailability::StreamOnly { license_label: row.license_label.clone() }
    } else {
        SourceAvailability::Unavailable {
            reason: ReasonCode::SourceForbidsDownload,
            next_action: if row.external_url.is_some() { NextAction::OpenExternalSource } else { NextAction::None },
        }
    };
    CandidateDetails {
        candidate_id: row.candidate_id,
        recording_id: row.recording_id,
        provider_display_name: row.provider_name.clone(),
        external_id: row.external_id.clone(),
        metadata_origin: origin_for(&provider_id, &row.provider_name),
        provider_id,
        codec: row.codec.clone(),
        bitrate_kbps: row.bitrate_kbps,
        sample_rate_hz: row.sample_rate_hz,
        license_label: row.license_label.clone(),
        source_availability,
        local_copy,
        allowed_actions: AllowedActions {
            can_play_now: is_local || cached,
            can_download_and_play: !is_local && !cached && row.download_allowed,
            can_stream_and_play: !is_local && !cached && row.stream_allowed,
            can_pin_offline: !is_local && row.download_allowed && !pinned,
            can_unpin_offline: pinned,
            can_open_external_url: row.external_url.is_some(),
            can_retry: false,
            can_locate_file: false,
        },
        external_url: row.external_url.clone(),
        local_path: row.local_path.clone(),
        diagnostic_detail: None,
    }
}

/// Детали временного кандидата: без локальной копии, действия по `RemoteTrack.actions`.
fn details_transient(c: &RemoteCand, recording_id: RecordingId) -> CandidateDetails {
    let t = &c.track;
    CandidateDetails {
        candidate_id: CandidateId(c.id),
        recording_id,
        provider_id: c.provider_id.clone(),
        provider_display_name: c.provider_name.clone(),
        external_id: t.remote_id.clone(),
        metadata_origin: origin_for(&c.provider_id, &c.provider_name),
        codec: t.format.clone(),
        bitrate_kbps: t.bitrate_kbps,
        sample_rate_hz: None,
        license_label: t.license.name.clone(),
        source_availability: if t.actions.download {
            SourceAvailability::Downloadable { expected_bytes: None, license_label: t.license.name.clone() }
        } else if t.actions.stream {
            SourceAvailability::StreamOnly { license_label: t.license.name.clone() }
        } else {
            SourceAvailability::Unavailable {
                reason: ReasonCode::SourceForbidsDownload,
                next_action: if t.page_url.is_some() { NextAction::OpenExternalSource } else { NextAction::None },
            }
        },
        local_copy: LocalCopyState::NotCached,
        allowed_actions: AllowedActions {
            can_play_now: false,
            can_download_and_play: t.actions.download,
            can_stream_and_play: t.actions.stream,
            can_pin_offline: t.actions.download,
            can_unpin_offline: false,
            can_open_external_url: t.page_url.is_some(),
            can_retry: false,
            can_locate_file: false,
        },
        external_url: t.page_url.clone(),
        local_path: None,
        diagnostic_detail: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_mismatch_keeps_live_separate_and_remaster_equal() {
        assert_ne!(penalised_tags("Song (Live)"), penalised_tags("Song"));
        assert_eq!(penalised_tags("Song - Remastered 2015"), penalised_tags("Song"));
        assert_eq!(version_label("Song (Radio Edit)"), "Radio Edit");
        assert_eq!(version_label("Live and Let Die"), "");
    }

    /// Обложку трека, записанного не из поиска, ещё никто не качает: отметка «в пути» не остаётся.
    #[test]
    fn registered_track_leaves_its_cover_to_be_fetched() {
        let db = Db::open_in_memory().unwrap();
        let mut r = RemoteSearch::new(Box::new(|_| {}), Duration::from_secs(1));
        let track = RemoteTrack {
            provider: sources::ProviderKind::External,
            remote_id: "1".into(),
            title: "Песня".into(),
            artist: "Группа".into(),
            album: None,
            duration_ms: Some(200_000),
            isrc: None,
            cover_url: Some("https://example.com/1.jpg".into()),
            format: None,
            bitrate_kbps: None,
            license: Default::default(),
            actions: sources::Actions { stream: true, download: true, open_source_page: true },
            page_url: None,
        };
        let id = ProviderId::ExternalAdapter { adapter_id: "x/deezer".into() };
        assert_eq!(r.register_tracks(&db, vec![track], &id, "Deezer", Vec::new()).len(), 1);
        assert!(r.cover_inflight.is_empty());
    }

    #[test]
    fn provider_keys_round_trip() {
        let ids = [
            ProviderId::LocalLibrary,
            ProviderId::OpenSubsonic { server_id: "abc".into() },
            ProviderId::Jamendo,
            ProviderId::InternetArchive,
            ProviderId::Audius,
            ProviderId::ExternalAdapter { adapter_id: "ytdlp/youtube".into() },
        ];
        for id in ids {
            assert_eq!(parse_provider_key(&provider_key(&id)), Some(id));
        }
    }
}
