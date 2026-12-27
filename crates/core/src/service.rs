//! CoreService — актор ядра.
//! Один поток владеет базой, очередью и плеером. UI шлёт `UiCommand`, получает `CoreEvent`.
//! Сканирование папок идёт в отдельном потоке и присылает треки пачками.

use core_model::i18n::{tr, trf};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use core_model::*;
use core_model::live::LiveFile;
use metadata::TrackQuery;
use providers::covers::CoverStore;
use providers::local::UNKNOWN_ARTIST;
use storage::{Db, LyricsRow, RecordingMeta};

use crate::enrich::{
    CoverFound, EnrichResult, Enricher, HttpSource, Job, JobKind, LyricsKind, LyricsQuery, LyricsSummary, MetadataSource,
    Want, SOURCE_LRCLIB, SOURCE_MANUAL, Snapshot, caa_cache_keys, cover_cache_keys, is_fresh, lyrics_cache_keys, title_artist_variants,
};
use crate::downloads::{
    DownloadDeps, Downloads, EPHEMERAL_LIMIT_KEY, FetchSpec, PendingPlay, TRANSFER_EMIT_INTERVAL, audio_cache_dir,
    is_in_flight, parse_limit,
};
use crate::adapters::{AdapterMsg, AdaptersRuntime};
use crate::queue::{Queue, QueueEntry};
use crate::remote_search::{RemoteOutcome, RemoteSearch, SEARCH_TIMEOUT};
use crate::sources_cfg::{ConfigSourceBuilder, CredentialStore, KeyringStore, SourceBuilder, SourcesRuntime, TestOutcome};
use transfer::{DbCacheIndex, TransferEvent};
use crate::replaygain::{parse_preamp_db, replay_gain_factor, sanitize_preamp_db};
use crate::account::{AccountMsg, AccountRuntime};
use crate::devices::{DevicesMsg, DevicesRuntime};
use crate::sync::{SyncMsg, SyncRuntime};
use crate::scrobble::{ScrobbleMsg, ScrobbleRuntime};

mod library;
mod lyrics;
use lyrics::KV_LYRICS_WORDS;
mod online;
mod playlists;
mod advice;
mod guides;
mod radio;
mod reactions;
mod shared;
mod song_radio;
mod smart;
mod stats;
mod devices;
mod handoff;
mod rooms;
mod home;
mod mixes;
mod wave;
mod substitute;
mod sync;
use library::LibraryState;
use online::OnlineMsg;
use radio::{RadioMsg, RadioState};
pub use mixes::MixCatalog;
use playlists::{ImportMsg, PlaylistState};

/// Порт плеера: ядро не знает о конкретном аудиодвижке (его подключает app).
pub trait PlayerPort: Send {
    /// Открывает трек и возвращает его `seq`. Все события плеера по этому треку несут тот же `seq`;
    /// события с другим `seq` (от прежнего трека) ядро отбрасывает.
    fn open(&mut self, path: &Path) -> anyhow::Result<u64>;
    fn play(&mut self) -> anyhow::Result<()>;
    fn pause(&mut self) -> anyhow::Result<()>;
    fn stop(&mut self) -> anyhow::Result<()>;
    fn seek(&mut self, position_ms: u64) -> anyhow::Result<()>;
    fn set_volume(&mut self, volume: f32);
    fn set_muted(&mut self, muted: bool);
    /// Линейный множитель трека (ReplayGain), 1.0 по умолчанию. Вызывается до `open`
    /// и при смене настроек ReplayGain. Адаптер без поддержки может не переопределять метод.
    fn set_track_gain(&mut self, _gain: f32) {}
    /// Эквалайзер. Адаптер без поддержки может не переопределять метод.
    fn set_equalizer(&mut self, _eq: &Equalizer) {}
    /// Подготовить `path` к беспрерывному переходу в конце текущего трека (`gain` — множитель
    /// ReplayGain). Адаптер сообщает переход событием `TrackChanged` с возвращённым здесь `seq`.
    /// По умолчанию ничего не делает и возвращает 0 (переход не будет сообщён).
    /// `crossfade_ms > 0` — переход кроссфейдом этой длины, 0 — беспрерывный.
    fn preload(&mut self, _path: &Path, _gain: f32, _crossfade_ms: u32) -> anyhow::Result<u64> {
        Ok(0)
    }
    /// Скорость воспроизведения с сохранением тона. Адаптер без поддержки может не переопределять.
    fn set_speed(&mut self, _speed: f32) {}
    /// Имена устройств вывода.
    fn output_devices(&mut self) -> anyhow::Result<Vec<String>> {
        Ok(Vec::new())
    }
    /// Устройство вывода по имени (`None` — системное по умолчанию).
    fn set_output_device(&mut self, _name: Option<String>) -> anyhow::Result<()> {
        Ok(())
    }
    /// Отменить подготовленный переход (см. `preload`). По умолчанию ничего не делает.
    fn clear_preload(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    /// Умеет ли адаптер играть ещё скачиваемый файл (`open_live`).
    fn supports_live(&self) -> bool {
        false
    }
    /// Открывает ещё скачиваемый файл (`.part`): чтение ждёт данные через `feed`.
    /// Адаптер без поддержки возвращает ошибку — тогда ядро ждёт полной загрузки.
    fn open_live(&mut self, _path: &Path, _feed: Arc<LiveFile>) -> anyhow::Result<u64> {
        Err(anyhow::anyhow!(tr("воспроизведение по мере загрузки не поддерживается")))
    }
}

/// Пределы скорости воспроизведения.
pub const SPEED_MIN: f32 = 0.5;
pub const SPEED_MAX: f32 = 2.0;
/// Предел кроссфейда, мс.
pub const CROSSFADE_MAX_MS: u32 = 12_000;
/// Сколько длится затухание перед срабатыванием таймера сна, мс.
pub const SLEEP_FADE_MS: u64 = 10_000;
/// Запас до края скачанной части, в пределах которого перемотка растущего файла запрещена, мс.
const LIVE_SEEK_MARGIN_MS: u64 = 3_000;

/// Таймер сна внутри ядра: момент остановки по часам ядра (`now_ms`) или «после трека».
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SleepPlan {
    At(u64),
    EndOfTrack,
}

fn sanitize_speed(speed: f32) -> f32 {
    if speed.is_finite() { speed.clamp(SPEED_MIN, SPEED_MAX) } else { 1.0 }
}

/// Громкость в пределах 0…1. Нечисловое значение (NaN, бесконечность) — прежняя громкость:
/// иначе NaN уйдёт в вывод звука и сохранится в базе.
fn sanitize_volume(volume: f32, previous: f32) -> f32 {
    if volume.is_finite() { volume.clamp(0.0, 1.0) } else { previous }
}

/// Прослушано не меньше 90 % трека. Защита от переполнения: длительность из тегов или
/// плеера может быть абсурдной, отрицательное прослушивание приводится к нулю.
fn listened_most_of(listened_ms: i64, duration_ms: u64) -> bool {
    let listened = listened_ms.max(0) as u64;
    listened.saturating_mul(10) >= duration_ms.saturating_mul(9)
}

/// Можно ли перематывать трек, который ещё скачивается.
///
/// Правило: назад — всегда, потому что отыгранная часть уже на диске. Вперёд — только в пределах
/// скачанного, а для перевода байтов во время нужны и размер файла, и длительность трека. Если
/// длительность неизвестна (у `.part` без заголовка её нет), вперёд нельзя: иначе перемотка
/// блокировалась бы до конца загрузки. Когда загрузка готова, перемотка свободна.
fn live_seek_ok(
    position_ms: u64,
    current_ms: u64,
    done: bool,
    written: u64,
    total: Option<u64>,
    duration_ms: Option<u64>,
) -> bool {
    if done || position_ms <= current_ms {
        return true;
    }
    let (Some(total), Some(duration)) = (total.filter(|t| *t > 0), duration_ms) else {
        return false;
    };
    let ready_ms = (u128::from(duration) * u128::from(written.min(total)) / u128::from(total)) as u64;
    position_ms.saturating_add(LIVE_SEEK_MARGIN_MS) <= ready_ms
}

/// Сколько ссылок для «Скачать всё» запрашивается у источников одновременно.
const BULK_RESOLVE_THREADS: usize = 2;

pub use core_model::live::LIVE_START_BYTES;

/// Трек, который играет из ещё скачиваемого файла.
struct LivePlay {
    transfer_id: TransferId,
    feed: Arc<LiveFile>,
}

/// Что открыть в плеере.
enum OpenTarget {
    File(String),
    Live(PathBuf, Arc<LiveFile>),
}

/// События плеера, переведённые адаптером в термины ядра. `seq` — трек, к которому относится
/// событие (см. `PlayerPort::open`).
#[derive(Clone, Debug)]
pub enum PlayerEvent {
    Playing { seq: u64, position_ms: u64, duration_ms: Option<u64> },
    Paused { seq: u64, position_ms: u64, no_device: bool },
    Position { seq: u64, position_ms: u64, duration_ms: Option<u64> },
    EndOfTrack { seq: u64 },
    /// Плеер беспрерывно перешёл на подготовленный трек (без нового `open`); `seq` — его трек.
    TrackChanged { seq: u64, duration_ms: Option<u64> },
    Error { seq: u64, message: String },
}

impl PlayerEvent {
    /// Трек, к которому относится событие (для `TrackChanged` — трек, на который перешёл плеер).
    fn seq(&self) -> u64 {
        match self {
            PlayerEvent::Playing { seq, .. }
            | PlayerEvent::Paused { seq, .. }
            | PlayerEvent::Position { seq, .. }
            | PlayerEvent::EndOfTrack { seq }
            | PlayerEvent::TrackChanged { seq, .. }
            | PlayerEvent::Error { seq, .. } => *seq,
        }
    }
}

pub struct CoreConfig {
    pub db_path: PathBuf,
    pub covers_dir: PathBuf,
}

enum Msg {
    Ui(UiCommand),
    Player(PlayerEvent),
    /// `epoch` — поколение сканирования (`scan_gen`): события отменённого или перезапущенного скана отбрасываются.
    ScanBatch { epoch: u64, root: String, tracks: Vec<ScannedTrack> },
    ScanRootDone { epoch: u64, root: String, seen: HashSet<String>, scanned: u32 },
    ScanFinished { epoch: u64, failed_roots: Vec<(String, String)>, broken: Vec<(String, String)> },
    /// Изменились файлы в папках фонотеки (наблюдатель `notify`).
    FsChanged,
    /// Результат выделенного потока обогащения.
    Enrich(EnrichResult),
    /// Событие менеджера загрузок (пересылает отдельный поток).
    Transfer(TransferEvent),
    /// Сверка аудиокеша при старте завершена.
    CacheReconciled,
    /// Ответ удалённого источника на поиск (рабочий поток поиска).
    Remote(RemoteOutcome),
    /// Результат проверки соединения с источником.
    SourceTest(TestOutcome),
    /// Потоки импорта плейлиста.
    Import(ImportMsg),
    /// Ответ потока вызова внешнего адаптера.
    Adapter(AdapterMsg),
    /// Источник ответил ссылкой (или файлом) для воспроизведения/фоновой загрузки (`spawn_resolve`).
    Resolved { purpose: ResolvePurpose, candidate: CandidateId, result: Result<FetchSpec, String> },
    /// Онлайн-данные исполнителя или релиза (`service/online.rs`).
    Online(OnlineMsg),
    /// Новые релизы для «Главной» (`service/home.rs`).
    Home(home::HomeMsg),
    /// Ответ рабочих потоков скробблинга (`scrobble.rs`).
    Scrobble(ScrobbleMsg),
    /// Ответ рабочих потоков аккаунта ZeroDB (`account.rs`).
    Account(AccountMsg),
    /// Событие канала устройств (`devices.rs`).
    Devices(DevicesMsg),
    /// Скачана обложка трека с другого устройства.
    RemoteCover { url: String, key: Option<CoverKey> },
    /// Найдена (или нет) замена треку переносимой очереди.
    HandoffCopy(handoff::CopyMsg),
    /// Событие канала комнаты (`rooms.rs`).
    Room(rooms::RoomMsg),
    /// Ответ рабочих потоков синхронизации коллекции (`sync.rs`).
    Sync(SyncMsg),
    /// Найдена (или нет) копия для записи «только метаданные» с другого устройства.
    CopyFound(sync::CopyMsg),
    /// Ответ рабочего потока радио (`service/radio.rs`).
    Radio(RadioMsg),
    /// Ответ рабочего потока «Моей волны» (`service/wave.rs`).
    Wave(wave::WaveMsg),
    /// Поиск замены для загрузки из источника «только слушать» (`service/substitute.rs`).
    Substitute(substitute::SubstituteMsg),
}

/// Лёгкий тег сообщения: хранится до `match` без аллокаций и `Debug`-форматирования событий плеера.
#[derive(Clone, Copy)]
enum MsgKind {
    Static(&'static str),
    Ui { buf: [u8; 48], len: u8 },
}

impl std::fmt::Display for MsgKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MsgKind::Static(s) => f.write_str(s),
            MsgKind::Ui { buf, len } => {
                let name = std::str::from_utf8(&buf[..usize::from(*len)]).unwrap_or("?");
                write!(f, "команда {name}")
            }
        }
    }
}

impl Msg {
    /// Лёгкий тег сообщения для лога о долгой обработке.
    fn kind_tag(&self) -> MsgKind {
        match self {
            Msg::Ui(cmd) => variant_name_tag(cmd),
            Msg::Player(e) => MsgKind::Static(match e {
                PlayerEvent::Playing { .. } => "плеер Playing",
                PlayerEvent::Paused { .. } => "плеер Paused",
                PlayerEvent::Position { .. } => "плеер Position",
                PlayerEvent::EndOfTrack { .. } => "плеер EndOfTrack",
                PlayerEvent::TrackChanged { .. } => "плеер TrackChanged",
                PlayerEvent::Error { .. } => "плеер Error",
            }),
            Msg::ScanBatch { .. } | Msg::ScanRootDone { .. } | Msg::ScanFinished { .. } => {
                MsgKind::Static("сканирование")
            }
            Msg::FsChanged => MsgKind::Static("изменения файлов"),
            Msg::Enrich(_) => MsgKind::Static("обложки и тексты"),
            Msg::Transfer(_) => MsgKind::Static("загрузки"),
            Msg::CacheReconciled => MsgKind::Static("сверка кеша"),
            Msg::Remote(_) => MsgKind::Static("поиск в источниках"),
            Msg::SourceTest(_) => MsgKind::Static("проверка источника"),
            Msg::Import(_) => MsgKind::Static("импорт"),
            Msg::Adapter(_) => MsgKind::Static("адаптер"),
            Msg::Resolved { .. } => MsgKind::Static("ссылка источника"),
            Msg::Online(_) => MsgKind::Static("онлайн-данные"),
            Msg::Home(_) => MsgKind::Static("главная"),
            Msg::Scrobble(_) => MsgKind::Static("скробблинг"),
            Msg::Account(_) => MsgKind::Static("аккаунт"),
            Msg::Devices(_) | Msg::RemoteCover { .. } | Msg::HandoffCopy(_) => MsgKind::Static("устройства"),
            Msg::Room(_) => MsgKind::Static("комната"),
            Msg::Sync(_) => MsgKind::Static("синхронизация"),
            Msg::CopyFound(_) => MsgKind::Static("копия записи"),
            Msg::Radio(_) => MsgKind::Static("радио"),
            Msg::Wave(_) => MsgKind::Static("волна"),
            Msg::Substitute(_) => MsgKind::Static("замена загрузки"),
        }
    }
}

/// Имя варианта из `Debug` в буфер на стеке без полей и аллокаций: запись обрывается на первом
/// символе после имени, поэтому большие команды не форматируются целиком.
fn variant_name_tag(value: &impl std::fmt::Debug) -> MsgKind {
    struct Buf {
        buf: [u8; 48],
        len: usize,
    }
    impl std::fmt::Write for Buf {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            for b in s.bytes() {
                if !(b.is_ascii_alphanumeric() || b == b'_') {
                    return Err(std::fmt::Error);
                }
                if self.len < self.buf.len() {
                    self.buf[self.len] = b;
                    self.len += 1;
                }
            }
            Ok(())
        }
    }
    let mut name = Buf { buf: [0; 48], len: 0 };
    let _ = std::fmt::Write::write_fmt(&mut name, format_args!("{value:?}"));
    MsgKind::Ui { buf: name.buf, len: name.len as u8 }
}

/// Расхождение позиции интерфейса со звуком, после которого позиция отправляется сразу, мс.
const POSITION_RESYNC_MS: u64 = 1_000;

/// Обработка сообщения дольше этого попадает в лог.
const SLOW_HANDLE: Duration = Duration::from_millis(500);

/// Зачем запрашивали ссылку у источника.
#[derive(Clone, Copy, Debug)]
enum ResolvePurpose {
    /// Воспроизведение вхождения; `generation` отсекает устаревшие ответы.
    Play { entry_id: QueueEntryId, generation: u64, prev_status: PlaybackStatus },
    /// Фоновая загрузка следующего трека.
    Prefetch { recording_id: RecordingId },
    /// Явная загрузка с закреплением офлайн («Скачать всё» в плейлисте).
    Download { recording_id: RecordingId },
    /// Загрузка одного трека по кнопке «Скачать»; закреплять ли — в `single_downloads`.
    Single { recording_id: RecordingId },
}

/// Воспроизведение, ждущее ответа источника (ссылки ещё нет, загрузка не поставлена).
#[derive(Clone, Copy, Debug)]
struct Resolving {
    entry_id: QueueEntryId,
    candidate: CandidateId,
    generation: u64,
    prev_status: PlaybackStatus,
    /// Своего запроса нет: ждём ответа уже идущей фоновой подкачки этого же кандидата.
    /// Адаптер SoundCloud качает файл сам, и два запроса одного трека мешали друг другу
    /// (`Unable to rename file`).
    via_prefetch: bool,
}

/// Ручка для UI и адаптера плеера.
#[derive(Clone)]
pub struct CoreHandle {
    tx: Sender<Msg>,
}

impl CoreHandle {
    pub fn send(&self, cmd: UiCommand) {
        let _ = self.tx.send(Msg::Ui(cmd));
    }
    /// Отправитель событий плеера (передаётся в адаптер аудиодвижка).
    pub fn player_sink(&self) -> impl Fn(PlayerEvent) + Send + Sync + 'static {
        let tx = self.tx.clone();
        move |e| {
            let _ = tx.send(Msg::Player(e));
        }
    }
}

pub type EventSink = Box<dyn Fn(CoreEvent) + Send>;

/// Запустить ядро в отдельном потоке с сетевыми источниками метаданных (`metadata` крейт).
pub fn spawn(
    config: CoreConfig,
    player: Box<dyn PlayerPort>,
    sink: EventSink,
) -> anyhow::Result<(CoreHandle, JoinHandle<()>)> {
    spawn_with_source(config, player, sink, Box::new(HttpSource::new()))
}

/// Как [`spawn`], но с произвольным источником обогащения (тесты подставляют фейк без сети).
pub fn spawn_with_source(
    config: CoreConfig,
    player: Box<dyn PlayerPort>,
    sink: EventSink,
    source: Box<dyn MetadataSource>,
) -> anyhow::Result<(CoreHandle, JoinHandle<()>)> {
    spawn_with_downloads(config, player, sink, source, DownloadDeps::system())
}

/// Как [`spawn_with_source`], но с заданными зависимостями загрузок (HTTP, резолвер, проверка файлов).
pub fn spawn_with_downloads(
    config: CoreConfig,
    player: Box<dyn PlayerPort>,
    sink: EventSink,
    source: Box<dyn MetadataSource>,
    deps: DownloadDeps,
) -> anyhow::Result<(CoreHandle, JoinHandle<()>)> {
    spawn_with_sources(config, player, sink, source, deps, SourcesOptions::system())
}

/// Внешние зависимости сетевых источников: хранилище паролей, построитель источников, таймаут поиска.
pub struct SourcesOptions {
    pub credentials: Arc<dyn CredentialStore>,
    pub builder: Arc<dyn SourceBuilder>,
    /// Срок ответа одного источника на поиск.
    pub search_timeout: Duration,
    /// Сервер синхронизации; `None` — облако ZeroDB (тесты подставляют сервер в памяти).
    pub sync_api: Option<Arc<dyn cloud::SyncApi>>,
    /// Каталог похожих исполнителей для миксов «Главной»; `None` — Deezer (тесты подставляют свой).
    pub mix_catalog: Option<Arc<dyn MixCatalog>>,
}

impl SourcesOptions {
    /// Боевые настройки: Диспетчер учётных данных Windows, реальные клиенты, таймаут 8 с.
    pub fn system() -> Self {
        Self {
            credentials: Arc::new(KeyringStore),
            builder: Arc::new(ConfigSourceBuilder),
            search_timeout: SEARCH_TIMEOUT,
            sync_api: None,
            mix_catalog: None,
        }
    }
}

/// Как [`spawn_with_downloads`], но с заданными настройками сетевых источников (тесты подменяют их).
pub fn spawn_with_sources(
    config: CoreConfig,
    player: Box<dyn PlayerPort>,
    sink: EventSink,
    source: Box<dyn MetadataSource>,
    deps: DownloadDeps,
    sources: SourcesOptions,
) -> anyhow::Result<(CoreHandle, JoinHandle<()>)> {
    if let Some(dir) = config.db_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let db = Db::open(&config.db_path).map_err(|e| anyhow::anyhow!("{e}"))?;
    // Проверяем каталог обложек сразу, чтобы ошибка была видна при старте.
    CoverStore::new(&config.covers_dir)?;
    let (tx, rx) = mpsc::channel();
    let handle = CoreHandle { tx: tx.clone() };
    let enrich_tx = tx.clone();
    let enricher = Enricher::start(
        source,
        config.covers_dir.clone(),
        Box::new(move |r| {
            let _ = enrich_tx.send(Msg::Enrich(r));
        }),
    )?;
    let limit = parse_limit(db.get_setting(EPHEMERAL_LIMIT_KEY).ok().flatten());
    let downloads = start_downloads(&config.db_path, limit, deps, &tx)?;
    let join = thread::Builder::new().name("core".into()).spawn(move || {
        let mut core = Core::new(db, config.covers_dir, player, sink, tx, enricher, downloads, sources);
        core.run(rx);
    })?;
    Ok((handle, join))
}

/// Менеджер загрузок и аудиокеша: события пересылаются ядру, сверка с диском идёт в фоне.
fn start_downloads(
    db_path: &Path,
    limit: u64,
    deps: DownloadDeps,
    core_tx: &Sender<Msg>,
) -> anyhow::Result<Downloads> {
    let (events_tx, events_rx) = mpsc::channel::<TransferEvent>();
    let forward = core_tx.clone();
    thread::Builder::new().name("transfer-events".into()).spawn(move || {
        for ev in events_rx {
            if forward.send(Msg::Transfer(ev)).is_err() {
                break;
            }
        }
    })?;
    let store = DbCacheIndex::new(Db::open(db_path).map_err(|e| anyhow::anyhow!("{e}"))?);
    let downloads = Downloads::new(Arc::new(store), audio_cache_dir(db_path), limit, deps, events_tx);
    let manager = downloads.manager();
    let reconciled = core_tx.clone();
    thread::Builder::new().name("cache-reconcile".into()).spawn(move || {
        match manager.reconcile() {
            Ok(report) => log::info!("сверка аудиокеша: {report:?}"),
            Err(e) => log::warn!("сверка аудиокеша не выполнена: {e}"),
        }
        let _ = reconciled.send(Msg::CacheReconciled);
    })?;
    Ok(downloads)
}

const SCAN_BATCH: usize = 256;
const PAGE_LIMIT_MAX: u32 = 20_000;
/// Тик ядра в простое: проверка папок, отправка прослушиваний, продление входа, синхронизация.
const IDLE_TICK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
/// Команда или состояние для другого устройства ждут долей секунды.
const HURRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);
/// Не чаще этого интервала присылаем списки фонотеки заново после определения названий.
const LIST_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(4);
/// Сколько последних прослушиваний присылает ядро в экран «История» (после записи и очистки).
pub const HISTORY_LIMIT: u32 = 500;

struct Core {
    db: Db,
    covers_dir: PathBuf,
    /// Общее хранилище для `RequestCover`: помнит ключи с полным набором миниатюр.
    cover_store: Option<CoverStore>,
    player: Box<dyn PlayerPort>,
    sink: EventSink,
    self_tx: Sender<Msg>,
    queue: Queue,
    revision: u64,
    started: Instant,
    status: PlaybackStatus,
    position_ms: u64,
    position_at_ms: u64,
    duration_ms: Option<u64>,
    volume: f32,
    muted: bool,
    /// Скорость воспроизведения (сохраняется в `playback.speed`).
    speed: f32,
    /// Кроссфейд, мс (`playback.crossfade_ms`).
    crossfade_ms: u32,
    /// Продолжать треки с места остановки (`playback.resume`).
    resume_playback: bool,
    /// Когда последний раз записывали место остановки во время игры, мс.
    resume_saved_at_ms: u64,
    /// Активный трек доигран до конца: его место остановки уже забыто и больше не пишется.
    resume_done: bool,
    /// Вхождение, которое «Играть» продолжает с места остановки (активный трек, открываемый
    /// кнопкой «Играть» после остановки или запуска программы). Любой другой запуск трека — с начала.
    resume_entry: Option<QueueEntryId>,
    /// Выбранное устройство вывода (`playback.output_device`).
    output_device: Option<String>,
    sleep_timer: Option<SleepPlan>,
    /// Таймер сна уже приглушил звук (громкость плеера ниже `volume`).
    sleep_fading: bool,
    replay_gain_mode: ReplayGainMode,
    replay_gain_preamp_db: f32,
    equalizer: Equalizer,
    ui_prefs: UiPrefs,
    error_reason: Option<ReasonCode>,
    minimized: bool,
    scan_cancel: Option<Arc<AtomicBool>>,
    /// Номер текущего сканирования: события прежних (отменённых) сканирований не применяются.
    scan_gen: u64,
    scan_totals: (u32, u32, u32, u32),
    /// Время начала прослушивания активного трека (для истории).
    /// Текущее прослушивание для истории (`record_history`).
    listen: Option<ListenSession>,
    /// Вхождение, подготовленное плеером (и множитель его ReplayGain).
    preloaded: Option<(QueueEntryId, f32)>,
    /// Трек только что открыт: следующий готовим после события плеера «играет». `preload` ждёт
    /// ответа движка (открыть файл, раскодировать начало) — на медленном диске это секунды,
    /// и всё это время ядро не видело бы, что звук уже идёт.
    preload_after_start: bool,
    /// `seq` трека, который ядро считает текущим: последний `open` или перешедший по `TrackChanged`.
    /// События плеера с другим `seq` устарели и отбрасываются.
    track_seq: Option<u64>,
    /// Предзагрузки, переданные плееру (вхождение, `seq`), по возрастанию `seq`. Нужны, чтобы
    /// сопоставить `TrackChanged` с вхождением; хранятся последние две, остальные уже не могут
    /// перейти.
    pending_preloads: VecDeque<(u64, QueueEntryId)>,
    /// Настройка `metadata.online`: разрешены ли запросы в сеть.
    online_metadata: bool,
    enricher: Enricher,
    /// Эпоха заданий обогащения; растёт при каждом переключении настройки.
    enrich_epoch: u64,
    /// Запись, для которой показан текст (текущий трек).
    lyrics_recording: Option<RecordingId>,
    /// Списки фонотеки надо прислать заново (после определения названий), см. `flush_library_lists`.
    lists_dirty: bool,
    lists_sent_at: Option<Instant>,
    /// Фоновый проход по библиотеке: номер прохода, курсор (последний обработанный id), состояние.
    bg_gen: u64,
    bg_cursor: i64,
    bg_running: bool,
    bg_done: bool,
    /// Загрузки и аудиокеш.
    downloads: Downloads,
    /// Воспроизведение удалённой записи, ждущее файла (см. `start_pending_play`).
    pending: Option<PendingPlay>,
    /// Воспроизведение, ждущее ссылки от источника (до `pending`).
    resolving: Option<Resolving>,
    /// Кандидаты, у которых идёт запрос фоновой подкачки следующего трека (`spawn_resolve`).
    prefetch_resolving: HashSet<CandidateId>,
    resolve_gen: u64,
    /// Поток, который по очереди спрашивает ссылки для явных загрузок (адаптер может отвечать
    /// минутами — ядро не ждёт). Создаётся при первой такой загрузке.
    bulk_resolver: Option<Sender<(CandidateId, ResolvePurpose, crate::remote_search::ResolveJob)>>,
    /// Кандидаты, отправленные в `bulk_resolver` и ещё не получившие ответ.
    /// Значение — флаг отмены запроса.
    bulk_pending: HashMap<CandidateId, Arc<AtomicBool>>,
    /// Отмена запроса ссылки для `resolving` (своего, не подкачки).
    play_cancel: Option<Arc<AtomicBool>>,
    /// Загрузки по кнопке «Скачать», ждущие ссылку источника; значение — закрепить офлайн.
    single_downloads: HashMap<CandidateId, bool>,
    /// Копии «только слушать», для которых сейчас ищется замена в других источниках.
    substituting: HashSet<CandidateId>,
    /// Пользователь нажал паузу, пока трек готовился: открыть его на паузе.
    pending_paused: bool,
    /// Трек играет из ещё скачиваемого файла (перемотка — после загрузки).
    live: Option<LivePlay>,
    /// Загрузка, для которой плеер отказался открывать `.part`: ждём полный файл.
    live_refused: Option<TransferId>,
    /// Настройка сетевых источников и их состояние.
    sources: SourcesRuntime,
    /// Единый поиск и временные записи (`remote_search`).
    remote: RemoteSearch,
    /// Плейлисты и импорт.
    playlists: PlaylistState,
    /// Внешние адаптеры и аккаунты в них.
    adapters: AdaptersRuntime,
    /// Онлайн-страница исполнителя: HTTP (с ограничением частоты) и уже скачанные обложки.
    online_http: metadata::Http,
    online_memo: crate::online::CoverMemo,
    /// Фонотека 1.4: слежение за папками, нечитаемые файлы.
    library: LibraryState,
    /// Скробблинг в ListenBrainz (1.5).
    scrobble: ScrobbleRuntime,
    /// Аккаунт ZeroDB (облако Supabase).
    account: AccountRuntime,
    /// Устройства аккаунта в сети.
    devices: DevicesRuntime,
    /// Трек активного чужого устройства, найденный у себя.
    elsewhere: devices::RemoteView,
    /// Перенос музыки с другого устройства сюда или отсюда.
    handoff: handoff::Handoffs,
    /// Комната «Слушать вместе».
    room: Option<rooms::Room>,
    room_gen: u64,
    /// Комнату открывают, а сессия ещё продлевается: код, ведущий ли, до каких пор ждать.
    room_wait: Option<(String, bool, std::time::Instant)>,
    /// Синхронизация коллекции через аккаунт ZeroDB.
    sync: SyncRuntime,
    /// Поиск копий для записей «только метаданные», пришедших синхронизацией.
    copy_search: sync::CopySearch,
    /// Радио 2.0: сессия бесконечной очереди (service/radio.rs).
    radio: RadioState,
    /// Память о реакциях на треки радио и волны (service/reactions.rs).
    reactions: reactions::Reactions,
    /// Радио песен YouTube Music: кеш ответов и предел запросов (service/song_radio.rs).
    song_radios: Arc<song_radio::SongRadios>,
    /// «Моя волна» (service/wave.rs).
    wave: wave::WaveRuntime,
    /// «Главная» 2.0: состояние загрузки новых релизов (service/home.rs).
    home: home::HomeRuntime,
    /// Миксы «Главной» (service/mixes.rs).
    mixes: mixes::MixRuntime,
    /// Каталог похожих исполнителей для миксов; `None` — Deezer.
    mix_catalog: Option<Arc<dyn MixCatalog>>,
}

impl Core {
    #[allow(clippy::too_many_arguments)]
    fn new(
        db: Db,
        covers_dir: PathBuf,
        player: Box<dyn PlayerPort>,
        sink: EventSink,
        self_tx: Sender<Msg>,
        enricher: Enricher,
        downloads: Downloads,
        options: SourcesOptions,
    ) -> Self {
        let test_tx = self_tx.clone();
        let account_credentials = Arc::clone(&options.credentials);
        let sources = SourcesRuntime::new(
            &db,
            options.credentials,
            options.builder,
            Box::new(move |outcome| {
                let _ = test_tx.send(Msg::SourceTest(outcome));
            }),
        );
        let search_tx = self_tx.clone();
        let mut remote = RemoteSearch::new(
            Box::new(move |outcome| {
                let _ = search_tx.send(Msg::Remote(outcome));
            }),
            options.search_timeout,
        );
        let adapter_tx = self_tx.clone();
        let adapters = AdaptersRuntime::new(
            &db,
            Box::new(move |msg| {
                let _ = adapter_tx.send(Msg::Adapter(msg));
            }),
        );
        remote.set_sources(sources.active.iter().cloned().chain(adapters.active()).collect());
        remote.set_covers_dir(&covers_dir);
        let mut queue = match db.load_queue() {
            Ok((items, active)) => Queue::restore(
                items
                    .into_iter()
                    .map(|(entry_id, recording_id, candidate_id)| QueueEntry { entry_id, recording_id, candidate_id })
                    .collect(),
                active,
            ),
            Err(e) => {
                log::warn!("очередь не загружена: {e}");
                Queue::new()
            }
        };
        if let Some(mode) = db.get_setting("playback.repeat").ok().flatten().and_then(|v| RepeatMode::from_setting(&v)) {
            queue.set_repeat(mode);
        }
        let volume = db
            .get_setting("playback.volume")
            .ok()
            .flatten()
            .and_then(|v| v.parse::<f32>().ok())
            .map_or(0.8f32, |v| sanitize_volume(v, 0.8));
        // Неизвестные или испорченные значения откатываются к умолчаниям.
        let setting = |key: &str| db.get_setting(key).ok().flatten();
        let replay_gain_mode = setting("playback.rg_mode")
            .and_then(|v| ReplayGainMode::from_setting(&v))
            .unwrap_or_default();
        let replay_gain_preamp_db = setting("playback.rg_preamp_db").and_then(|v| parse_preamp_db(&v)).unwrap_or(0.0);
        let equalizer = setting("playback.eq").and_then(|v| Equalizer::from_setting(&v)).unwrap_or_default();
        let ui_prefs = UiPrefs {
            theme: setting("ui.theme").and_then(|v| ThemeMode::from_setting(&v)).unwrap_or_default(),
            reduce_motion: setting("ui.reduce_motion").and_then(|v| parse_flag(&v)).unwrap_or(false),
            quick_menus: setting("ui.quick_menus").and_then(|v| parse_flag(&v)).unwrap_or(false),
            quick_select: setting("ui.quick_select").and_then(|v| parse_flag(&v)).unwrap_or(false),
            quick_sheet: setting("ui.quick_sheet").and_then(|v| parse_flag(&v)).unwrap_or(true),
            quick_dots: setting("ui.quick_dots").and_then(|v| parse_flag(&v)).unwrap_or(false),
            discord_presence: setting("ui.discord").and_then(|v| parse_flag(&v)).unwrap_or(true),
            check_updates: setting("ui.check_updates").and_then(|v| parse_flag(&v)).unwrap_or(true),
            playlist_add_top: setting("ui.playlist_add_top").and_then(|v| parse_flag(&v)).unwrap_or(false),
        };
        // Тексты, найденные до появления разметки по словам, один раз запрашиваются заново — каждый, когда
        // его песня заиграет. Свои тексты не трогаем.
        if setting(KV_LYRICS_WORDS).is_none() {
            match db.lyrics_expire(SOURCE_MANUAL).and_then(|()| db.set_setting(KV_LYRICS_WORDS, "1")) {
                Ok(()) => {}
                Err(e) => log::warn!("тексты не отмечены для обновления: {e}"),
            }
        }
        let online_metadata = setting("metadata.online").and_then(|v| parse_flag(&v)).unwrap_or(true);
        let speed = setting("playback.speed").and_then(|v| v.parse::<f32>().ok()).map(sanitize_speed).unwrap_or(1.0);
        let crossfade_ms =
            setting("playback.crossfade_ms").and_then(|v| v.parse::<u32>().ok()).unwrap_or(0).min(CROSSFADE_MAX_MS);
        let resume_playback = setting("playback.resume").and_then(|v| parse_flag(&v)).unwrap_or(true);
        let output_device = setting("playback.output_device").filter(|v| !v.is_empty());
        let scrobble_tx = self_tx.clone();
        let scrobble = ScrobbleRuntime::new(
            &db,
            Arc::new(move |msg: ScrobbleMsg| {
                let _ = scrobble_tx.send(Msg::Scrobble(msg));
            }),
        );
        let account_tx = self_tx.clone();
        let account = AccountRuntime::new(
            &db,
            cloud::Config::from_env(),
            account_credentials,
            Arc::new(move |msg: AccountMsg| {
                let _ = account_tx.send(Msg::Account(msg));
            }),
            covers_dir.ancestors().nth(2).unwrap_or(covers_dir.as_path()).to_path_buf(),
        );
        let devices_tx = self_tx.clone();
        let devices = DevicesRuntime::new(
            cloud::Config::from_env(),
            account.device_id().to_owned(),
            Arc::new(move |msg: DevicesMsg| {
                let _ = devices_tx.send(Msg::Devices(msg));
            }),
        );
        let sync_tx = self_tx.clone();
        let sync = SyncRuntime::new(
            &db,
            options.sync_api.unwrap_or_else(|| Arc::new(cloud::RestSync::new(cloud::Config::from_env()))),
            Arc::new(move |msg: SyncMsg| {
                let _ = sync_tx.send(Msg::Sync(msg));
            }),
        );
        Self {
            db,
            cover_store: CoverStore::new(&covers_dir).ok(),
            covers_dir,
            player,
            sink,
            self_tx,
            queue,
            revision: 1,
            started: Instant::now(),
            status: PlaybackStatus::Stopped,
            position_ms: 0,
            position_at_ms: 0,
            duration_ms: None,
            volume,
            speed,
            crossfade_ms,
            resume_playback,
            resume_saved_at_ms: 0,
            resume_done: false,
            resume_entry: None,
            output_device,
            sleep_timer: None,
            sleep_fading: false,
            muted: false,
            replay_gain_mode,
            replay_gain_preamp_db,
            equalizer,
            ui_prefs,
            error_reason: None,
            minimized: false,
            scan_cancel: None,
            scan_gen: 0,
            scan_totals: (0, 0, 0, 0),
            listen: None,
            preloaded: None,
            preload_after_start: false,
            track_seq: None,
            pending_preloads: VecDeque::new(),
            online_metadata,
            enricher,
            enrich_epoch: 0,
            lyrics_recording: None,
            bg_gen: 0,
            bg_cursor: 0,
            bg_running: false,
            bg_done: false,
            lists_dirty: false,
            lists_sent_at: None,
            downloads,
            pending: None,
            resolving: None,
            prefetch_resolving: HashSet::new(),
            resolve_gen: 0,
            bulk_resolver: None,
            bulk_pending: HashMap::new(),
            play_cancel: None,
            single_downloads: HashMap::new(),
            substituting: HashSet::new(),
            pending_paused: false,
            live: None,
            live_refused: None,
            sources,
            remote,
            playlists: PlaylistState::default(),
            adapters,
            online_http: metadata::Http::new(),
            online_memo: crate::online::CoverMemo::default(),
            library: LibraryState::default(),
            scrobble,
            account,
            devices,
            elsewhere: Default::default(),
            handoff: Default::default(),
            room: None,
            room_gen: 0,
            room_wait: None,
            sync,
            copy_search: sync::CopySearch::default(),
            radio: RadioState::default(),
            reactions: Default::default(),
            song_radios: Arc::default(),
            wave: wave::WaveRuntime::default(),
            home: home::HomeRuntime::default(),
            mixes: mixes::MixRuntime::default(),
            mix_catalog: options.mix_catalog,
        }
    }

    /// Источники поиска: настроенные сетевые и сервисы адаптеров.
    fn push_sources(&mut self) {
        let all = self.sources.active.iter().cloned().chain(self.adapters.active()).collect();
        self.remote.set_sources(all);
    }

    fn run(&mut self, rx: Receiver<Msg>) {
        self.player.set_volume(self.volume);
        self.player.set_equalizer(&self.equalizer);
        self.player.set_speed(self.speed);
        if self.output_device.is_some()
            && let Err(e) = self.player.set_output_device(self.output_device.clone())
        {
            log::warn!("устройство вывода не выбрано: {e}");
        }
        self.drop_stale_previews();
        self.restore_active_position();
        self.reactions_restore();
        self.wave_restore();
        self.send_full_snapshot();
        // текст восстановленного трека (на паузе) — сразу, а не после «Играть»: после снимка,
        // чтобы окно уже знало активную запись; строка выбирается по восстановленной позиции
        if let Some(rid) = self.queue.active().map(|e| e.recording_id) {
            self.on_track_started(rid);
        }
        self.send_roots();
        let states = self.sources.state_event();
        self.emit(states);
        let adapters = self.adapters.state_event();
        self.emit(adapters);
        let scrobble = self.scrobble.state_event();
        self.emit(scrobble);
        self.emit_account_state();
        self.seed_saved_release_sync();
        // Неотправленная очередь скробблинга с прошлого запуска уходит сразу.
        self.scrobble.flush();
        self.library_init();
        // Инкрементальная проверка папок при запуске: неизменённые файлы не читаются.
        if self.db.list_roots().is_ok_and(|r| !r.is_empty()) {
            self.start_scan();
        }
        self.restart_background_pass();
        let mut last_tick = Instant::now();
        loop {
            // В простое (нечего рассылать о загрузках) тики реже: ядро не просыпается 4 раза в секунду зря.
            let wait = if self.devices.in_hurry() || self.room_in_hurry() {
                HURRY_INTERVAL
            } else if self.downloads.has_unsent() {
                TRANSFER_EMIT_INTERVAL
            } else {
                IDLE_TICK_INTERVAL
            };
            let msg = match rx.recv_timeout(wait) {
                Ok(msg) => msg,
                // Тишина: отдаём накопленные изменения загрузок (рассылка не чаще 4 Гц).
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    self.flush_transfers(false);
                    self.library_tick();
                    self.scrobble.flush();
                    self.account.tick();
                    self.sync_tick();
                    self.devices_tick();
                    self.copy_tick();
                    self.wave_tick();
                    self.share_playback();
                    self.room_tick();
                    last_tick = Instant::now();
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            // Поток событий может не давать тайм-аута (идёт воспроизведение): тикаем не чаще IDLE_TICK_INTERVAL.
            if last_tick.elapsed() >= IDLE_TICK_INTERVAL {
                self.library_tick();
                self.scrobble.flush();
                self.account.tick();
                self.sync_tick();
                self.devices_tick();
                self.wave_tick();
                last_tick = Instant::now();
            }
            // Долгая обработка держит и события плеера: «Подготовка…» и время трека отстают.
            let handle_began = Instant::now();
            let kind = msg.kind_tag();
            match msg {
                Msg::Ui(UiCommand::Shutdown) => {
                    self.save_track_resume();
                    // Очередь комнаты не сохраняется: в базу должна вернуться своя.
                    self.leave_room(None);
                    break;
                }
                Msg::Ui(cmd) if self.room_takes(&cmd) => {}
                // Кнопки плеера управляют тем устройством, на котором сейчас музыка.
                Msg::Ui(cmd) => match self.remote_action(&cmd) {
                    Some((id, action)) => self.send_remote(&id, action),
                    None => self.handle_ui(cmd),
                },
                Msg::RemoteCover { url, key } => self.finish_remote_cover(url, key),
                Msg::HandoffCopy(msg) => self.finish_handoff_copy(msg),
                Msg::Player(e) => self.handle_player(e),
                Msg::ScanBatch { epoch, root, tracks } => {
                    if epoch == self.scan_gen {
                        self.handle_scan_batch(&root, &tracks);
                    }
                }
                Msg::ScanRootDone { epoch, root, seen, scanned } => {
                    if epoch == self.scan_gen {
                        self.handle_scan_root_done(&root, &seen, scanned);
                    }
                }
                Msg::ScanFinished { epoch, failed_roots, broken } => {
                    if epoch == self.scan_gen {
                        self.library.broken = broken;
                        self.handle_scan_finished(failed_roots);
                    }
                }
                Msg::FsChanged => self.on_fs_changed(),
                Msg::Enrich(result) => self.handle_enrich(result),
                Msg::Transfer(ev) => self.handle_transfer(ev),
                Msg::CacheReconciled => self.enforce_cache(),
                Msg::Remote(outcome) => {
                    if matches!(outcome.result, Err(ReasonCode::AuthRequired))
                        && let Some(ev) = self.adapters.mark_needs_login(&outcome.provider_id)
                    {
                        self.emit(ev);
                    }
                    let events = self.remote.on_outcome(&self.db, outcome);
                    self.emit_all(events);
                    self.apply_promoted_covers();
                }
                Msg::SourceTest(outcome) => {
                    let events = self.sources.on_test_outcome(outcome);
                    self.emit_all(events);
                }
                Msg::Import(msg) => self.handle_import(msg),
                Msg::Adapter(AdapterMsg::Playlist { adapter_id, service, id_or_url, result }) => {
                    self.finish_adapter_import(adapter_id, service, id_or_url, result);
                }
                Msg::Online(msg) => self.finish_online(msg),
                Msg::Substitute(msg) => self.finish_substitute(msg),
                Msg::Radio(msg) => self.finish_radio(msg),
                Msg::Wave(msg) => self.finish_wave(msg),
                Msg::Home(msg) => self.finish_home(msg),
                Msg::Scrobble(msg) => {
                    let events = self.scrobble.on_msg(&self.db, msg);
                    self.emit_all(events);
                }
                Msg::Account(msg) => {
                    let _ = self.account.on_msg(&self.db, msg);
                    if self.account.user_id().is_none() {
                        self.sync.stop();
                    }
                    self.sync_tick();
                    self.devices_tick();
                    self.emit_account_state();
                }
                Msg::Devices(msg) => self.finish_devices(msg),
                Msg::Room(msg) => self.finish_room(msg),
                Msg::Sync(msg) => self.finish_sync(msg),
                Msg::CopyFound(msg) => self.finish_copy(msg),
                Msg::Adapter(msg) => {
                    let (events, changed) = self.adapters.on_msg(msg);
                    if changed {
                        self.push_sources();
                        self.mixes_sources_changed();
                        self.wave_sources_changed();
                    }
                    self.emit_all(events);
                }
                Msg::Resolved { purpose, candidate, result } => self.on_resolved(purpose, candidate, result),
            }
            let took = handle_began.elapsed();
            if took >= SLOW_HANDLE {
                log::warn!("ядро занято {} мс: {kind}", took.as_millis());
            }
            self.flush_transfers(false);
            self.share_playback();
            self.room_tick();
        }
        if let Some(c) = &self.scan_cancel {
            c.store(true, Ordering::Relaxed);
        }
        // Выход из цикла закрывает очередь обогащения (Drop у `Enricher`): поток не берёт новых заданий.
        self.record_history();
        let _ = self.player.stop();
        self.persist_queue();
    }

    // ------------------------------------------------------------------ события

    fn emit(&self, e: CoreEvent) {
        // В свёрнутом окне — ошибки и то, что видно без окна: кнопки на миниатюре в панели задач,
        // системный плеер Windows, Discord. Текст песни в снимок не входит, поэтому идёт сразу.
        // Остальное UI получит снимком при восстановлении.
        let outside = matches!(
            e,
            CoreEvent::Error { .. }
                | CoreEvent::PlaybackUpdated(_)
                | CoreEvent::QueueDelta { .. }
                | CoreEvent::Devices(_)
                | CoreEvent::Room(_)
                | CoreEvent::Wave(_)
                | CoreEvent::Library(LibraryEvent::Lyrics { .. })
        );
        if self.minimized && !outside {
            return;
        }
        (self.sink)(e);
    }

    fn error(&self, message: impl Into<String>) {
        let message = message.into();
        log::error!("{message}");
        (self.sink)(CoreEvent::Error { message });
    }

    fn emit_all(&self, events: Vec<CoreEvent>) {
        // Выдача поиска вариантов для строки отчёта импорта уходит как `MatchOptions`.
        for e in self.route_search_events(events) {
            self.emit(e);
        }
    }

    fn bump(&mut self) -> Revision {
        self.revision += 1;
        Revision(self.revision)
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn snapshot(&self) -> PlaybackSnapshot {
        let active = self.queue.active();
        PlaybackSnapshot {
            revision: Revision(self.revision),
            status: self.status,
            active_entry_id: active.map(|e| e.entry_id),
            active_recording_id: active.map(|e| e.recording_id),
            active_candidate_id: active.and_then(|e| e.candidate_id),
            pending_entry_id: self.pending.map(|p| p.entry_id).or(self.resolving.map(|r| r.entry_id)),
            pending_candidate_id: self.pending.map(|p| p.candidate_id).or(self.resolving.map(|r| r.candidate)),
            pending_paused: self.pending_paused,
            pending_transfer_id: self.pending.map(|p| p.transfer_id),
            position_ms: self.position_ms,
            duration_ms: self.duration_ms,
            position_updated_monotonic_ms: self.position_at_ms,
            volume: self.volume,
            muted: self.muted,
            repeat_mode: self.queue.repeat(),
            shuffle: self.queue.shuffle(),
            error_reason: self.error_reason,
            speed: self.speed,
            sleep_timer: self.sleep_timer.map(|t| match t {
                SleepPlan::At(deadline) => SleepTimer::At { remaining_ms: deadline.saturating_sub(self.now_ms()) },
                SleepPlan::EndOfTrack => SleepTimer::EndOfTrack,
            }),
        }
    }

    fn playback_changed(&mut self) {
        // Время прослушивания идёт, только пока трек играет (паузы и подготовка не считаются).
        if let Some(s) = self.listen.as_mut() {
            if self.status == PlaybackStatus::Playing {
                s.resume(unix_ms());
            } else {
                s.pause(unix_ms());
            }
        }
        self.bump();
        self.emit(CoreEvent::PlaybackUpdated(self.snapshot()));
        self.wave_changed();
    }

    fn queue_rows(&self) -> Vec<QueueRow> {
        let entries: Vec<&QueueEntry> = self.queue.entries().iter().collect();
        self.rows_for_entries(&entries)
    }

    /// Строки очереди для набора вхождений одной пачкой запросов (треки, поля записей, кандидаты),
    /// а не несколькими запросами на строку.
    fn rows_for_entries(&self, entries: &[&QueueEntry]) -> Vec<QueueRow> {
        let ids: Vec<RecordingId> = entries.iter().map(|e| e.recording_id).collect();
        let tracks = self.db.tracks_for_recordings(&ids).unwrap_or_default();
        let missing: Vec<RecordingId> = ids.iter().copied().filter(|id| !tracks.contains_key(id)).collect();
        let metas = self.db.recording_metas(&missing).unwrap_or_default();
        // Кандидат вхождения: явный, локальная копия записи, иначе первая сохранённая сетевая копия.
        let candidates: Vec<Option<CandidateId>> = entries
            .iter()
            .map(|e| {
                e.candidate_id
                    .or_else(|| tracks.get(&e.recording_id).map(|t| t.candidate_id))
                    .or_else(|| self.first_remote_candidate(e.recording_id))
            })
            .collect();
        let known: Vec<CandidateId> = candidates.iter().flatten().copied().collect();
        let rows = self.db.candidate_rows_by_ids(&known).unwrap_or_default();
        entries
            .iter()
            .zip(candidates)
            .map(|(e, c)| {
                self.queue_row_with(
                    e,
                    tracks.get(&e.recording_id),
                    metas.get(&e.recording_id),
                    c,
                    c.and_then(|c| rows.get(&c)),
                )
            })
            .collect()
    }

    /// Собирает строку очереди из уже прочитанных `track` (локальный файл), `meta` (поля записи,
    /// нужны только без локального файла) и строки кандидата `cand_row` (нет в БД — `None`).
    fn queue_row_with(
        &self,
        e: &QueueEntry,
        track: Option<&LibraryTrackRow>,
        meta: Option<&RecordingMeta>,
        candidate: Option<CandidateId>,
        cand_row: Option<&storage::CandidateRow>,
    ) -> QueueRow {
        // Нет локальной копии кандидата (как `is_remote`): файл нужно загрузить или взять из кеша.
        let remote = candidate.is_some() && cand_row.is_none_or(|r| r.local_path.is_none());
        let transfer = candidate.and_then(|c| self.downloads.row(c));
        let cached = remote && candidate.is_some_and(|c| self.downloads.is_cached(c));
        let (badge, reason_code, next_action) = match transfer {
            Some(t) if is_in_flight(t.phase) => (AvailabilityBadge::Transferring, ReasonCode::Ok, t.next),
            Some(t) if t.phase == TransferPhase::Failed => (AvailabilityBadge::Unavailable, t.reason, t.next),
            _ if cached => (AvailabilityBadge::CachedReady, ReasonCode::Ok, NextAction::PlayCached),
            _ if remote => (AvailabilityBadge::Downloadable, ReasonCode::Ok, NextAction::DownloadAndPlay),
            _ if track.is_some() => (AvailabilityBadge::LocalReady, ReasonCode::Ok, NextAction::PlayCached),
            _ => (AvailabilityBadge::Unavailable, ReasonCode::MissingLocalFile, NextAction::LocateLocalFile),
        };
        let (title, artist, duration_ms, cover_key) = match (track, meta) {
            (Some(t), _) => (t.title.clone(), t.artist.clone(), t.duration_ms, t.cover_key.clone()),
            (None, Some(m)) => (
                m.title.clone(),
                m.artist.clone(),
                m.duration_ms.and_then(|d| u32::try_from(d).ok()),
                m.cover_key.clone().map(CoverKey),
            ),
            (None, None) => (tr("Трек недоступен"), String::new(), None, None),
        };
        QueueRow {
            entry_id: e.entry_id,
            recording_id: e.recording_id,
            selected_candidate_id: candidate,
            title,
            artist,
            version_tag: String::new(),
            duration_ms,
            cover_key,
            accent_rgb: 0,
            // Сетевая копия: имя источника («Jamendo», «Audius», название сервера Navidrome).
            provider_badge: if remote {
                cand_row
                    .map(|r| r.provider_name.clone())
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| tr("Удалённо"))
            } else {
                tr("Локально")
            },
            badge,
            transfer_phase: transfer.map(|t| t.phase),
            transfer_progress_pct: transfer.and_then(|t| t.progress_pct),
            reason_code,
            next_action,
        }
    }

    fn send_full_snapshot(&mut self) {
        let e = CoreEvent::FullSnapshot {
            revision: Revision(self.revision),
            playback: self.snapshot(),
            queue: self.queue_rows(),
            active_transfers: self.downloads.active_items(),
            replay_gain_mode: self.replay_gain_mode,
            replay_gain_preamp_db: self.replay_gain_preamp_db,
            equalizer: self.equalizer,
            ui_prefs: self.ui_prefs,
            online_metadata: self.online_metadata,
            crossfade_ms: self.crossfade_ms,
            resume_playback: self.resume_playback,
            output_device: self.output_device.clone(),
        };
        self.emit(e);
        self.emit_saved_releases();
        self.emit_lyrics_prefs();
        self.wave_emit();
        self.emit_devices();
        self.emit_room();
    }

    fn queue_reset(&mut self) {
        let rev = self.bump();
        let rows = self.queue_rows();
        self.emit(CoreEvent::QueueDelta { revision: rev, ops: vec![QueueDeltaOp::Reset(rows)] });
        self.persist_queue();
        self.refresh_preload();
        self.wave_queue_changed();
    }

    /// Сохраняет настройку в `kv_settings`; ошибка записи не останавливает ядро.
    fn save_setting(&self, key: &str, value: &str) {
        if let Err(e) = self.db.set_setting(key, value) {
            log::warn!("настройка {key} не сохранена: {e}");
        }
    }

    fn persist_queue(&mut self) {
        // Очередь комнаты временная: своя остаётся в базе и вернётся даже после сбоя.
        if self.room_guest().is_some() {
            return;
        }
        let items: Vec<_> =
            self.queue.entries().iter().map(|e| (e.entry_id, e.recording_id, e.candidate_id)).collect();
        if let Err(e) = self.db.save_queue(&items, self.queue.active_id()) {
            log::warn!("очередь не сохранена: {e}");
        }
    }

    fn send_roots(&self) {
        match self.db.list_roots() {
            Ok(r) => self.emit(CoreEvent::Library(LibraryEvent::Roots(r))),
            Err(e) => self.error(trf("Не удалось прочитать список папок: {}", &[&e])),
        }
    }

    // ------------------------------------------------------------------ команды UI

    fn handle_ui(&mut self, cmd: UiCommand) {
        use UiCommand as C;
        match cmd {
            C::PlayQueueEntry { entry_id, candidate_override } => {
                if let Some(c) = candidate_override {
                    let Some((_, c)) = self.promote_candidate_now(c) else { return };
                    self.queue.set_candidate(entry_id, c);
                }
                self.wave_cancel_start();
                self.wave_jump(entry_id);
                self.play_entry(entry_id);
            }
            C::PlayRecording { recording_id, candidate_id, enqueue_mode }
            | C::EnqueueRecording { recording_id, candidate_id, mode: enqueue_mode } => {
                let Some((recording_id, candidate_id)) = self.promote_for_queue(recording_id, candidate_id) else {
                    return;
                };
                let id = match enqueue_mode {
                    EnqueueMode::AppendEnd => self.queue.append(recording_id, candidate_id),
                    EnqueueMode::PlayNext | EnqueueMode::PlayNow => self.queue.insert_next(recording_id, candidate_id),
                };
                self.queue_reset();
                if enqueue_mode == EnqueueMode::PlayNow {
                    self.wave_cancel_start();
                    self.play_entry(id);
                }
            }
            C::EnqueueRecordings { recording_ids, mode } => {
                // «Следующими» вставляем с конца: каждый встаёт сразу после текущего, порядок сохраняется.
                let ordered: Vec<RecordingId> = match mode {
                    EnqueueMode::AppendEnd => recording_ids,
                    EnqueueMode::PlayNext | EnqueueMode::PlayNow => recording_ids.into_iter().rev().collect(),
                };
                let mut added = false;
                for recording_id in ordered {
                    let Some((recording_id, candidate_id)) = self.promote_for_queue(recording_id, None) else {
                        continue;
                    };
                    match mode {
                        EnqueueMode::AppendEnd => self.queue.append(recording_id, candidate_id),
                        EnqueueMode::PlayNext | EnqueueMode::PlayNow => self.queue.insert_next(recording_id, candidate_id),
                    };
                    added = true;
                }
                if added {
                    self.queue_reset();
                }
            }
            C::Pause if self.status == PlaybackStatus::PreparingPending => {
                self.pending_paused = true;
                let _ = self.player.pause();
                self.playback_changed();
            }
            C::Pause => {
                if let Err(e) = self.player.pause() {
                    self.error(trf("Пауза не удалась: {}", &[&e]));
                }
            }
            C::Resume if self.status == PlaybackStatus::PreparingPending => {
                self.pending_paused = false;
                self.playback_changed();
            }
            C::Resume if matches!(self.sleep_timer, Some(SleepPlan::At(deadline)) if deadline <= self.now_ms()) => {
                // Таймер сна истёк на паузе: продолжение его выключает.
                self.cancel_sleep_timer();
                self.handle_ui(C::Resume);
            }
            C::Resume => match self.queue.active_id() {
                Some(_) if self.status == PlaybackStatus::Paused => {
                    if let Err(e) = self.player.play() {
                        self.error(trf("Не удалось продолжить: {}", &[&e]));
                    }
                }
                // Волну тем временем слушали на другом устройстве: «Играть» продолжает её, а не старую очередь.
                Some(_) if self.status == PlaybackStatus::Stopped && self.wave_moved_on() => self.wave_start(),
                Some(id) if self.status == PlaybackStatus::Stopped || self.status == PlaybackStatus::Error => {
                    self.resume_entry = Some(id);
                    self.play_entry(id)
                }
                None => {
                    if let Some(id) = self.queue.next_after_active(false) {
                        self.play_entry(id);
                    }
                }
                _ => {}
            },
            C::Stop | C::CancelPendingPlay => {
                self.abandon_pending();
                self.live = None;
                self.wave_halted();
                // Движок мог уже переключиться на подготовленный трек: его запоздалый `TrackChanged`
                // не должен продвинуть очередь и включить «Играет» после остановки.
                self.pending_preloads.clear();
                self.save_track_resume();
                self.record_history();
                let _ = self.player.stop();
                self.preloaded = None;
                self.status = PlaybackStatus::Stopped;
                self.position_ms = 0;
                self.position_at_ms = self.now_ms();
                self.playback_changed();
            }
            C::Seek { position_ms } if !self.live_seek_allowed(position_ms) => {
                // Дальше скачанного декодер ждал бы сеть; в пределах скачанного перемотка разрешена.
                self.error(tr("Эта часть трека ещё загружается"));
            }
            C::Seek { position_ms } if self.status == PlaybackStatus::Stopped && self.queue.active().is_some() => {
                // Трек после запуска ещё не открыт: перемотка запоминается как место продолжения.
                self.set_stopped_resume(position_ms);
            }
            C::Seek { position_ms } => {
                if let Err(e) = self.player.seek(position_ms) {
                    self.error(trf("Перемотка не удалась: {}", &[&e]));
                } else {
                    // Перемотка сбрасывает подготовленный переход в плеере — восстанавливаем его.
                    self.preloaded = None;
                    self.refresh_preload();
                    self.position_ms = position_ms;
                    self.position_at_ms = self.now_ms();
                    self.playback_changed();
                }
            }
            C::SetSpeed { speed } => {
                let speed = sanitize_speed(speed);
                // Прошедшее время считается по прежней скорости.
                self.position_ms = self.current_position();
                self.position_at_ms = self.now_ms();
                self.speed = speed;
                self.player.set_speed(speed);
                self.save_setting("playback.speed", &speed.to_string());
                self.playback_changed();
            }
            C::SetCrossfade { ms } => {
                self.crossfade_ms = ms.min(CROSSFADE_MAX_MS);
                self.save_setting("playback.crossfade_ms", &self.crossfade_ms.to_string());
                // Подготовленный переход пересоздаётся с новой длительностью.
                self.preloaded = None;
                self.refresh_preload();
            }
            C::SetResumePlayback { enabled } => {
                self.resume_playback = enabled;
                self.save_setting("playback.resume", if enabled { "1" } else { "0" });
                // Беспрерывный переход пересчитывается: треки с местом остановки теперь готовятся или нет.
                self.preloaded = None;
                self.refresh_preload();
            }
            C::SetSleepTimer { timer } => {
                self.cancel_sleep_timer();
                self.sleep_timer = match timer {
                    Some(SleepTimerRequest::Minutes(m)) => {
                        Some(SleepPlan::At(self.now_ms() + u64::from(m.clamp(1, 24 * 60)) * 60_000))
                    }
                    Some(SleepTimerRequest::EndOfTrack) => Some(SleepPlan::EndOfTrack),
                    None => None,
                };
                // «После трека»: следующий трек не готовится, воспроизведение остановится в конце.
                self.preloaded = None;
                self.refresh_preload();
                self.playback_changed();
            }
            C::ListOutputDevices => self.send_output_devices(),
            C::SetOutputDevice { device } => {
                let device = device.filter(|d| !d.is_empty());
                self.output_device = device.clone();
                self.save_setting("playback.output_device", device.as_deref().unwrap_or(""));
                if let Err(e) = self.player.set_output_device(device) {
                    self.error(trf("Не удалось переключить устройство вывода: {}", &[&e]));
                }
                self.send_output_devices();
            }
            C::NextTrack => {
                self.radio_leave(false);
                self.wave_leave(false);
                self.advance(false);
            }
            C::PreviousTrack => {
                // Как в большинстве плееров: после 3 с «Назад» возвращает к началу трека.
                if self.current_position() > 3_000 || self.queue.previous_before_active().is_none() {
                    self.handle_ui(C::Seek { position_ms: 0 });
                } else if let Some(id) = self.queue.previous_before_active() {
                    self.play_entry(id);
                }
            }
            C::SetVolume { volume } => {
                self.volume = sanitize_volume(volume, self.volume);
                self.player.set_volume(self.volume);
                // Меняют громкость при выключенном звуке — значит, хотят слышать.
                if self.muted && self.volume > 0.0 {
                    self.muted = false;
                    self.player.set_muted(false);
                }
                let _ = self.db.set_setting("playback.volume", &self.volume.to_string());
                self.playback_changed();
            }
            C::SetMuted { muted } => {
                self.muted = muted;
                self.player.set_muted(muted);
                self.playback_changed();
            }
            C::SetReplayGain { mode, preamp_db } => {
                let preamp_db = sanitize_preamp_db(preamp_db);
                self.replay_gain_mode = mode;
                self.replay_gain_preamp_db = preamp_db;
                self.save_setting("playback.rg_mode", mode.as_setting());
                self.save_setting("playback.rg_preamp_db", &preamp_db.to_string());
                // Текущий трек получает новый множитель сразу.
                let active = self.queue.active_id().and_then(|id| self.queue.get(id)).cloned();
                if let Some(entry) = active {
                    self.apply_replay_gain(&entry);
                }
                self.refresh_preload();
            }
            C::SetEqualizer { eq } => {
                self.equalizer = eq.sanitized();
                self.player.set_equalizer(&self.equalizer);
                self.save_setting("playback.eq", &self.equalizer.as_setting());
            }
            C::SetUiPrefs { prefs } => {
                let prev = self.ui_prefs;
                self.ui_prefs = prefs;
                if prefs.theme != prev.theme {
                    self.save_setting("ui.theme", prefs.theme.as_setting());
                }
                if prefs.reduce_motion != prev.reduce_motion {
                    self.save_setting("ui.reduce_motion", if prefs.reduce_motion { "1" } else { "0" });
                }
                if prefs.quick_menus != prev.quick_menus {
                    self.save_setting("ui.quick_menus", if prefs.quick_menus { "1" } else { "0" });
                }
                if prefs.quick_select != prev.quick_select {
                    self.save_setting("ui.quick_select", if prefs.quick_select { "1" } else { "0" });
                }
                if prefs.quick_sheet != prev.quick_sheet {
                    self.save_setting("ui.quick_sheet", if prefs.quick_sheet { "1" } else { "0" });
                }
                if prefs.quick_dots != prev.quick_dots {
                    self.save_setting("ui.quick_dots", if prefs.quick_dots { "1" } else { "0" });
                }
                if prefs.discord_presence != prev.discord_presence {
                    self.save_setting("ui.discord", if prefs.discord_presence { "1" } else { "0" });
                }
                if prefs.check_updates != prev.check_updates {
                    self.save_setting("ui.check_updates", if prefs.check_updates { "1" } else { "0" });
                }
                if prefs.playlist_add_top != prev.playlist_add_top {
                    self.save_setting("ui.playlist_add_top", if prefs.playlist_add_top { "1" } else { "0" });
                }
            }
            C::Scrobble(cmd) => {
                let events = self.scrobble.handle(&self.db, cmd);
                self.emit_all(events);
            }
            C::Room(cmd) => self.handle_room(cmd),
            C::MoveMusic { device } => self.move_music(&device),
            C::Account(AccountCommand::SyncNow) => {
                self.sync.request_now();
                self.sync_tick();
                self.emit_account_state();
            }
            C::Account(cmd) => {
                let _ = self.account.handle(&self.db, cmd);
                if self.account.user_id().is_none() {
                    self.sync.stop();
                }
                self.devices_tick();
                self.emit_account_state();
            }
            C::SetRepeatMode { mode } => {
                self.queue.set_repeat(mode);
                self.save_setting("playback.repeat", mode.as_setting());
                self.refresh_preload();
                self.playback_changed();
            }
            C::SetShuffle { enabled } => {
                self.queue.set_shuffle(enabled);
                self.refresh_preload();
                self.playback_changed();
            }
            C::RemoveQueueEntry { entry_id } => {
                if self.pending.is_some_and(|p| p.entry_id == entry_id)
                    || self.resolving.is_some_and(|r| r.entry_id == entry_id)
                {
                    self.abandon_pending();
                }
                if self.queue.active_id() == Some(entry_id) {
                    self.handle_ui(C::Stop);
                }
                if self.queue.remove(entry_id) {
                    self.queue_reset();
                }
            }
            C::MoveQueueEntry { entry_id, new_index } => {
                if self.queue.move_entry(entry_id, new_index) {
                    self.queue_reset();
                }
            }
            C::StartRadio { seed } => {
                self.playlists.context = None;
                self.start_radio(seed);
            }
            C::SelectEntryCandidate { entry_id, candidate_id } => {
                let Some((_, candidate_id)) = self.promote_candidate_now(candidate_id) else { return };
                if self.queue.set_candidate(entry_id, candidate_id) {
                    self.queue_reset();
                }
            }
            C::ClearQueue { keep_active } => {
                // Очередь заменили другим способом: сессия радио заканчивается, контекст плейлиста теряется.
                self.radio_stop();
                self.wave_stop();
                self.playlists.context = None;
                self.abandon_pending();
                if !keep_active {
                    self.handle_ui(C::Stop);
                }
                self.queue.clear(keep_active);
                self.queue_reset();
                self.playback_changed();
            }
            C::StartSearch { request_id, query, provider_filter, local_only } => {
                let events = self.remote.start_search(&self.db, request_id, &query, provider_filter, local_only);
                self.emit_all(events);
            }
            C::CancelSearch { request_id } => self.remote.cancel(request_id),
            C::RetrySearchSource { request_id, provider_id } => {
                let events = self.remote.retry_source(request_id, provider_id);
                self.emit_all(events);
            }
            C::GetRecordingDetails { recording_id } => {
                let event = self.remote.recording_details(&self.db, recording_id);
                self.emit(event);
            }
            C::GetCandidateDetails { candidate_id } => match self.remote.candidate_details(&self.db, candidate_id) {
                Some(details) => self.emit(CoreEvent::CandidateDetailsLoaded { details }),
                None => self.error(tr("Источник не найден: сведения недоступны")),
            },
            C::Sources(cmd) => {
                let events = self.sources.handle(&self.db, cmd);
                self.push_sources();
                self.emit_all(events);
            }
            C::Online(cmd) => self.handle_online(cmd),
            C::Adapters(cmd) => {
                let preview = match &cmd {
                    AdapterCommand::ImportPlaylist { adapter_id, service, id_or_url, title } => {
                        self.open_adapter_preview(adapter_id, service, id_or_url, title)
                    }
                    _ => None,
                };
                let (events, changed) = self.adapters.handle(&self.db, cmd);
                // адаптера нет — загрузка не началась: просмотр не нужен
                if let Some(id) = preview
                    && !events.iter().any(|e| matches!(e, CoreEvent::AdapterImport { state: AdapterImportState::Started, .. }))
                {
                    self.discard_preview(id);
                }
                if changed {
                    self.push_sources();
                }
                self.emit_all(events);
            }
            C::RequestCover { cover_key, bucket_px } => {
                if let Some(store) = &self.cover_store
                    && let Some(path) = store.thumbnail_path(&cover_key, bucket_px)
                {
                    self.emit(CoreEvent::CoverPrepared {
                        cover_key,
                        bucket_px,
                        file_path: path.to_string_lossy().into_owned(),
                        accent_rgb: 0,
                    });
                }
            }
            C::SetWindowState { minimized, visible } => {
                self.minimized = minimized || !visible;
            }
            C::RequestFreshSnapshot => {
                self.minimized = false;
                self.send_full_snapshot();
                // Списки избранного и истории могли устареть, пока окно было свёрнуто.
                self.send_favorites();
                self.send_history(HISTORY_LIMIT);
            }
            C::StartCandidateDownload { candidate_id, pin_offline } => {
                // Трек просят и отдельно: отмена «Скачать всё» его загрузку не тронет.
                if let Some(d) = self.playlists.download.as_mut() {
                    d.foreign.insert(candidate_id);
                }
                self.start_download(candidate_id, pin_offline)
            }
            C::CancelTransfer { transfer_id } => {
                if let Err(e) = self.downloads.cancel(transfer_id) {
                    self.error(trf("Загрузка не отменена: {}", &[&e]));
                }
            }
            C::PinCandidateOffline { candidate_id } => self.pin_candidate(candidate_id, true),
            C::UnpinCandidateOffline { candidate_id } => self.pin_candidate(candidate_id, false),
            C::SetAudioCacheLimitBytes { limit_bytes } => {
                self.save_setting(EPHEMERAL_LIMIT_KEY, &limit_bytes.to_string());
                self.downloads.set_limit_bytes(limit_bytes);
                self.enforce_cache();
            }
            C::ClearEphemeralAudioCache => {
                let protected = self.protected_candidates();
                if let Err(e) = self.downloads.clear_ephemeral(&protected) {
                    self.error(trf("Очистка кеша не выполнена: {}", &[&e]));
                }
                self.emit_cache_stats();
            }
            C::Library(cmd) => self.handle_library(cmd),
            C::Home(cmd) => self.handle_home(cmd),
            C::Wave(cmd) => self.handle_wave(cmd),
            C::Playlist(cmd) => self.handle_playlist(cmd),
            C::Smart(cmd) => self.handle_smart(cmd),
            C::SetOnlineMetadata { enabled } => self.set_online_metadata(enabled),
            C::RefreshMetadata { recording_id } => self.refresh_metadata(recording_id),
            C::Shutdown => {}
            // Сетевые загрузки, кеш и эквалайзер — фазы 3 и 5.
            other => log::debug!("команда пока не поддерживается: {other:?}"),
        }
    }

    /// Множитель ReplayGain для записи очереди.
    fn replay_gain_for(&self, entry: &QueueEntry) -> f32 {
        let tags = match self.db.replaygain_for_recording(entry.recording_id) {
            Ok(tags) => tags.unwrap_or_default(),
            Err(e) => {
                log::warn!("ReplayGain не прочитан: {e}");
                Default::default()
            }
        };
        replay_gain_factor(self.replay_gain_mode, self.replay_gain_preamp_db, &tags)
    }

    /// Считает множитель ReplayGain для записи очереди и передаёт плееру.
    fn apply_replay_gain(&mut self, entry: &QueueEntry) {
        let factor = self.replay_gain_for(entry);
        self.player.set_track_gain(factor);
    }

    /// Держит предзагрузку плеера в соответствии с очередью: следующее вхождение, которое
    /// выбрал бы `advance(true)`, передаётся плееру с его ReplayGain. Без активного трека —
    /// предзагрузка снимается.
    /// Отложенная после старта трека подготовка следующего (см. `preload_after_start`).
    fn preload_after_started(&mut self) {
        if std::mem::take(&mut self.preload_after_start) {
            self.refresh_preload();
        }
    }

    /// Где сейчас должен быть звук по последней известной позиции (без событий плеера).
    fn expected_position_ms(&self) -> u64 {
        let elapsed = self.now_ms().saturating_sub(self.position_at_ms) as f64;
        self.position_ms.saturating_add((elapsed * f64::from(self.speed)) as u64)
    }

    fn refresh_preload(&mut self) {
        let next = match self.status {
            PlaybackStatus::Stopped | PlaybackStatus::Error => None,
            _ if self.sleep_timer == Some(SleepPlan::EndOfTrack) => None,
            _ if self.queue.active_id().is_some() => self.queue.next_after_active(true),
            _ => None,
        };
        // Следующий трек удалённый и ещё не скачан: качаем в фоне, чтобы успеть к переходу.
        if let Some(entry) = next.and_then(|id| self.queue.get(id)).cloned()
            && self.resolve_path(&entry).is_none()
        {
            self.prefetch_remote(&entry);
        }
        let target = next.and_then(|id| {
            let entry = self.queue.get(id).cloned()?;
            let (_, path) = self.resolve_path(&entry)?;
            Some((id, entry, path))
        });
        let Some((id, entry, path)) = target else {
            self.clear_preloaded();
            return;
        };
        let gain = self.replay_gain_for(&entry);
        if self.preloaded == Some((id, gain)) {
            return;
        }
        // On failure the player keeps its previous preload, so `preloaded` stays as it was.
        let crossfade = self.crossfade_for(&entry);
        match self.player.preload(Path::new(&path), gain, crossfade) {
            Ok(seq) => {
                self.preloaded = Some((id, gain));
                self.pending_preloads.push_back((seq, id));
                while self.pending_preloads.len() > 2 {
                    self.pending_preloads.pop_front();
                }
            }
            Err(e) => log::warn!("предзагрузка следующего трека не удалась: {e}"),
        }
    }

    /// Длительность кроссфейда при переходе на `next`. Внутри альбома (подряд, без перемешивания)
    /// треки часто слиты друг с другом — там переход беспрерывный.
    fn crossfade_for(&self, next: &QueueEntry) -> u32 {
        if self.crossfade_ms == 0 {
            return 0;
        }
        let album = |id: RecordingId| {
            self.db.track_for_recording(id).ok().flatten().map(|t| t.album).filter(|a| !a.trim().is_empty())
        };
        let current = self.queue.active().map(|e| e.recording_id);
        if !self.queue.shuffle()
            && let (Some(a), Some(b)) = (current.and_then(album), album(next.recording_id))
            && a == b
        {
            return 0;
        }
        self.crossfade_ms
    }

    /// Снимает предзагрузку. При ошибке плеер (например, переход уже выполняется) сохраняет её,
    /// поэтому `preloaded` тоже не меняем.
    fn clear_preloaded(&mut self) {
        match self.player.clear_preload() {
            Ok(()) => self.preloaded = None,
            Err(e) => log::debug!("предзагрузка не снята: {e}"),
        }
    }

    fn current_position(&self) -> u64 {
        if self.status == PlaybackStatus::Playing {
            let elapsed = self.now_ms().saturating_sub(self.position_at_ms) as f64 * f64::from(self.speed);
            self.position_ms + elapsed as u64
        } else {
            self.position_ms
        }
    }

    fn send_output_devices(&mut self) {
        let devices = match self.player.output_devices() {
            Ok(d) => d,
            Err(e) => {
                log::warn!("список устройств вывода не получен: {e}");
                Vec::new()
            }
        };
        self.emit(CoreEvent::OutputDevices { devices, selected: self.output_device.clone() });
    }

    /// Можно ли перематывать трек, который ещё скачивается (правило в [`live_seek_ok`]).
    fn live_seek_allowed(&self, position_ms: u64) -> bool {
        let Some(live) = self.live.as_ref() else { return true };
        let snap = live.feed.snapshot();
        live_seek_ok(position_ms, self.current_position(), snap.done, snap.written, snap.total, self.duration_ms)
    }

    /// Выключает таймер сна и возвращает громкость, если он успел её приглушить.
    fn cancel_sleep_timer(&mut self) {
        self.sleep_timer = None;
        if std::mem::take(&mut self.sleep_fading) {
            self.player.set_volume(self.volume);
        }
    }

    /// Ход таймера сна (на каждом событии позиции): затухание в последние `SLEEP_FADE_MS`,
    /// затем пауза.
    fn sleep_tick(&mut self) {
        let Some(timer) = self.sleep_timer else { return };
        if self.status != PlaybackStatus::Playing {
            return;
        }
        let remaining_ms = match timer {
            SleepPlan::At(deadline) => deadline.saturating_sub(self.now_ms()),
            SleepPlan::EndOfTrack => match self.duration_ms {
                Some(d) => (d.saturating_sub(self.current_position()) as f64 / f64::from(self.speed)) as u64,
                None => return,
            },
        };
        if matches!(timer, SleepPlan::At(_)) && remaining_ms == 0 {
            self.sleep_timer = None;
            if let Err(e) = self.player.pause() {
                log::warn!("таймер сна: пауза не удалась: {e}");
            }
            // Пауза уже остановила поток: следующее «Играть» начнётся с обычной громкостью.
            self.sleep_fading = false;
            self.player.set_volume(self.volume);
            self.playback_changed();
            return;
        }
        if remaining_ms < SLEEP_FADE_MS {
            let factor = remaining_ms as f32 / SLEEP_FADE_MS as f32;
            self.player.set_volume(self.volume * factor);
            self.sleep_fading = true;
        }
    }

    fn resolve_path(&self, entry: &QueueEntry) -> Option<(CandidateId, String)> {
        let candidate = self.entry_candidate(entry)?;
        let path = match self.db.local_path_for_candidate(candidate).ok().flatten() {
            Some(path) => path,
            // Удалённый кандидат играет из кеша, если файл уже готов.
            None => self.downloads.cached_path(candidate)?.to_string_lossy().into_owned(),
        };
        Some((candidate, path))
    }

    fn play_entry(&mut self, id: QueueEntryId) {
        // Плейлист запоминает трек сразу при выборе: сетевой трек может ещё ждать загрузку.
        self.note_playlist_track(id);
        // Удалённая запись без готового файла: ждём загрузку, прежнее воспроизведение не трогаем.
        if let Some(entry) = self.queue.get(id).cloned()
            && let Some(candidate) = self.remote_candidate(&entry)
            && !self.downloads.is_cached(candidate)
        {
            self.start_pending_play(entry, candidate);
            return;
        }
        self.abandon_pending();
        let Some(entry) = self.queue.get(id).cloned() else { return };
        let target = self.resolve_path(&entry).map(|(_, path)| OpenTarget::File(path));
        self.start_track(entry, target);
    }

    /// Открывает и запускает трек вхождения: из файла или из ещё скачиваемого `.part`.
    fn start_track(&mut self, entry: QueueEntry, target: Option<OpenTarget>) {
        // Место остановки уходящего трека — до того, как активным станет новый.
        self.save_track_resume();
        self.record_history();
        self.resume_done = false;
        self.live = None;
        let id = entry.entry_id;
        // Неудача с `.part` ещё не конец: вызывающий дождётся файла целиком (`check_live`).
        let growing = matches!(target, Some(OpenTarget::Live(..)));
        // Открытие нового трека сбрасывает предзагрузку в плеере.
        self.preloaded = None;
        self.queue.set_active(Some(id));
        self.note_playlist_track(id);
        self.position_ms = 0;
        self.position_at_ms = self.now_ms();
        // Длительность из метаданных записи, пока плеер не сообщит свою (по `.part` он может её не знать).
        self.duration_ms = self.db.recording_meta(entry.recording_id).ok().flatten().and_then(|m| m.duration_ms);
        // Продолжить с места остановки: только трек, который «Играть» продолжает (`resume_entry`),
        // и только из готового файла (в скачиваемом `.part` перемотка ограничена). Остальные запуски —
        // с начала, а старое место этого трека забывается, чтобы не всплыть потом.
        let may_resume = self.resume_entry.take() == Some(id);
        let resume_at = match target {
            // Музыка пришла с другого устройства: с того места, где она сейчас там.
            Some(OpenTarget::File(_)) if self.handoff_entry() == Some(id) => self.handoff_position(),
            // Комната: с того места, где трек сейчас у ведущего.
            Some(OpenTarget::File(_)) if self.room_guest().is_some() => self.room_position(id),
            Some(OpenTarget::File(_)) if may_resume => self.saved_resume(entry.recording_id),
            _ => None,
        };
        if !may_resume
            && let Err(e) = self.db.clear_resume_position(entry.recording_id)
        {
            log::warn!("место остановки не сброшено: {e}");
        }
        let result = match target {
            None => Err(anyhow::anyhow!(tr("файл трека не найден"))),
            Some(target) => {
                self.apply_replay_gain(&entry);
                // Пока `open` не ответил, события прежнего трека не относятся к текущему.
                self.track_seq = None;
                let opened = match target {
                    OpenTarget::File(path) => self.player.open(Path::new(&path)),
                    OpenTarget::Live(path, feed) => self.player.open_live(&path, feed),
                };
                match opened {
                    Ok(seq) => {
                        self.track_seq = Some(seq);
                        self.pending_preloads.clear();
                        if let Some(pos) = resume_at {
                            match self.player.seek(pos) {
                                Ok(()) => self.position_ms = pos,
                                Err(e) => log::debug!("продолжение с {pos} мс не удалось: {e}"),
                            }
                        }
                        self.player.play()
                    }
                    Err(e) => Err(e),
                }
            }
        };
        match result {
            Ok(()) => {
                self.error_reason = None;
                self.listen = Some(ListenSession::new(entry.recording_id, self.entry_candidate(&entry)));
                // Статус Playing придёт событием плеера; до этого показываем «готовится».
                self.status = PlaybackStatus::PreparingPending;
                self.on_track_started(entry.recording_id);
                self.scrobble.now_playing(&self.db, entry.recording_id);
            }
            Err(e) => {
                self.status = PlaybackStatus::Error;
                self.error_reason = Some(ReasonCode::MissingLocalFile);
                let message = trf("Не удалось воспроизвести: {}", &[&e]);
                if growing { self.error(message) } else { self.entry_error(id, message) }
            }
        }
        self.persist_queue();
        self.playback_changed();
        if self.status == PlaybackStatus::PreparingPending {
            self.preload_after_start = true;
        } else {
            self.refresh_preload();
        }
        // Радио и волна: когда впереди мало треков, дополнить очередь.
        self.radio_refill_check();
        if self.status != PlaybackStatus::Error {
            self.wave_track_started();
        } else if !growing {
            self.wave_skip_failed(id, false);
        }
    }

    fn advance(&mut self, auto: bool) {
        match self.queue.next_after_active(auto) {
            Some(id) => self.play_entry(id),
            None => {
                if auto {
                    self.finish_playlist_context();
                }
                self.save_track_resume();
                self.record_history();
                let _ = self.player.stop();
                self.preloaded = None;
                self.pending_preloads.clear();
                self.status = PlaybackStatus::Stopped;
                self.position_ms = 0;
                self.position_at_ms = self.now_ms();
                self.playback_changed();
                self.wave_ran_out();
            }
        }
    }

    fn record_history(&mut self) {
        self.record_history_ended(false);
    }

    /// Запоминает место остановки активного трека (или забывает, если трек только начат
    /// или почти дослушан). Работает, только пока трек открыт в плеере.
    fn save_track_resume(&mut self) {
        if !self.resume_playback || self.resume_done || self.track_seq.is_none() {
            return;
        }
        if !matches!(self.status, PlaybackStatus::Playing | PlaybackStatus::Paused | PlaybackStatus::PreparingPending) {
            return;
        }
        let Some(rid) = self.queue.active().map(|e| e.recording_id) else { return };
        let pos = self.current_position();
        let near_end = self.duration_ms.is_some_and(|d| pos.saturating_add(RESUME_TAIL_MS) >= d);
        let result = if pos < RESUME_MIN_MS || near_end {
            self.db.clear_resume_position(rid)
        } else {
            self.db.set_resume_position(rid, pos)
        };
        if let Err(e) = result {
            log::warn!("место остановки не сохранено: {e}");
        }
        self.resume_saved_at_ms = self.now_ms();
    }

    /// Активный трек доигран до конца: место остановки забывается.
    fn clear_resume_active(&mut self) {
        self.resume_done = true;
        if let Some(rid) = self.queue.active().map(|e| e.recording_id)
            && let Err(e) = self.db.clear_resume_position(rid)
        {
            log::warn!("место остановки не сброшено: {e}");
        }
    }

    /// Сразу после запуска: активный трек из очереди на паузе — его длительность и запомненная
    /// позиция попадают в первый снимок, чтобы полоска времени показывалась без «Играть».
    /// Играть трек не начинаем; «Играть» открывает его с этого места (`start_track`).
    fn restore_active_position(&mut self) {
        let Some(rid) = self.queue.active().map(|e| e.recording_id) else { return };
        self.duration_ms = self.db.recording_meta(rid).ok().flatten().and_then(|m| m.duration_ms);
        if let Some(pos) = self.saved_resume(rid) {
            self.position_ms = pos;
            self.position_at_ms = self.now_ms();
        }
    }

    /// Перемотка при остановке (трек открыт в очереди, но не играет): позиция показывается и,
    /// если продолжение включено, запоминается как место продолжения (как в `save_track_resume`).
    fn set_stopped_resume(&mut self, position_ms: u64) {
        self.position_ms = position_ms;
        self.position_at_ms = self.now_ms();
        if self.resume_playback
            && let Some(rid) = self.queue.active().map(|e| e.recording_id)
        {
            let near_end = self.duration_ms.is_some_and(|d| position_ms.saturating_add(RESUME_TAIL_MS) >= d);
            let result = if position_ms < RESUME_MIN_MS || near_end {
                self.db.clear_resume_position(rid)
            } else {
                self.db.set_resume_position(rid, position_ms)
            };
            if let Err(e) = result {
                log::warn!("место остановки не сохранено: {e}");
            }
        }
        self.playback_changed();
    }

    /// Запомненное место остановки записи, если продолжение включено.
    fn saved_resume(&self, rid: RecordingId) -> Option<u64> {
        if !self.resume_playback {
            return None;
        }
        self.db.resume_position(rid).ok().flatten()
    }

    /// Записывает текущее прослушивание в историю, если трек слушали достаточно (см. `ListenSession`).
    /// `reached_end` — трек доигран до конца (естественный переход).
    fn record_history_ended(&mut self, reached_end: bool) {
        let Some(mut session) = self.listen.take() else { return };
        session.pause(unix_ms());
        let duration = self.duration_ms.filter(|d| *d > 0);
        // Скробблинг в ListenBrainz: свой порог (scrobble::is_eligible), независим от истории.
        let events = self.scrobble.listened(
            &self.db,
            session.recording_id,
            session.started_at_ms / 1000,
            duration,
            session.listened_ms.max(0) as u64,
        );
        self.emit_all(events);
        if !session.counts(duration, reached_end) {
            return;
        }
        let completed = reached_end || duration.is_some_and(|d| listened_most_of(session.listened_ms, d));
        match self.db.append_history_full(
            session.recording_id,
            session.candidate_id,
            session.started_at_ms,
            session.listened_ms,
            completed,
        ) {
            Ok(()) => self.send_history(HISTORY_LIMIT),
            Err(e) => log::warn!("прослушивание не записано в историю: {e}"),
        }
    }

    /// Продвигает временного кандидата в БД (`remote_search`); постоянные id не меняются.
    /// Ошибка показывается пользователю, результат `None`.
    fn promote_candidate_now(&mut self, candidate: CandidateId) -> Option<(RecordingId, CandidateId)> {
        match self.remote.promote_candidate(&mut self.db, candidate) {
            Ok((recording, candidate, events)) => {
                self.emit_all(events);
                Some((recording, candidate))
            }
            Err(e) => {
                self.error(trf("Источник не сохранён в фонотеку: {}", &[&e]));
                None
            }
        }
    }

    /// Продвигает временную запись в БД; постоянная запись возвращается как есть.
    fn promote_recording_now(&mut self, recording: RecordingId) -> Option<RecordingId> {
        if recording.0 > 0 {
            return Some(recording);
        }
        match self.remote.promote_recording(&mut self.db, recording) {
            Ok((persistent, events)) => {
                self.emit_all(events);
                Some(persistent)
            }
            Err(e) => {
                self.error(trf("Запись не сохранена в фонотеку: {}", &[&e]));
                None
            }
        }
    }

    /// Постоянные id для постановки в очередь: если выбран временный кандидат, продвигается он
    /// (вместе с записью), иначе — запись.
    fn promote_for_queue(
        &mut self,
        recording: RecordingId,
        candidate: Option<CandidateId>,
    ) -> Option<(RecordingId, Option<CandidateId>)> {
        match candidate {
            Some(c) => self.promote_candidate_now(c).map(|(r, c)| (r, Some(c))),
            None => self.promote_recording_now(recording).map(|r| (r, None)),
        }
    }

    // ------------------------------------------------------------------ плеер

    // ------------------------------------------------------------------ загрузки и кеш

    /// Кандидат вхождения: явный или выбранный по локальной копии записи.
    fn entry_candidate(&self, entry: &QueueEntry) -> Option<CandidateId> {
        entry
            .candidate_id
            .or_else(|| self.db.track_for_recording(entry.recording_id).ok().flatten().map(|t| t.candidate_id))
            .or_else(|| self.first_remote_candidate(entry.recording_id))
    }

    /// Сетевая запись (например, из избранного) без выбранной копии: первая сохранённая копия.
    fn first_remote_candidate(&self, recording: RecordingId) -> Option<CandidateId> {
        self.db
            .candidate_rows_for_recording(recording)
            .ok()
            .and_then(|rows| rows.into_iter().find(|r| r.provider_key != "local").map(|r| r.candidate_id))
    }

    /// Нет локальной копии кандидата: файл нужно загрузить или взять из кеша.
    fn is_remote(&self, candidate: CandidateId) -> bool {
        matches!(self.db.local_path_for_candidate(candidate), Ok(None))
    }

    fn remote_candidate(&self, entry: &QueueEntry) -> Option<CandidateId> {
        self.entry_candidate(entry).filter(|c| self.is_remote(*c))
    }

    /// Кандидаты, которые нельзя вытеснять: активный, предзагружаемый следующий и ожидающий.
    fn protected_candidates(&self) -> HashSet<CandidateId> {
        let mut set = HashSet::new();
        if let Some(c) = self.queue.active().and_then(|e| self.entry_candidate(e)) {
            set.insert(c);
        }
        let next = self.queue.next_after_active(true).and_then(|id| self.queue.get(id));
        if let Some(c) = next.and_then(|e| self.entry_candidate(e)) {
            set.insert(c);
        }
        if let Some(p) = self.pending {
            set.insert(p.candidate_id);
        }
        set
    }

    /// Вытесняет эфемерный кеш сверх лимита (с защитой) и шлёт статистику.
    fn enforce_cache(&mut self) {
        let protected = self.protected_candidates();
        match self.downloads.evict(&protected) {
            Ok(report) if !report.removed.is_empty() => {
                log::info!("аудиокеш: вытеснено файлов {}", report.removed.len());
            }
            Ok(_) => {}
            Err(e) => log::warn!("вытеснение аудиокеша не выполнено: {e}"),
        }
        self.emit_cache_stats();
    }

    fn emit_cache_stats(&self) {
        let totals = self.downloads.totals().unwrap_or_else(|e| {
            log::warn!("суммы аудиокеша не прочитаны: {e}");
            storage::CacheTotals::default()
        });
        self.emit(CoreEvent::CacheStats {
            ephemeral_bytes: totals.ephemeral_bytes,
            pinned_bytes: totals.pinned_bytes,
            limit_bytes: self.downloads.limit_bytes(),
        });
    }

    /// Событие менеджера: коалесцирование рассылки, вытеснение при готовом файле, ожидание воспроизведения.
    fn handle_transfer(&mut self, ev: TransferEvent) {
        let absorbed = self.downloads.absorb(ev);
        if !absorbed.ready.is_empty() || !absorbed.failed.is_empty() {
            self.playlist_download_progress(&absorbed.ready, &absorbed.failed);
        }
        self.flush_transfers(absorbed.urgent);
        if !absorbed.removed.is_empty() {
            self.emit_rows_for(&absorbed.removed);
            self.emit_cache_stats();
        }
        if !absorbed.ready.is_empty() {
            self.enforce_cache();
        }
        if absorbed.urgent {
            self.check_pending();
        }
        self.check_live();
        // Загрузка играющего трека завершилась (или сорвалась): перемотка снова обычная.
        if let Some(l) = &self.live {
            let snap = l.feed.snapshot();
            if snap.done || snap.failed || self.downloads.item(l.transfer_id).is_none() {
                self.live = None;
            }
        }
        if !absorbed.ready.is_empty() {
            self.refresh_preload();
        }
    }

    /// Отдаёт накопленные изменения загрузок. `force` — сразу, минуя интервал 250 мс.
    fn flush_transfers(&mut self, force: bool) {
        let items = self.downloads.flush(Instant::now(), force);
        if items.is_empty() {
            return;
        }
        let candidates: Vec<CandidateId> = items.iter().map(|i| i.candidate_id).collect();
        let revision = self.bump();
        self.emit(CoreEvent::TransfersUpdated { revision, items });
        self.emit_rows_for(&candidates);
    }

    /// Строки очереди с кандидатами из набора и ожидающее вхождение: обновляются вместе с загрузками.
    fn emit_rows_for(&mut self, candidates: &[CandidateId]) {
        let pending_entry = self.pending.map(|p| p.entry_id);
        let entries: Vec<&QueueEntry> = self
            .queue
            .entries()
            .iter()
            .filter(|e| Some(e.entry_id) == pending_entry || e.candidate_id.is_some_and(|c| candidates.contains(&c)))
            .collect();
        let ops: Vec<QueueDeltaOp> = self
            .rows_for_entries(&entries)
            .into_iter()
            .map(|row| QueueDeltaOp::UpdateRow { entry_id: row.entry_id, row })
            .collect();
        if ops.is_empty() {
            return;
        }
        let revision = self.bump();
        self.emit(CoreEvent::QueueDelta { revision, ops });
    }

    fn start_download(&mut self, candidate: CandidateId, pin_offline: bool) {
        // Временный кандидат поиска сначала сохраняется в БД: загрузка пишет строки по постоянному id.
        let Some((recording, candidate)) = self.promote_candidate_now(candidate) else { return };
        // Источник разрешает только слушать (SoundCloud): качаем ту же запись из другого источника.
        if self.download_forbidden(candidate) {
            self.download_via_substitute(recording, candidate, pin_offline, false);
            return;
        }
        let recording = match self.db.recording_for_candidate(candidate) {
            Ok(Some(id)) => id,
            Ok(None) => {
                self.error(tr("Источник записи не найден: загрузка не запущена"));
                return;
            }
            Err(e) => {
                self.error(trf("Источник записи не прочитан: {}", &[&e]));
                return;
            }
        };
        // Адаптер отвечает десятки секунд (сам качает файл): ссылку спрашивает фоновый поток, иначе
        // на это время вставало всё ядро — пауза, перемотка, очередь. Подмена из тестов отвечает сразу.
        if self.downloads.resolver().is_none() {
            if let Some(pin) = self.single_downloads.get_mut(&candidate) {
                *pin |= pin_offline;
                return;
            }
            match self.spawn_resolve_for(candidate, ResolvePurpose::Single { recording_id: recording }, true) {
                Ok(_) => {
                    self.single_downloads.insert(candidate, pin_offline);
                }
                Err(e) => self.error(trf("Загрузка не запущена: {}", &[&e])),
            }
            return;
        }
        let spec = self.fetch_spec(candidate, true);
        self.enqueue_single(candidate, recording, spec, pin_offline);
    }

    /// Ссылка для загрузки одного трека получена (или нет): ставит загрузку либо показывает ошибку.
    fn enqueue_single(&mut self, candidate: CandidateId, recording: RecordingId, spec: anyhow::Result<FetchSpec>, pin_offline: bool) {
        match spec.and_then(|spec| self.downloads.enqueue(candidate, recording, spec, pin_offline)) {
            Ok(id) => self.downloads.mark_explicit(id),
            Err(e) => self.error(trf("Загрузка не запущена: {}", &[&e])),
        }
    }

    fn pin_candidate(&mut self, candidate: CandidateId, pinned: bool) {
        let Some((_, candidate)) = self.promote_candidate_now(candidate) else { return };
        match self.downloads.set_pinned(candidate, pinned) {
            Ok(()) => {}
            // Файла ещё нет: закрепление означает загрузку с закреплением.
            Err(transfer::TransferError::NotCached(_)) if pinned => self.start_download(candidate, true),
            Err(transfer::TransferError::NotCached(_)) => {}
            Err(e) => self.error(trf("Закрепление не выполнено: {}", &[&e])),
        }
        self.emit_cache_stats();
    }

    /// Ставит загрузку удалённого кандидата для воспроизведения. Очередь пока указывает на прежнее
    /// активное вхождение, которое может ещё звучать.
    fn start_pending_play(&mut self, entry: QueueEntry, candidate: CandidateId) {
        if let Some(p) = self.pending
            && p.candidate_id == candidate
        {
            // Тот же файл уже грузится: ожидание переносится на это вхождение.
            self.pending = Some(PendingPlay { entry_id: entry.entry_id, ..p });
            self.emit_rows_for(&[]);
            return;
        }
        if let Some(r) = self.resolving
            && r.candidate == candidate
        {
            self.resolving = Some(Resolving { entry_id: entry.entry_id, ..r });
            return;
        }
        self.abandon_pending();
        let prev_status = self.status;
        self.pending_paused = false;
        // Настоящий источник отвечает в отдельном потоке (адаптер может качать файл минуту):
        // ядро не стоит, пауза и поиск работают.
        if self.downloads.resolver().is_none() {
            self.resolve_gen += 1;
            let generation = self.resolve_gen;
            // Этот трек уже запрашивается фоновой подкачкой: второй запрос не шлём, ждём её ответа.
            if self.prefetch_resolving.contains(&candidate) {
                self.resolving =
                    Some(Resolving { entry_id: entry.entry_id, candidate, generation, prev_status, via_prefetch: true });
                self.clear_preloaded();
                self.status = PlaybackStatus::PreparingPending;
                self.error_reason = None;
                self.playback_changed();
                return;
            }
            let purpose = ResolvePurpose::Play { entry_id: entry.entry_id, generation, prev_status };
            match self.spawn_resolve(candidate, purpose) {
                Ok(cancel) => {
                    self.play_cancel = Some(cancel);
                    self.resolving =
                        Some(Resolving { entry_id: entry.entry_id, candidate, generation, prev_status, via_prefetch: false });
                    self.clear_preloaded();
                    self.status = PlaybackStatus::PreparingPending;
                    self.error_reason = None;
                    self.playback_changed();
                }
                Err(e) => self.fail_playback(entry.entry_id, ReasonCode::MetadataOnlyNoAudio, trf("Трек не загружается: {}", &[&e])),
            }
            return;
        }
        let started = self
            .fetch_spec(candidate, false)
            .and_then(|spec| self.downloads.enqueue(candidate, entry.recording_id, spec, false));
        self.enqueue_pending(entry, candidate, prev_status, started);
    }

    /// Загрузка для воспроизведения поставлена (или нет): переходим к ожиданию файла.
    fn enqueue_pending(
        &mut self,
        entry: QueueEntry,
        candidate: CandidateId,
        prev_status: PlaybackStatus,
        started: anyhow::Result<TransferId>,
    ) {
        match started {
            Ok(transfer_id) => {
                self.clear_preloaded();
                self.pending =
                    Some(PendingPlay { entry_id: entry.entry_id, candidate_id: candidate, transfer_id, prev_status });
                self.status = PlaybackStatus::PreparingPending;
                self.error_reason = None;
                self.playback_changed();
                self.emit_rows_for(&[candidate]);
                // Файл мог быть готов уже сейчас (гонка с событием).
                self.check_pending();
            }
            Err(e) => self.fail_playback(entry.entry_id, ReasonCode::MetadataOnlyNoAudio, trf("Трек не загружается: {}", &[&e])),
        }
    }

    /// Начало воспроизведения до конца загрузки: скачано достаточно байт — открываем `.part`.
    /// Если плеер отказался, ждём полный файл (обычный путь `check_pending`).
    fn check_live(&mut self) {
        let Some(p) = self.pending else { return };
        if !self.player.supports_live() || self.live_refused == Some(p.transfer_id) {
            return;
        }
        // Перенос с середины трека ждёт файл целиком: в скачиваемом перемотать вперёд нельзя, а музыка пока играет там.
        if self.handoff_entry() == Some(p.entry_id) && self.handoff_position().is_some() {
            return;
        }
        if self.room_position(p.entry_id).is_some_and(|ms| ms > rooms::LIVE_JOIN_MS) {
            return;
        }
        let Some((path, feed)) = self.downloads.live(p.transfer_id) else { return };
        let snap = feed.snapshot();
        if snap.failed || (snap.written < LIVE_START_BYTES && !snap.done) {
            return;
        }
        let Some(entry) = self.queue.get(p.entry_id).cloned() else { return };
        self.pending = None;
        self.start_track(entry, Some(OpenTarget::Live(path, Arc::clone(&feed))));
        if self.status == PlaybackStatus::Error {
            // `.part` не открылся: возвращаемся к ожиданию полной загрузки.
            log::warn!("воспроизведение по мере загрузки не началось, ждём файл целиком");
            self.live_refused = Some(p.transfer_id);
            self.pending = Some(p);
            self.status = PlaybackStatus::PreparingPending;
            self.error_reason = None;
            self.playback_changed();
        } else {
            // Только после удачного открытия: иначе нажатая при ожидании пауза терялась бы и полный файл начинал играть.
            self.apply_pending_pause();
            self.live = Some(LivePlay { transfer_id: p.transfer_id, feed });
        }
        self.emit_rows_for(&[p.candidate_id]);
    }

    /// Смотрит состояние ожидающей загрузки: готово — играем, ошибка — отказ, отмена — прежний статус.
    fn check_pending(&mut self) {
        let Some(p) = self.pending else { return };
        let Some(item) = self.downloads.item(p.transfer_id) else { return };
        match item.phase {
            TransferPhase::Ready => {
                self.pending = None;
                self.emit_rows_for(&[p.candidate_id]);
                if self.queue.get(p.entry_id).is_none() {
                    self.status = p.prev_status;
                    self.playback_changed();
                } else {
                    self.play_entry(p.entry_id);
                    self.apply_pending_pause();
                }
            }
            TransferPhase::Failed => {
                self.pending = None;
                self.emit_rows_for(&[p.candidate_id]);
                self.fail_playback(p.entry_id, item.reason_code, trf("Не удалось загрузить трек: {}", &[&format!("{:?}", item.reason_code)]));
            }
            TransferPhase::Cancelled => {
                self.pending = None;
                self.pending_paused = false;
                self.emit_rows_for(&[p.candidate_id]);
                self.status = p.prev_status;
                self.playback_changed();
            }
            _ => {}
        }
    }

    /// Отказ от ожидания: загрузка отменяется, если её не запрашивали явно, статус возвращается.
    fn abandon_pending(&mut self) {
        if let Some(r) = self.resolving.take() {
            self.resolve_gen += 1;
            // Свой запрос прерываем; чужую подкачку (`via_prefetch`) — нет: её файл ещё пригодится.
            if !r.via_prefetch
                && let Some(cancel) = self.play_cancel.take()
            {
                cancel.store(true, Ordering::SeqCst);
            }
            self.pending_paused = false;
            if self.status == PlaybackStatus::PreparingPending && self.pending.is_none() {
                // Прежний статус: трек, который играл до выбора отменённого, продолжает играть.
                self.status = r.prev_status;
                self.playback_changed();
            }
        }
        let Some(p) = self.pending.take() else { return };
        self.downloads.abandon(p.transfer_id);
        self.emit_rows_for(&[p.candidate_id]);
        if self.status == PlaybackStatus::PreparingPending {
            self.status = p.prev_status;
            self.playback_changed();
        }
    }

    /// Ошибка воспроизведения: плеер останавливается, статус Error с причиной.
    fn fail_playback(&mut self, entry: QueueEntryId, reason: ReasonCode, message: String) {
        // Как при «Стоп»: место прежнего трека запоминается, ожидание паузы и растущий файл забываются.
        self.save_track_resume();
        self.live = None;
        let paused = std::mem::take(&mut self.pending_paused);
        self.record_history();
        let _ = self.player.stop();
        self.preloaded = None;
        self.pending_preloads.clear();
        self.status = PlaybackStatus::Error;
        self.error_reason = Some(reason);
        self.entry_error(entry, message);
        self.playback_changed();
        self.wave_skip_failed(entry, paused);
    }

    fn prefetch_remote(&mut self, entry: &QueueEntry) {
        let Some(c) = self.remote_candidate(entry) else { return };
        if !self.downloads.begin_prefetch(c) {
            return;
        }
        if self.downloads.resolver().is_none() {
            // Этот же трек уже запрашивается для воспроизведения: второй запрос не нужен.
            if self.resolving.is_some_and(|r| r.candidate == c) {
                return;
            }
            match self.spawn_resolve(c, ResolvePurpose::Prefetch { recording_id: entry.recording_id }) {
                Ok(_) => {
                    self.prefetch_resolving.insert(c);
                }
                Err(e) => log::warn!("фоновая загрузка следующего трека не поставлена: {e}"),
            }
            return;
        }
        let started = self
            .fetch_spec(c, false)
            .and_then(|spec| self.downloads.enqueue(c, entry.recording_id, spec, false));
        if let Err(e) = started {
            log::warn!("фоновая загрузка следующего трека не поставлена: {e}");
        }
    }

    /// Докачанные миниатюры выдачи для сохранённых записей без обложки: в БД и в интерфейс.
    fn apply_promoted_covers(&mut self) {
        let ready = self.remote.take_promoted_covers();
        let mut changed = false;
        for (recording_id, key) in ready {
            match self.db.set_recording_cover(recording_id, &key.0, 0, storage::SEARCH_COVER_SOURCE) {
                Ok(true) => {
                    self.cover_applied(recording_id, key.0);
                    changed = true;
                }
                Ok(false) => {}
                Err(e) => log::warn!("обложка из выдачи не сохранена: {e}"),
            }
        }
        // Плитка плейлиста берёт обложку первой записи: список плейлистов присылаем заново.
        if changed {
            self.send_playlists();
        }
    }

    /// Плейлист сервиса получен: треки сохраняются как сетевые записи и встают в просмотр, открытый
    /// при запросе (`open_adapter_preview`). Просмотр уже закрыли — ответ не нужен.
    fn finish_adapter_import(
        &mut self,
        adapter_id: String,
        service: String,
        id_or_url: String,
        result: Result<adapter_host::PlaylistDump, String>,
    ) {
        let Some(playlist_id) = self.take_adapter_load(&adapter_id, &service, &id_or_url) else { return };
        // Ответ получен: запись о запросе больше не нужна.
        self.adapters.cancel_playlist(&adapter_id, &service, &id_or_url);
        let title_svc = self.adapters.service_title(&adapter_id, &service);
        let state = match result {
            Err(message) => AdapterImportState::Failed { message },
            Ok(dump) if dump.tracks.is_empty() => {
                AdapterImportState::Failed { message: tr("В плейлисте нет доступных треков").to_owned() }
            }
            Ok(dump) => {
                let mut items = Vec::with_capacity(dump.tracks.len());
                let mut covers: Vec<(RecordingId, String)> = Vec::new();
                for t in &dump.tracks {
                    let (rec, cand) = crate::adapters::import_rows(&adapter_id, &service, &title_svc, t);
                    match self.db.promote_remote(None, Some(&rec), std::slice::from_ref(&cand)) {
                        Ok(p) => {
                            if let Some(url) = t.cover_url.as_deref().filter(|u| u.starts_with("https://")) {
                                covers.push((p.recording_id, url.to_owned()));
                            }
                            items.push(storage::NewPlaylistItem {
                                recording_id: p.recording_id,
                                preferred_candidate_id: p.candidates.first().copied(),
                                source_key: None,
                                raw_import_ref: t.page_url.clone(),
                            });
                        }
                        Err(e) => log::warn!("трек импорта не сохранён: {e}"),
                    }
                }
                let name = if dump.title.trim().is_empty() { format!("Из {title_svc}") } else { dump.title.trim().to_owned() };
                if let Err(e) = self.db.rename_playlist(playlist_id, &name) {
                    log::warn!("название просмотра не обновлено: {e}");
                }
                match self.db.add_playlist_items(playlist_id, &items) {
                    Ok(_) => {
                        // Обложки треков из выдачи сервиса (у SoundCloud без обложки — аватар автора).
                        if !covers.is_empty() {
                            let pid = core_model::adapter_provider_id(&adapter_id, &service);
                            self.remote.fetch_saved_covers(&pid, &title_svc, covers);
                            self.apply_promoted_covers();
                        }
                        self.playlist_changed(playlist_id);
                        AdapterImportState::Done { playlist_id, title: name, count: items.len() as u32 }
                    }
                    Err(e) => AdapterImportState::Failed { message: trf("Треки не добавлены: {}", &[&e]) },
                }
            }
        };
        self.emit(CoreEvent::AdapterImport { adapter_id, service, state });
    }

    /// Запрос ссылки у источника в отдельном потоке; ответ придёт как `Msg::Resolved`.
    /// Возвращает флаг отмены запроса.
    fn spawn_resolve(&self, candidate: CandidateId, purpose: ResolvePurpose) -> anyhow::Result<Arc<AtomicBool>> {
        self.spawn_resolve_for(candidate, purpose, false)
    }

    fn spawn_resolve_for(&self, candidate: CandidateId, purpose: ResolvePurpose, for_download: bool) -> anyhow::Result<Arc<AtomicBool>> {
        let job = self.remote.resolve_job(&self.db, candidate, for_download)?;
        let cancel = job.cancel_flag();
        let tx = self.self_tx.clone();
        thread::Builder::new().name("source-resolve".into()).spawn(move || {
            let result = job.run().map(|(spec, _)| FetchSpec::from(spec)).map_err(|e| e.to_string());
            let _ = tx.send(Msg::Resolved { purpose, candidate, result });
        })?;
        Ok(cancel)
    }

    /// Ставит явную загрузку с закреплением офлайн, не останавливая ядро: ссылку у источника
    /// спрашивает фоновый поток, по одной за раз. Возвращает `false`, если загрузку не поставить.
    fn queue_pinned_download(&mut self, candidate: CandidateId, recording_id: RecordingId) -> bool {
        if self.bulk_pending.contains_key(&candidate) {
            return true;
        }
        if self.download_forbidden(candidate) {
            return self.download_via_substitute(recording_id, candidate, true, true);
        }
        // Подменённый резолвер (тесты) отвечает сразу — обычный путь.
        if self.downloads.resolver().is_some() {
            self.start_download(candidate, true);
            return true;
        }
        let job = match self.remote.resolve_job(&self.db, candidate, true) {
            Ok(job) => job,
            Err(e) => {
                log::warn!("загрузка {candidate:?} не поставлена: {e}");
                return false;
            }
        };
        if self.bulk_resolver.is_none() {
            let (tx, rx) = mpsc::channel::<(CandidateId, ResolvePurpose, crate::remote_search::ResolveJob)>();
            let rx = Arc::new(std::sync::Mutex::new(rx));
            // Два запроса одновременно — столько же, сколько параллельных загрузок: быстрее, чем
            // по одному, и не настолько часто, чтобы сервис посчитал это злоупотреблением.
            for i in 0..BULK_RESOLVE_THREADS {
                let (rx, core_tx) = (rx.clone(), self.self_tx.clone());
                let spawned = thread::Builder::new().name(format!("bulk-resolve-{i}")).spawn(move || {
                    loop {
                        let next = rx.lock().ok().and_then(|r| r.recv().ok());
                        let Some((candidate, purpose, job)) = next else { break };
                        let cancel = job.cancel_flag();
                        let result = job.run().map(|(spec, _)| FetchSpec::from(spec)).map_err(|e| e.to_string());
                        // Отменённый запрос молчит: «Скачать всё» могли нажать снова, и его ответ
                        // засчитался бы новому запросу того же трека как ошибка.
                        if cancel.load(Ordering::SeqCst) {
                            continue;
                        }
                        if core_tx.send(Msg::Resolved { purpose, candidate, result }).is_err() {
                            break;
                        }
                    }
                });
                if let Err(e) = spawned {
                    log::warn!("поток загрузок не запущен: {e}");
                    if i == 0 {
                        return false;
                    }
                }
            }
            self.bulk_resolver = Some(tx);
        }
        let cancel = job.cancel_flag();
        let sent = self
            .bulk_resolver
            .as_ref()
            .is_some_and(|tx| tx.send((candidate, ResolvePurpose::Download { recording_id }, job)).is_ok());
        if sent {
            self.bulk_pending.insert(candidate, cancel);
        }
        sent
    }

    fn on_resolved(&mut self, purpose: ResolvePurpose, candidate: CandidateId, result: Result<FetchSpec, String>) {
        match purpose {
            ResolvePurpose::Download { recording_id } => {
                self.bulk_pending.remove(&candidate);
                // «Скачать всё» отменили, пока источник отвечал.
                if !self.playlist_download_wants(candidate) {
                    return;
                }
                let started = result
                    .map_err(|e| anyhow::anyhow!(e))
                    .and_then(|spec| self.downloads.enqueue(candidate, recording_id, spec, true));
                match started {
                    Ok(id) => self.downloads.mark_explicit(id),
                    Err(e) => {
                        log::warn!("загрузка {candidate:?} не поставлена: {e}");
                        self.playlist_download_progress(&[], &[candidate]);
                    }
                }
                // Файл мог уже лежать в кеше: событие загрузки тогда не придёт.
                if self.downloads.is_cached(candidate) {
                    self.playlist_download_progress(&[candidate], &[]);
                }
                self.emit_cache_stats();
            }
            ResolvePurpose::Single { recording_id } => {
                let pin = self.single_downloads.remove(&candidate).unwrap_or(false);
                self.enqueue_single(candidate, recording_id, result.map_err(|e| anyhow::anyhow!(e)), pin);
                self.emit_cache_stats();
            }
            ResolvePurpose::Prefetch { .. }
                if self.prefetch_resolving.remove(&candidate)
                    && let Some(r) = self.resolving.filter(|r| r.candidate == candidate && r.via_prefetch) =>
            {
                // Воспроизведение ждало эту подкачку: её ответ — ответ для воспроизведения; заново спрашиваем источник только после временного сбоя сети.
                let purpose = ResolvePurpose::Play { entry_id: r.entry_id, generation: r.generation, prev_status: r.prev_status };
                if result.as_ref().map_or_else(|e| !transient_resolve_error(e), |_| true) {
                    self.on_resolved(purpose, candidate, result);
                    return;
                }
                // Подкачка сорвалась: спрашиваем источник уже для воспроизведения.
                if let Some(e) = result.err() {
                    log::warn!("фоновая подкачка не удалась, запрашиваем трек заново: {e}");
                }
                match self.spawn_resolve(candidate, purpose) {
                    Ok(cancel) => {
                        self.play_cancel = Some(cancel);
                        self.resolving = Some(Resolving { via_prefetch: false, ..r });
                    }
                    Err(e) => {
                        self.resolving = None;
                        self.fail_playback(r.entry_id, ReasonCode::MetadataOnlyNoAudio, trf("Трек не загружается: {}", &[&e]));
                    }
                }
            }
            ResolvePurpose::Prefetch { recording_id } => match result {
                Ok(spec) => {
                    if let Err(e) = self.downloads.enqueue(candidate, recording_id, spec, false) {
                        log::warn!("фоновая загрузка следующего трека не поставлена: {e}");
                    }
                }
                Err(e) => log::warn!("фоновая загрузка следующего трека: {e}"),
            },
            ResolvePurpose::Play { entry_id, generation, prev_status } => {
                // Устаревший ответ: пользователь уже выбрал другой трек или остановил.
                let Some(r) = self.resolving.filter(|r| r.generation == generation) else { return };
                self.resolving = None;
                let entry_id = if self.queue.get(r.entry_id).is_some() { r.entry_id } else { entry_id };
                let Some(entry) = self.queue.get(entry_id).cloned() else {
                    self.pending_paused = false;
                    self.status = prev_status;
                    self.playback_changed();
                    return;
                };
                let started = result
                    .map_err(|e| anyhow::anyhow!(e))
                    .and_then(|spec| self.downloads.enqueue(candidate, entry.recording_id, spec, false));
                self.enqueue_pending(entry, candidate, prev_status, started);
            }
        }
    }

    /// Трек открылся после ожидания: если во время ожидания нажали паузу — сразу пауза.
    fn apply_pending_pause(&mut self) {
        if std::mem::take(&mut self.pending_paused) {
            let _ = self.player.pause();
        }
    }

    /// Источник загрузки кандидата: подмена из `DownloadDeps` (тесты), иначе настоящий `resolve_spec`.
    fn fetch_spec(&self, candidate: CandidateId, for_download: bool) -> anyhow::Result<FetchSpec> {
        if let Some(resolver) = self.downloads.resolver() {
            return resolver.resolve(candidate, for_download);
        }
        let (spec, _provider) = self.remote.resolve_spec(&self.db, candidate, for_download)?;
        Ok(FetchSpec::from(spec))
    }

    /// Возвращает вхождение для перехода на трек `seq` и забывает более старые предзагрузки.
    /// `None`, если предзагрузки с таким `seq` не было.
    fn take_pending_preload(&mut self, seq: u64) -> Option<QueueEntryId> {
        while self.pending_preloads.front().is_some_and(|(s, _)| *s < seq) {
            self.pending_preloads.pop_front();
        }
        match self.pending_preloads.front() {
            Some(&(s, id)) if s == seq => {
                self.pending_preloads.pop_front();
                Some(id)
            }
            _ => None,
        }
    }

    fn handle_player(&mut self, e: PlayerEvent) {
        // Событие другого трека (устаревшее после `open` или перехода) не должно перезаписать
        // позицию и продвинуть очередь повторно. Переход (`TrackChanged`) разбирается отдельно.
        if !matches!(e, PlayerEvent::TrackChanged { .. }) && self.track_seq != Some(e.seq()) {
            log::debug!("событие плеера игнорируется: {e:?}, текущий трек {:?}", self.track_seq);
            return;
        }
        match e {
            PlayerEvent::Playing { position_ms, duration_ms, .. } => {
                self.status = PlaybackStatus::Playing;
                self.position_ms = position_ms;
                self.position_at_ms = self.now_ms();
                if duration_ms.is_some() {
                    self.duration_ms = duration_ms;
                }
                self.wave_sounds();
                self.playback_changed();
                self.preload_after_started();
            }
            // Прежний трек замолчал, пока готовится следующий: на экране остаётся «Подготовка…», а если
            // ожидание отменят, прежний трек окажется на паузе.
            PlayerEvent::Paused { position_ms, no_device: false, .. }
                if self.status == PlaybackStatus::PreparingPending && (self.pending.is_some() || self.resolving.is_some()) =>
            {
                self.position_ms = position_ms;
                self.position_at_ms = self.now_ms();
                if let Some(p) = self.pending.as_mut() {
                    p.prev_status = PlaybackStatus::Paused;
                }
                if let Some(r) = self.resolving.as_mut() {
                    r.prev_status = PlaybackStatus::Paused;
                }
            }
            PlayerEvent::Paused { position_ms, no_device, .. } => {
                self.status = PlaybackStatus::Paused;
                self.position_ms = position_ms;
                self.position_at_ms = self.now_ms();
                self.save_track_resume();
                if no_device {
                    self.error(tr("Устройство вывода звука отключено. Подключите его и нажмите «Играть»."));
                }
                self.playback_changed();
                self.preload_after_started();
            }
            PlayerEvent::Position { position_ms, duration_ms, .. } => {
                // UI интерполирует позицию сам; здесь только уточняем базу без события.
                // Но если интерфейс ушёл от звука больше чем на секунду (событие «играет» пришло
                // с опозданием), шлём позицию сразу, а не при следующей паузе.
                let drifted = self.status == PlaybackStatus::Playing
                    && self.expected_position_ms().abs_diff(position_ms) > POSITION_RESYNC_MS;
                // Позиция после перемотки (продолжение с места остановки) приходит ещё до старта:
                // звук идёт, только если позиция ушла вперёд.
                let advanced = position_ms > self.position_ms;
                self.position_ms = position_ms;
                self.position_at_ms = self.now_ms();
                if drifted {
                    log::warn!("время трека в интерфейсе отстало от звука: исправлено");
                    self.playback_changed();
                }
                // Позиция открытого трека идёт — значит, звук уже играет. Если событие «играет»
                // потерялось, статус застревал на «готовится», и внизу висело «Подготовка…».
                if advanced
                    && self.status == PlaybackStatus::PreparingPending
                    && self.pending.is_none()
                    && self.resolving.is_none()
                {
                    log::warn!("плеер играет без события «играет»: статус исправлен по позиции");
                    self.status = PlaybackStatus::Playing;
                    if duration_ms.is_some() {
                        self.duration_ms = duration_ms;
                    }
                    self.playback_changed();
                }
                if duration_ms.is_some() && self.duration_ms != duration_ms {
                    self.duration_ms = duration_ms;
                    self.playback_changed();
                }
                self.preload_after_started();
                // Место остановки — раз в несколько секунд, чтобы пережить и аварийное закрытие.
                if self.now_ms().saturating_sub(self.resume_saved_at_ms) >= RESUME_SAVE_EVERY_MS {
                    self.save_track_resume();
                }
                self.sleep_tick();
            }
            PlayerEvent::EndOfTrack { .. } if self.sleep_timer == Some(SleepPlan::EndOfTrack) => {
                // Таймер сна «после трека»: дальше не играем.
                self.radio_leave(true);
                self.wave_leave(true);
                self.clear_resume_active();
                self.record_history_ended(true);
                self.cancel_sleep_timer();
                let _ = self.player.stop();
                self.preloaded = None;
                self.pending_preloads.clear();
                self.status = PlaybackStatus::Stopped;
                self.position_ms = 0;
                self.position_at_ms = self.now_ms();
                self.playback_changed();
            }
            PlayerEvent::EndOfTrack { .. } => {
                self.radio_leave(true);
                self.wave_leave(true);
                self.clear_resume_active();
                self.record_history_ended(true);
                self.advance(true)
            }
            PlayerEvent::TrackChanged { seq, duration_ms } => {
                // Плеер уже играет подготовленный трек: очередь продвигаем без `open`.
                let Some(id) = self.take_pending_preload(seq) else {
                    log::debug!("переход плеера на трек {seq} без предзагрузки игнорируется");
                    return;
                };
                if self.queue.get(id).is_none() {
                    log::warn!("переход плеера к треку, которого нет в очереди");
                    return;
                }
                self.track_seq = Some(seq);
                if self.preloaded.as_ref().map(|(pid, _)| *pid) == Some(id) {
                    self.preloaded = None;
                }
                self.radio_leave(true);
                self.wave_leave(true);
                self.wave_sounds();
                // Прежний трек доигран до конца: его место остановки больше не нужно.
                self.clear_resume_active();
                self.record_history_ended(true);
                self.queue.set_active(Some(id));
                // Как в `start_track`: прежний живой (скачиваемый) трек уже не активен, плейлист запоминает трек.
                self.live = None;
                self.note_playlist_track(id);
                self.resume_done = false;
                self.resume_entry = None;
                let entry = self.queue.get(id).cloned();
                // Новый трек начался с начала: его старое место остановки забывается.
                if let Some(rid) = entry.as_ref().map(|e| e.recording_id)
                    && let Err(e) = self.db.clear_resume_position(rid)
                {
                    log::warn!("место остановки не сброшено: {e}");
                }
                self.listen = entry.map(|e| ListenSession::new(e.recording_id, self.entry_candidate(&e)));
                // Пауза, нажатая у самой границы, остаётся паузой: переход только меняет трек.
                if self.status != PlaybackStatus::Paused {
                    self.status = PlaybackStatus::Playing;
                }
                self.position_ms = 0;
                self.position_at_ms = self.now_ms();
                self.duration_ms = duration_ms;
                self.error_reason = None;
                self.persist_queue();
                self.playback_changed();
                self.refresh_preload();
                if let Some(rid) = self.queue.get(id).map(|e| e.recording_id) {
                    self.on_track_started(rid);
                    self.scrobble.now_playing(&self.db, rid);
                }
                // Радио и волна: как в `start_track`, дополнить очередь, когда впереди мало треков.
                self.radio_refill_check();
                self.wave_track_started();
            }
            PlayerEvent::Error { message, .. } => {
                self.status = PlaybackStatus::Error;
                self.error_reason = Some(ReasonCode::CorruptedAudio);
                let message = trf("Ошибка воспроизведения: {}", &[&message]);
                // Готовится уже другой трек — его очередь и решит.
                let failed = self.queue.active_id().filter(|_| self.pending.is_none() && self.resolving.is_none());
                match failed {
                    Some(id) => self.entry_error(id, message),
                    None => self.error(message),
                }
                self.playback_changed();
                if let Some(id) = failed {
                    self.wave_skip_failed(id, false);
                }
            }
        }
    }

    // ------------------------------------------------------------------ библиотека

    fn handle_library(&mut self, cmd: LibraryCommand) {
        match cmd {
            LibraryCommand::AddRoot { path } => {
                if let Err(e) = self.db.add_root(&path) {
                    self.error(trf("Не удалось добавить папку: {}", &[&e]));
                    return;
                }
                self.send_roots();
                self.update_watcher();
                self.start_scan();
            }
            LibraryCommand::RemoveRoot { path } => {
                if let Err(e) = self.db.remove_root(&path) {
                    self.error(trf("Не удалось убрать папку: {}", &[&e]));
                }
                self.send_roots();
                self.update_watcher();
                self.send_tracks(0, PAGE_LIMIT_MAX);
                self.send_favorites();
                self.send_history(HISTORY_LIMIT);
                self.send_artists();
                self.queue_reset();
            }
            LibraryCommand::Rescan => self.start_scan(),
            LibraryCommand::ListTracks { offset, limit } => self.send_tracks(offset, limit.min(PAGE_LIMIT_MAX)),
            LibraryCommand::SetFavorite { recording_id, favorite } => {
                let recording_id = if favorite {
                    let Some(persistent) = self.promote_recording_now(recording_id) else { return };
                    persistent
                } else {
                    recording_id
                };
                let was = |db: &Db| db.mix_tracks(&[recording_id]).is_ok_and(|r| r.iter().any(|r| r.favorite_at_ms.is_some()));
                let new_like = favorite && !was(&self.db);
                match self.db.set_favorite(recording_id, favorite) {
                    Ok(()) if new_like => {
                        self.radio_liked(recording_id);
                        self.wave_liked(recording_id);
                    }
                    Ok(()) => {}
                    Err(e) => self.error(trf("Не удалось изменить избранное: {}", &[&e])),
                }
                self.send_favorites();
            }
            LibraryCommand::ListFavorites => self.send_favorites(),
            LibraryCommand::MoveFavorite { recording_id, new_index } => {
                match self.db.move_favorite(recording_id, new_index) {
                    Ok(()) => self.send_favorites(),
                    Err(e) => self.error(trf("Трек не перемещён: {}", &[&e])),
                }
            }
            LibraryCommand::ListHistory { limit } => self.send_history(limit.min(PAGE_LIMIT_MAX)),
            LibraryCommand::ListAllHistory => {
                if let Some(rows) = self.history_rows(u32::MAX) {
                    self.emit(CoreEvent::Library(LibraryEvent::AllHistory { rows }));
                }
            }
            LibraryCommand::GetProfile(query) => match self.db.profile_summary(&query) {
                Ok(summary) => self.emit(CoreEvent::Library(LibraryEvent::Profile(summary))),
                Err(e) => self.error(trf("Не удалось посчитать профиль: {}", &[&e])),
            },
            LibraryCommand::RemoveHistoryEntry { recording_id, played_at_ms } => {
                match self.db.remove_history_entry(recording_id, played_at_ms) {
                    Ok(()) => self.send_history(HISTORY_LIMIT),
                    Err(e) => self.error(trf("Запись истории не удалена: {}", &[&e])),
                }
            }
            LibraryCommand::ClearHistory => {
                if let Err(e) = self.db.clear_history() {
                    self.error(trf("Не удалось очистить историю: {}", &[&e]));
                }
                self.mixes_forget();
                self.reactions_forget();
                self.send_history(HISTORY_LIMIT);
            }
            LibraryCommand::ListArtists => self.send_artists(),
            LibraryCommand::OpenArtist { name } => self.send_artist_detail(&name),
            LibraryCommand::GetStats { period, tz_offset_min } => self.send_stats(period, tz_offset_min),
            LibraryCommand::SearchLyrics { recording_id, provider } => self.search_lyrics(recording_id, provider),
            LibraryCommand::SetLyricsManual { recording_id, text } => self.set_lyrics_manual(recording_id, text),
            LibraryCommand::ResetLyrics { recording_id } => self.reset_lyrics(recording_id),
            LibraryCommand::SetLyricsOffset { recording_id, offset_ms } => self.set_lyrics_offset(recording_id, offset_ms),
            LibraryCommand::SetLyricsTransliterate { enabled } => self.set_lyrics_transliterate(enabled),
            other => self.handle_library_extra(other),
        }
    }

    fn send_artists(&self) {
        match self.db.list_artists() {
            Ok(rows) => self.emit(CoreEvent::Library(LibraryEvent::Artists { rows })),
            Err(e) => self.error(trf("Не удалось прочитать исполнителей: {}", &[&e])),
        }
    }

    fn send_artist_detail(&self, name: &str) {
        match self.db.artist_detail(name) {
            Ok(page) => self.emit(CoreEvent::Library(LibraryEvent::ArtistDetail {
                name: name.to_string(),
                albums: page.albums,
                tracks: page.tracks,
            })),
            Err(e) => self.error(trf("Не удалось открыть исполнителя: {}", &[&e])),
        }
    }

    fn send_tracks(&self, offset: u32, limit: u32) {
        let total = self.db.count_tracks().unwrap_or(0);
        match self.db.list_tracks(offset, limit) {
            Ok(rows) => self.emit(CoreEvent::Library(LibraryEvent::Tracks { offset, total, rows })),
            Err(e) => self.error(trf("Не удалось прочитать фонотеку: {}", &[&e])),
        }
    }

    fn send_favorites(&self) {
        match self.db.list_favorites() {
            Ok(rows) => self.emit(CoreEvent::Library(LibraryEvent::Favorites { rows })),
            Err(e) => self.error(trf("Не удалось прочитать избранное: {}", &[&e])),
        }
    }

    fn send_history(&self, limit: u32) {
        if let Some(rows) = self.history_rows(limit) {
            self.emit(CoreEvent::Library(LibraryEvent::History { rows }));
        }
    }

    fn history_rows(&self, limit: u32) -> Option<Vec<HistoryEntry>> {
        match self.db.list_history(limit) {
            Ok(rows) => Some(
                rows.into_iter()
                    .map(|h| HistoryEntry {
                        track: h.track,
                        played_at_ms: h.played_at_ms,
                        listened_ms: u64::try_from(h.listened_ms).unwrap_or(0),
                        completed: h.completed,
                    })
                    .collect(),
            ),
            Err(e) => {
                self.error(trf("Не удалось прочитать историю: {}", &[&e]));
                None
            }
        }
    }

    fn start_scan(&mut self) {
        if let Some(c) = self.scan_cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        let roots = match self.db.list_roots() {
            Ok(r) => r,
            Err(e) => return self.error(trf("Не удалось прочитать список папок: {}", &[&e])),
        };
        let known: Vec<_> =
            roots.iter().map(|r| (r.clone(), self.db.known_local_files(r).unwrap_or_default())).collect();
        let cancel = Arc::new(AtomicBool::new(false));
        self.scan_cancel = Some(cancel.clone());
        self.scan_gen += 1;
        let epoch = self.scan_gen;
        self.scan_totals = (0, 0, 0, 0);
        let tx = self.self_tx.clone();
        let covers_dir = self.covers_dir.clone();
        let spawned = thread::Builder::new().name("library-scan".into()).spawn(move || {
            scan_worker(epoch, known, covers_dir, cancel, tx);
        });
        if let Err(e) = spawned {
            self.error(trf("Не удалось запустить сканирование: {}", &[&e]));
        }
    }

    fn handle_scan_batch(&mut self, root: &str, tracks: &[ScannedTrack]) {
        match self.db.upsert_local_tracks(root, tracks) {
            Ok(ids) => self.scan_totals.1 += ids.len() as u32,
            Err(e) => self.error(trf("Ошибка записи в фонотеку: {}", &[&e])),
        }
        let (scanned, added, updated, removed) = self.scan_totals;
        self.emit(CoreEvent::Library(LibraryEvent::ScanProgress { scanned, added, updated, removed, done: false }));
    }

    fn handle_scan_root_done(&mut self, root: &str, seen: &HashSet<String>, scanned: u32) {
        self.scan_totals.0 += scanned;
        match self.db.remove_local_files_not_in(root, seen) {
            Ok(n) => self.scan_totals.3 += n,
            Err(e) => self.error(trf("Ошибка очистки фонотеки: {}", &[&e])),
        }
    }

    fn handle_scan_finished(&mut self, failed_roots: Vec<(String, String)>) {
        self.scan_cancel = None;
        for (root, err) in failed_roots {
            self.error(trf("Папка «{}» не просканирована: {}", &[&root, &err]));
        }
        let (scanned, added, updated, removed) = self.scan_totals;
        self.emit(CoreEvent::Library(LibraryEvent::ScanProgress { scanned, added, updated, removed, done: true }));
        self.send_tracks(0, PAGE_LIMIT_MAX);
        self.send_favorites();
        self.send_history(HISTORY_LIMIT);
        self.send_artists();
        self.queue_reset();
        // Появились новые записи без обложек: фоновый проход начинаем заново.
        self.restart_background_pass();
    }

    // ------------------------------------------------------------------ метаданные из сети

    /// Запись начала звучать: текст из кеша показываем сразу; сетевые запросы — только при включённой настройке.
    fn on_track_started(&mut self, recording_id: RecordingId) {
        self.lyrics_recording = Some(recording_id);
        let cached = match self.db.lyrics_get(recording_id) {
            Ok(row) => row,
            Err(e) => {
                log::warn!("тексты не прочитаны: {e}");
                None
            }
        };
        // Свой текст не заменяем автопоиском никогда (только «Обновить» или «Сбросить»).
        let fresh = cached.as_ref().is_some_and(|r| r.source == SOURCE_MANUAL || is_fresh(r.fetched_at_ms, unix_ms()));
        // Текст из кеша (в том числе негативный результат) сразу. Без кеша событие о тексте придёт
        // только с результатом запроса: UI показывает «Загрузка…». Если сеть выключена, текста не будет.
        let cache_hit = cached.is_some();
        if let Some(row) = &cached {
            let lyrics = lyrics_data(row, self.lyrics_offset(recording_id));
            self.emit(CoreEvent::Library(LibraryEvent::Lyrics { recording_id, lyrics }));
        }
        if !self.online_metadata {
            if !cache_hit {
                self.emit(CoreEvent::Library(LibraryEvent::Lyrics { recording_id, lyrics: None }));
            }
            return;
        }
        match self.recording_meta(recording_id) {
            Some(meta) => {
                if !fresh {
                    self.request_lyrics(&meta, false);
                }
                self.request_cover(&meta, false, None);
            }
            None if !cache_hit => {
                self.emit(CoreEvent::Library(LibraryEvent::Lyrics { recording_id, lyrics: None }));
            }
            None => {}
        }
    }

    /// Кнопка «Обновить»: текст и обложка (или определение исполнителя), мимо кеша.
    fn refresh_metadata(&mut self, recording_id: RecordingId) {
        if !self.online_metadata {
            log::info!("обновление метаданных пропущено: сеть отключена настройкой");
            return;
        }
        let Some(meta) = self.recording_meta(recording_id) else { return };
        self.request_lyrics(&meta, true);
        self.request_cover(&meta, true, None);
    }

    /// Переключение `metadata.online`. Выключение отменяет очередь и неприменённые результаты.
    fn set_online_metadata(&mut self, enabled: bool) {
        self.online_metadata = enabled;
        self.save_setting("metadata.online", if enabled { "1" } else { "0" });
        self.enrich_epoch += 1;
        self.enricher.set_epoch(self.enrich_epoch);
        self.cancel_playlist_refresh();
        self.restart_background_pass();
        if enabled && let Some(id) = self.queue.active().map(|e| e.recording_id) {
            self.on_track_started(id);
        }
        self.send_full_snapshot();
    }

    /// Новый фоновый проход с начала библиотеки. Задания прежнего прохода отбрасываются.
    fn restart_background_pass(&mut self) {
        self.bg_gen += 1;
        self.bg_running = false;
        self.bg_done = false;
        self.bg_cursor = 0;
        self.enricher.clear_background();
        self.pump_background();
    }

    /// Ставит следующее фоновое задание: по одному, только если предыдущее завершено.
    /// Проходит записи без обложки и записи с неизвестным исполнителем (их ищем по сети).
    fn pump_background(&mut self) {
        if !self.online_metadata || self.bg_running || self.bg_done {
            return;
        }
        loop {
            let next = match self.db.next_recording_to_enrich(self.bg_cursor) {
                Ok(next) => next,
                Err(e) => {
                    log::warn!("фоновый поиск обложек остановлен: {e}");
                    self.bg_done = true;
                    self.flush_library_lists(true);
                    return;
                }
            };
            let Some(id) = next else {
                self.bg_done = true;
                self.flush_library_lists(true);
                log::info!("фоновый поиск обложек завершён");
                return;
            };
            let pass = self.bg_gen;
            let submitted = match self.recording_meta(id) {
                Some(meta) => self.request_cover(&meta, false, Some(pass)),
                None => false,
            };
            if submitted {
                self.bg_running = true;
                return;
            }
            self.bg_cursor = id.0;
        }
    }

    /// Задания обновления плейлиста для записи (текст и обложка мимо кеша, в пакетную очередь).
    /// Возвращает, сколько заданий поставлено (сколько ответов ждать).
    fn submit_refresh_jobs(&mut self, id: RecordingId) -> u8 {
        let Some(meta) = self.recording_meta(id) else { return 0 };
        let mut jobs = 0;
        self.enricher.submit_batch(self.lyrics_job(&meta, true));
        jobs += 1;
        if let Some(job) = self.cover_job(&meta, true, None) {
            self.enricher.submit_batch(job);
            jobs += 1;
        }
        jobs
    }

    fn request_lyrics(&mut self, meta: &RecordingMeta, force: bool) {
        let job = self.lyrics_job(meta, force);
        self.enricher.submit(job, true);
    }

    fn lyrics_job(&self, meta: &RecordingMeta, force: bool) -> Job {
        self.lyrics_job_for(meta, force, None)
    }

    /// Задание текста; `only` — один источник (ручной поиск), None — все.
    fn lyrics_job_for(&self, meta: &RecordingMeta, force: bool, only: Option<LyricsKind>) -> Job {
        let queries: Vec<LyricsQuery> = title_artist_variants(&meta.title, &meta.artist)
            .into_iter()
            .map(|(title, artist)| LyricsQuery {
                title,
                artist,
                album: (!meta.album.is_empty()).then(|| meta.album.clone()),
                duration_ms: meta.duration_ms,
            })
            .collect();
        let keys: Vec<_> = queries.iter().flat_map(lyrics_cache_keys).collect();
        let snapshot = if force { Snapshot::new() } else { self.snapshot_for(&keys) };
        Job { epoch: self.enrich_epoch, kind: JobKind::Lyrics { recording_id: meta.recording_id, queries, snapshot, only, forced: force } }
    }

    /// `background` — номер прохода для фонового задания; None — срочное (текущий трек).
    /// Ставит задание обложки и/или определения исполнителя. Возвращает false, если делать нечего:
    /// у записи уже есть обложка и исполнитель известен.
    fn request_cover(&mut self, meta: &RecordingMeta, force: bool, background: Option<u64>) -> bool {
        match self.cover_job(meta, force, background) {
            Some(job) => {
                self.enricher.submit(job, background.is_none());
                true
            }
            None => false,
        }
    }

    /// Задание обложки и/или определения исполнителя; None — делать нечего.
    fn cover_job(&self, meta: &RecordingMeta, force: bool, background: Option<u64>) -> Option<Job> {
        let want = Want {
            cover: meta.cover_key.is_none() || meta.cover_provisional,
            identity: meta.artist == UNKNOWN_ARTIST,
        };
        if !want.cover && !want.identity {
            return None;
        }
        let queries: Vec<TrackQuery> = title_artist_variants(&meta.title, &meta.artist)
            .into_iter()
            .map(|(title, artist)| TrackQuery { title, artist, duration_ms: meta.duration_ms, isrc: meta.isrc.clone() })
            .collect();
        let keys: Vec<_> = queries.iter().flat_map(cover_cache_keys).collect();
        let snapshot = if force {
            Snapshot::new()
        } else {
            let mut snapshot = self.snapshot_for(&keys);
            // Второй проход: релизы из закешированных ответов MusicBrainz → ответы Cover Art Archive.
            let caa_keys = caa_cache_keys(&snapshot);
            snapshot.extend(self.snapshot_for(&caa_keys));
            snapshot
        };
        // Трек SoundCloud/YouTube без обложки: если каталоги ничего не дадут, возьмём обложку страницы.
        let page_url = if meta.cover_key.is_none() {
            self.db.recording_page_url(meta.recording_id).unwrap_or_else(|e| {
                log::warn!("ссылка на страницу трека не прочитана: {e}");
                None
            })
        } else {
            None
        };
        Some(Job {
            epoch: self.enrich_epoch,
            kind: JobKind::Cover { recording_id: meta.recording_id, queries, snapshot, background, want, page_url },
        })
    }

    /// Свежие (не старше 30 дней) ответы из кеша для ключей задания.
    fn snapshot_for(&self, keys: &[(&'static str, String)]) -> Snapshot {
        let now = unix_ms();
        let mut snapshot = Snapshot::new();
        for (service, key) in keys {
            match self.db.cache_get(service, key) {
                Ok(Some(entry)) if is_fresh(entry.fetched_at_ms, now) => {
                    snapshot.insert(((*service).to_owned(), key.clone()), entry.body);
                }
                Ok(_) => {}
                Err(e) => log::warn!("кеш метаданных не прочитан: {e}"),
            }
        }
        snapshot
    }

    fn recording_meta(&self, id: RecordingId) -> Option<RecordingMeta> {
        match self.db.recording_meta(id) {
            Ok(meta) => meta,
            Err(e) => {
                log::warn!("запись не прочитана: {e}");
                None
            }
        }
    }

    fn apply_cache(&self, puts: Vec<crate::enrich::CachePut>) {
        for p in puts {
            if let Err(e) = self.db.cache_put(p.service, &p.key, &p.body, unix_ms()) {
                log::warn!("кеш метаданных не сохранён: {e}");
            }
        }
    }

    /// Результат потока обогащения. Кеш сохраняется всегда; данные записей — только для текущей эпохи.
    fn handle_enrich(&mut self, result: EnrichResult) {
        match result {
            EnrichResult::Lyrics { epoch, recording_id, outcome, cache, forced } => {
                self.apply_cache(cache);
                let refresh_answer = epoch == self.enrich_epoch;
                let current = epoch == self.enrich_epoch
                    && self.online_metadata
                    && self.lyrics_recording == Some(recording_id);
                match outcome {
                    // Загрузка завершилась без текста: UI выходит из состояния «Загрузка…». Уже сохранённый
                    // текст остаётся на экране: сбой сети — не повод его прятать.
                    Err(e) => {
                        log::warn!("текст не получен: {e}");
                        if current {
                            let offset = self.lyrics_offset(recording_id);
                            let lyrics = self.db.lyrics_get(recording_id).ok().flatten().and_then(|r| lyrics_data(&r, offset));
                            self.emit(CoreEvent::Library(LibraryEvent::Lyrics { recording_id, lyrics }));
                        }
                    }
                    Ok(summary) => {
                        let mut row = lyrics_row(summary, unix_ms());
                        // «Не найдено» не стирает текст, а автопоиск не меняет его и на худший (синхронный на
                        // обычный): часть источников могла не ответить. Для «начать заново» есть «Сбросить».
                        let rank = lyrics_rank(&row);
                        if let Ok(Some(old)) = self.db.lyrics_get(recording_id)
                            && lyrics_rank(&old) > rank
                            && (rank == 0 || !forced)
                        {
                            row = LyricsRow { fetched_at_ms: row.fetched_at_ms, ..old };
                        }
                        if let Err(e) = self.db.lyrics_put(recording_id, &row) {
                            log::warn!("текст не сохранён: {e}");
                        }
                        if current {
                            let lyrics = lyrics_data(&row, self.lyrics_offset(recording_id));
                            self.emit(CoreEvent::Library(LibraryEvent::Lyrics { recording_id, lyrics }));
                        }
                    }
                }
                self.flush_library_lists(false);
                if refresh_answer {
                    self.playlist_refresh_answer(recording_id);
                }
            }
            EnrichResult::Cover { epoch, recording_id, background, found } => {
                let CoverFound { cover, mb_recording_id, isrc, identity, cache } = found;
                self.apply_cache(cache);
                let current = epoch == self.enrich_epoch && self.online_metadata;
                if current {
                    if mb_recording_id.is_some() || isrc.is_some() {
                        let res = self.db.set_matched_ids(recording_id, mb_recording_id.as_deref(), isrc.as_deref());
                        if let Err(e) = res {
                            log::warn!("идентификаторы не сохранены: {e}");
                        }
                    }
                    if let Some(id) = identity {
                        match self.db.set_recording_identity(recording_id, &id.title, &id.artist, id.source) {
                            Ok(true) => self.identity_applied(recording_id),
                            Ok(false) => {}
                            Err(e) => log::warn!("название и исполнитель не сохранены: {e}"),
                        }
                    }
                    if let Some(c) = cover {
                        match self.db.set_recording_cover(recording_id, &c.cover_key, c.accent_rgb, c.source) {
                            Ok(true) => self.cover_applied(recording_id, c.cover_key),
                            Ok(false) => {}
                            Err(e) => log::warn!("обложка не сохранена: {e}"),
                        }
                    }
                }
                self.flush_library_lists(false);
                if let Some(pass) = background
                    && current
                    && pass == self.bg_gen
                {
                    self.bg_running = false;
                    self.bg_cursor = recording_id.0;
                    self.pump_background();
                }
                if current && background.is_none() {
                    self.playlist_refresh_answer(recording_id);
                }
            }
        }
    }

    /// Название и исполнитель записи определены по сети: в списках они новые.
    fn identity_applied(&mut self, recording_id: RecordingId) {
        self.lists_dirty = true;
        // Строки очереди несут название и исполнителя.
        self.emit_rows_for_recording(recording_id);
    }

    /// Присылает списки фонотеки заново, если они устарели. Определения приходят пачками (фоновый проход),
    /// поэтому повторная отправка не чаще раза в `LIST_REFRESH_INTERVAL`; `force` — отправить сейчас
    /// (в конце прохода).
    fn flush_library_lists(&mut self, force: bool) {
        if !self.lists_dirty {
            return;
        }
        let due = self.lists_sent_at.is_none_or(|t| t.elapsed() >= LIST_REFRESH_INTERVAL);
        if !force && !due {
            return;
        }
        self.lists_dirty = false;
        self.lists_sent_at = Some(Instant::now());
        self.send_tracks(0, PAGE_LIMIT_MAX);
        self.send_favorites();
        self.send_history(HISTORY_LIMIT);
        self.send_artists();
    }

    fn cover_applied(&mut self, recording_id: RecordingId, cover_key: String) {
        self.emit(CoreEvent::Library(LibraryEvent::CoverUpdated { recording_id, cover_key }));
        // Строки очереди несут ключ обложки: если запись в очереди, присылаем очередь заново.
        self.emit_rows_for_recording(recording_id);
    }
}

impl Core {
    /// Строки очереди этой записи (название, обложка) — точечными UpdateRow, без пересылки всей очереди.
    fn emit_rows_for_recording(&mut self, recording_id: RecordingId) {
        let entries: Vec<&QueueEntry> = self.queue.entries().iter().filter(|e| e.recording_id == recording_id).collect();
        if entries.is_empty() {
            return;
        }
        let ops: Vec<QueueDeltaOp> = self
            .rows_for_entries(&entries)
            .into_iter()
            .map(|row| QueueDeltaOp::UpdateRow { entry_id: row.entry_id, row })
            .collect();
        let revision = self.bump();
        self.emit(CoreEvent::QueueDelta { revision, ops });
    }
}

/// Похоже ли сообщение об ошибке источника на временный сбой сети (тогда есть смысл спросить ещё раз).
fn transient_resolve_error(e: &str) -> bool {
    let m = e.to_lowercase();
    ["timed out", "timeout", "таймаут", "connection reset", "connection refused", "не ответил", "temporarily"].iter().any(|s| m.contains(s))
}

/// Строка `lyrics` для ответа сети; `None` — негативный результат.
fn lyrics_row(summary: Option<LyricsSummary>, now_ms: i64) -> LyricsRow {
    let (plain, synced, instrumental, source) = match summary {
        Some(s) => (s.plain, s.synced, s.instrumental, s.source),
        None => (None, None, false, None),
    };
    // Источник текста: LRCLIB (по умолчанию) или Genius.
    let source = source.unwrap_or_else(|| SOURCE_LRCLIB.to_owned());
    LyricsRow { plain, synced, instrumental, source, fetched_at_ms: now_ms }
}

/// Насколько текст полный: нет, инструментал, обычный, по строкам, по словам.
fn lyrics_rank(row: &LyricsRow) -> u8 {
    let filled = |t: &Option<String>| t.as_deref().is_some_and(|t| !t.trim().is_empty());
    match row {
        r if filled(&r.synced) => 3 + u8::from(metadata::words::has_words(r.synced.as_deref().unwrap_or_default())),
        r if filled(&r.plain) => 2,
        r => u8::from(r.instrumental),
    }
}

/// Текст для события UI: синхронизированные строки разобраны по LRC. None — текста нет.
fn lyrics_data(row: &LyricsRow, offset_ms: i64) -> Option<LyricsData> {
    if row.plain.is_none() && row.synced.is_none() && !row.instrumental {
        return None;
    }
    let synced = row
        .synced
        .as_deref()
        .map(|raw| {
            metadata::words::parse_lrc_lines(raw)
                .into_iter()
                .map(|l| LyricLine {
                    time_ms: l.time_ms,
                    text: l.text,
                    words: l.words.into_iter().map(|w| LyricWord { start_ms: w.start_ms, end_ms: w.end_ms, text: w.text }).collect(),
                })
                .collect()
        })
        .unwrap_or_default();
    Some(LyricsData {
        plain: row.plain.clone(),
        synced,
        instrumental: row.instrumental,
        source: row.source.clone(),
        offset_ms,
    })
}

/// Корень сканирования и известные файлы: путь → (размер, mtime).
type ScanRoot = (String, std::collections::HashMap<String, (u64, i64)>);

fn scan_worker(
    epoch: u64,
    roots: Vec<ScanRoot>,
    covers_dir: PathBuf,
    cancel: Arc<AtomicBool>,
    tx: Sender<Msg>,
) {
    let mut failed_roots = Vec::new();
    let covers = match CoverStore::new(&covers_dir) {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.send(Msg::ScanFinished {
                epoch,
                failed_roots: vec![(tr("обложки"), e.to_string())],
                broken: Vec::new(),
            });
            return;
        }
    };
    let mut broken = Vec::new();
    for (root, known) in roots {
        let mut batch = Vec::with_capacity(SCAN_BATCH);
        let mut on_track = |t: ScannedTrack| {
            batch.push(t);
            if batch.len() >= SCAN_BATCH {
                let _ = tx.send(Msg::ScanBatch { epoch, root: root.clone(), tracks: std::mem::take(&mut batch) });
            }
        };
        let mut on_failed = |path: &str, reason: &str| broken.push((path.to_owned(), reason.to_owned()));
        let result = providers::local::scan_root_reporting(
            Path::new(&root),
            &known,
            &covers,
            &mut on_track,
            &mut on_failed,
            &cancel,
        );
        if !batch.is_empty() {
            let _ = tx.send(Msg::ScanBatch { epoch, root: root.clone(), tracks: std::mem::take(&mut batch) });
        }
        match result {
            // Удаляем пропавшие файлы, только если обход завершился полностью.
            Ok((stats, seen)) => {
                let _ = tx.send(Msg::ScanRootDone { epoch, root, seen, scanned: stats.scanned });
            }
            Err(e) => {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                failed_roots.push((root, e.to_string()));
            }
        }
    }
    let _ = tx.send(Msg::ScanFinished { epoch, failed_roots, broken });
}

/// Логический флаг из `kv_settings`: «1»/«0» (как пишет ядро), допускаются «true»/«false».
/// Меньше прослушано — место остановки не запоминается, трек начнётся сначала.
const RESUME_MIN_MS: u64 = 5_000;
/// Ближе к концу — трек считается дослушанным, место остановки забывается.
const RESUME_TAIL_MS: u64 = 10_000;
/// Как часто во время игры записывать место остановки, мс.
const RESUME_SAVE_EVERY_MS: u64 = 5_000;

fn parse_flag(value: &str) -> Option<bool> {
    match value {
        "1" | "true" => Some(true),
        "0" | "false" => Some(false),
        _ => None,
    }
}

fn unix_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// Одно прослушивание трека для истории.
///
/// Время копится только пока трек играет: паузы, подготовка и перемотка не добавляют секунд.
/// Запись попадает в историю, если слушали не меньше половины трека (но не меньше 10 с и не больше
/// 4 минут — как у сервисов статистики прослушиваний), или трек короткий и доигран до конца.
/// Без длительности — 30 с.
#[derive(Clone, Copy, Debug)]
struct ListenSession {
    recording_id: RecordingId,
    candidate_id: Option<CandidateId>,
    started_at_ms: i64,
    listened_ms: i64,
    playing_since: Option<i64>,
}

impl ListenSession {
    fn new(recording_id: RecordingId, candidate_id: Option<CandidateId>) -> Self {
        Self { recording_id, candidate_id, started_at_ms: unix_ms(), listened_ms: 0, playing_since: None }
    }

    fn resume(&mut self, now: i64) {
        if self.playing_since.is_none() {
            self.playing_since = Some(now);
        }
    }

    fn pause(&mut self, now: i64) {
        if let Some(since) = self.playing_since.take() {
            self.listened_ms += (now - since).max(0);
        }
    }

    fn counts(&self, duration_ms: Option<u64>, reached_end: bool) -> bool {
        let listened = self.listened_ms.max(0) as u64;
        match duration_ms {
            Some(d) => {
                let need = (d / 2).clamp(10_000, 240_000).min(d);
                listened >= need || (reached_end && listened * 2 >= d)
            }
            None => listened >= 30_000,
        }
    }
}

#[cfg(test)]
mod live_seek_tests {
    use super::*;

    /// Файл 4 МБ, скачано 1 МБ, трек 4 минуты: скачано примерно первые 60 с.
    const TOTAL: u64 = 4_000_000;
    const WRITTEN: u64 = 1_000_000;
    const DURATION: u64 = 240_000;

    #[test]
    fn backward_seek_is_always_allowed_while_downloading() {
        // Отыгранная часть уже на диске, даже если длительность и размер неизвестны.
        assert!(live_seek_ok(5_000, 30_000, false, 100, None, None));
        assert!(live_seek_ok(0, 30_000, false, WRITTEN, Some(TOTAL), Some(DURATION)));
    }

    #[test]
    fn forward_seek_needs_duration_and_size() {
        // Без длительности переводить байты во время не из чего: вперёд нельзя.
        assert!(!live_seek_ok(40_000, 10_000, false, WRITTEN, Some(TOTAL), None));
        assert!(!live_seek_ok(40_000, 10_000, false, WRITTEN, None, Some(DURATION)));
    }

    #[test]
    fn forward_seek_stays_inside_downloaded_part() {
        // Скачано ~60 с (1/4 файла): 20 с с запасом 3 с — разрешено, 58 с — нет.
        assert!(live_seek_ok(20_000, 10_000, false, WRITTEN, Some(TOTAL), Some(DURATION)));
        assert!(!live_seek_ok(58_000, 10_000, false, WRITTEN, Some(TOTAL), Some(DURATION)));
    }

    #[test]
    fn any_seek_is_allowed_after_download_finishes() {
        assert!(live_seek_ok(200_000, 10_000, true, TOTAL, Some(TOTAL), None));
    }
}

#[cfg(test)]
mod listen_tests {
    use super::*;

    fn session(listened_ms: i64) -> ListenSession {
        ListenSession { recording_id: RecordingId(1), candidate_id: None, started_at_ms: 0, listened_ms, playing_since: None }
    }

    #[test]
    fn pauses_do_not_count() {
        let mut s = session(0);
        s.resume(1_000);
        s.pause(11_000); // 10 с игры
        s.pause(500_000); // повторная пауза ничего не добавляет
        s.resume(600_000);
        s.pause(605_000); // ещё 5 с
        assert_eq!(s.listened_ms, 15_000);
    }

    #[test]
    fn threshold_depends_on_length() {
        // 4-минутный трек: нужна половина (2 мин).
        assert!(!session(100_000).counts(Some(240_000), false));
        assert!(session(120_000).counts(Some(240_000), false));
        // 20-минутный: не больше 4 минут.
        assert!(session(240_000).counts(Some(1_200_000), false));
        // Короткий 8-секундный: целиком.
        assert!(!session(5_000).counts(Some(8_000), false));
        assert!(session(8_000).counts(Some(8_000), true));
        // Без длительности — 30 с.
        assert!(!session(29_000).counts(None, false));
        assert!(session(30_000).counts(None, false));
    }
}

#[cfg(test)]
mod sanitize_tests {
    use super::*;

    #[test]
    fn volume_is_clamped_and_nan_keeps_previous() {
        assert_eq!(sanitize_volume(1.5, 0.3), 1.0);
        assert_eq!(sanitize_volume(-2.0, 0.3), 0.0);
        assert_eq!(sanitize_volume(0.5, 0.3), 0.5);
        assert_eq!(sanitize_volume(f32::NAN, 0.3), 0.3);
        assert_eq!(sanitize_volume(f32::INFINITY, 0.3), 0.3);
    }

    #[test]
    fn listened_most_of_survives_extreme_values() {
        // Обычный случай: 90 % от 200 с.
        assert!(listened_most_of(180_000, 200_000));
        assert!(!listened_most_of(170_000, 200_000));
        // Огромная длительность не переполняет умножение и не даёт ложного «доиграно».
        assert!(!listened_most_of(1_000, u64::MAX));
        // Отрицательное прослушивание считается нулём.
        assert!(!listened_most_of(-5, 200_000));
        assert!(listened_most_of(0, 0));
    }
}

#[cfg(test)]
mod transient_tests {
    use super::*;

    #[test]
    fn transient_resolve_error_detects_network_only() {
        assert!(transient_resolve_error("operation timed out"));
        assert!(!transient_resolve_error(
            "ERROR: [soundcloud] a/b: Unable to download JSON metadata: HTTP Error 403: Forbidden"
        ));
    }
}
