//! Контракт ядро ↔ UI v2.
//! Изменения этого крейта — изменения контракта: UI и ядро обновляются вместе.

#![forbid(unsafe_code)]

pub mod live;
pub mod mp4;
pub mod stream;
pub mod adapters;
pub mod playlists;
pub mod equalizer;
pub mod online;
pub mod stats;
pub mod profile;
pub mod home;
pub mod i18n;
pub mod smart;
pub mod wave;

pub use stats::*;
pub use profile::*;
pub use home::*;
pub use smart::*;
pub use adapters::*;
pub use playlists::*;
pub use equalizer::*;
pub use online::*;
pub use wave::*;

// ============================================================================
// 1. Идентификаторы и версионирование
// ============================================================================

/// Каноническая музыкальная запись (студийная, live, ремикс и т.д. — разные RecordingId).
/// Значения > 0 — постоянная запись в SQLite (`recordings.id`).
/// Значения < 0 — временная запись из текущей поисковой выдачи до сохранения в БД.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct RecordingId(pub i64);

/// Конкретный аудиоисточник/экземпляр для записи (локальный файл, OpenSubsonic, Jamendo, адаптер).
/// Значения > 0 — `audio_candidates.id` в SQLite; < 0 — временный кандидат поисковой сессии.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct CandidateId(pub i64);

/// Уникальный ID конкретного вхождения в очередь (различает дубликаты одного RecordingId).
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug)]
pub struct QueueEntryId(pub u64);

/// Монотонный ID задания загрузки и верификации файла.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct TransferId(pub u64);

/// ID поискового запроса для отбрасывания устаревших ответов.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct SearchRequestId(pub u64);

/// Монотонный номер ревизии состояния (Playback + Queue) для синхронизации UI после сворачивания.
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug)]
pub struct Revision(pub u64);

/// Контентный ключ обложки (BLAKE3-хеш исходного изображения в hex/u128).
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub struct CoverKey(pub String);

/// Устойчивый идентификатор поставщика аудио или импорта (заменяет разрозненные AudioOrigin + provider_id).
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub enum ProviderId {
    LocalLibrary,
    OpenSubsonic { server_id: String },
    Jamendo,
    InternetArchive,
    Audius,
    ExternalAdapter { adapter_id: String },
    ImportedPlaylist { playlist_id: i64 },
}

// ============================================================================
// 2. Происхождение метаданных, доступность источника и состояние локальной копии
// ============================================================================

#[derive(Clone, Eq, PartialEq, Debug)]
pub enum MetadataOrigin {
    LocalFileTags,
    MusicBrainz,
    DeezerPublic,
    ITunesSearch,
    Jamendo,
    InternetArchive,
    Audius,
    OpenSubsonic { server_id: String, server_name: String },
    ExternalAdapter { adapter_id: String, display_name: String },
    UserImportedPlaylist { format: PlaylistImportFormat },
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum PlaylistImportFormat {
    M3u,
    Xspf,
    Csv,
    Json,
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum TransferPhase {
    Queued,
    Downloading,
    Verifying,
    Ready,
    Cancelled,
    Failed,
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum ReasonCode {
    Ok,
    MetadataOnlyNoAudio,     // Напр. импорт из Spotify-файла без найденной копии
    MissingLocalFile,        // Файл из папки пользователя перемещён или удалён
    OfflineModeNoNetwork,    // Нет сети (локальный кеш при этом остаётся доступным)
    AuthRequired,            // Сервер OpenSubsonic требует повторный вход/токен
    SourceForbidsDownload,   // Напр. Jamendo/Audius без разрешения на скачивание
    DrmProtected,
    GeoBlocked,
    AdapterDisabled,         // Внешний адаптер выключен или отключён circuit breaker'ом
    AdapterCrashed,
    CacheLimitExceeded,      // Недостаточно квоты эфемерного кеша / места на диске
    LocalStorageError,       // Ошибка чтения/записи файла кеша (не нехватка места)
    NetworkTimeout,
    NetworkError,
    CorruptedAudio,          // Файл не прошёл проверку lofty / Symphonia::probe
    UnsupportedFormat,
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum NextAction {
    None,
    PlayCached,              // Есть исправная локальная/кешированная копия
    DownloadAndPlay,
    Retry,
    SelectOtherCandidate,
    OpenExternalSource,
    LocateLocalFile,
    FindCopy,                // Для строк «Только метаданные» (поиск в доступных источниках)
    FreeCacheSpace,
    EnableOrCheckAdapter,
    SignInServer,
}

/// Состояние удалённого или локального источника (отдельно от факта наличия файла в кеше!).
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum SourceAvailability {
    LocalDirect,
    Downloadable {
        expected_bytes: Option<u64>,
        license_label: Option<String>,
    },
    /// Только прослушивание: скачивать и закреплять нельзя, играть — через временный кеш.
    StreamOnly {
        license_label: Option<String>,
    },
    Unavailable {
        reason: ReasonCode,
        next_action: NextAction,
    },
}

/// Состояние файла на диске для конкретного `CandidateId`.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum LocalCopyState {
    NotCached,
    LocalLibrary {
        verified: bool,
    },
    CachedEphemeral {
        bytes: u64,
        verified_at: i64,
    },
    PinnedOffline {
        bytes: u64,
        verified_at: i64,
    },
    TransferActive {
        transfer_id: TransferId,
        phase: TransferPhase,
        received_bytes: u64,
        total_bytes: Option<u64>,
    },
    CorruptedOrMissing,
}

/// Разрешённые действия, вычисляемые ядром по паре `(SourceAvailability, LocalCopyState)`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct AllowedActions {
    pub can_play_now: bool,          // Локальный/кешированный файл проверен и готов сразу
    pub can_download_and_play: bool, // Источник разрешает загрузку перед воспроизведением
    pub can_stream_and_play: bool,   // Источник разрешает только слушать: файл идёт во временный кеш
    pub can_pin_offline: bool,
    pub can_unpin_offline: bool,
    pub can_open_external_url: bool,
    pub can_retry: bool,
    pub can_locate_file: bool,
}

// ============================================================================
// 3. Компактные модели для `VecModel` и ленивые детали
// ============================================================================

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum AvailabilityBadge {
    LocalReady,      // На устройстве (папка пользователя)
    CachedReady,     // На устройстве (временный кеш)
    PinnedOffline,   // На устройстве (закреплено офлайн)
    Downloadable,    // Можно скачать
    Transferring,    // В очереди / скачивается / проверяется
    MetadataOnly,    // Только метаданные
    Unavailable,     // Ошибка / недоступно
}

/// Компактная строка очереди (передаётся в Slint `VecModel`, без тяжёлых путей/ошибок/URL).
#[derive(Clone, Debug)]
pub struct QueueRow {
    pub entry_id: QueueEntryId,
    pub recording_id: RecordingId,
    pub selected_candidate_id: Option<CandidateId>,
    pub title: String,
    pub artist: String,
    pub version_tag: String,              // "Live", "Radio Edit", "" и т.д.
    pub duration_ms: Option<u32>,
    pub cover_key: Option<CoverKey>,
    pub accent_rgb: u32,                  // 0x00RRGGBB (посчитан один раз при импорте)
    pub provider_badge: String,           // Короткая метка ("Локально", "Navidrome", "Jamendo")
    pub badge: AvailabilityBadge,
    pub transfer_phase: Option<TransferPhase>,
    pub transfer_progress_pct: Option<u8>,
    pub reason_code: ReasonCode,
    pub next_action: NextAction,
}

/// Сгруппированная строка единого поиска (одна строка на подтверждённую запись).
#[derive(Clone, Debug)]
pub struct SearchRecordingRow {
    pub recording_id: RecordingId,
    pub preferred_candidate_id: Option<CandidateId>,
    pub candidate_count: u16,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub version_tag: String,
    pub duration_ms: Option<u32>,
    pub cover_key: Option<CoverKey>,
    pub accent_rgb: u32,
    pub metadata_origin_label: String,    // Напр. "MusicBrainz", "Импорт Spotify", "Адаптер YT"
    pub badge: AvailabilityBadge,
    pub reason_code: ReasonCode,
    pub next_action: NextAction,
    pub is_favorite: bool,
}

/// Подробности кандидата — загружаются лениво при раскрытии "Источники (N)" или открытии свойств.
#[derive(Clone, Debug)]
pub struct CandidateDetails {
    pub candidate_id: CandidateId,
    pub recording_id: RecordingId,
    pub provider_id: ProviderId,
    pub provider_display_name: String,
    pub external_id: String,
    pub metadata_origin: MetadataOrigin,
    pub codec: Option<String>,
    pub bitrate_kbps: Option<u32>,
    pub sample_rate_hz: Option<u32>,
    pub license_label: Option<String>,
    pub source_availability: SourceAvailability,
    pub local_copy: LocalCopyState,
    pub allowed_actions: AllowedActions,
    pub external_url: Option<String>,
    pub local_path: Option<String>,
    pub diagnostic_detail: Option<String>,
}

// ============================================================================
// 4. Состояние воспроизведения
// ============================================================================

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum PlaybackStatus {
    Stopped,
    PreparingPending, // Идёт загрузка/проверка `pending_entry_id`, пока `active_entry_id` может ещё играть
    Playing,
    Paused,
    Error,
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum RepeatMode {
    Off,
    All,
    One,
}

impl RepeatMode {
    /// Значение настройки `playback.repeat`.
    pub fn as_setting(self) -> &'static str {
        match self {
            RepeatMode::Off => "off",
            RepeatMode::All => "all",
            RepeatMode::One => "one",
        }
    }

    pub fn from_setting(value: &str) -> Option<Self> {
        match value {
            "off" => Some(RepeatMode::Off),
            "all" => Some(RepeatMode::All),
            "one" => Some(RepeatMode::One),
            _ => None,
        }
    }
}

/// Режим ReplayGain: `Off` не меняет громкость, `Track` и `Album` берут соответствующий тег
/// (с откатом на другой, если тега нет).
#[derive(Copy, Clone, Eq, PartialEq, Debug, Default)]
pub enum ReplayGainMode {
    Off,
    #[default]
    Track,
    Album,
}

impl ReplayGainMode {
    /// Значение для `kv_settings` (`playback.rg_mode`).
    pub fn as_setting(self) -> &'static str {
        match self {
            ReplayGainMode::Off => "off",
            ReplayGainMode::Track => "track",
            ReplayGainMode::Album => "album",
        }
    }

    /// Разбор значения из `kv_settings`; неизвестное значение → `None`.
    pub fn from_setting(value: &str) -> Option<Self> {
        match value {
            "off" => Some(ReplayGainMode::Off),
            "track" => Some(ReplayGainMode::Track),
            "album" => Some(ReplayGainMode::Album),
            _ => None,
        }
    }
}

/// Тема оформления: `System` следует настройкам ОС, `Light`/`Dark` фиксированы.
#[derive(Copy, Clone, Eq, PartialEq, Debug, Default)]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeMode {
    /// Значение для `kv_settings` (`ui.theme`).
    pub fn as_setting(self) -> &'static str {
        match self {
            ThemeMode::System => "system",
            ThemeMode::Light => "light",
            ThemeMode::Dark => "dark",
        }
    }

    /// Разбор значения из `kv_settings`; неизвестное значение → `None`.
    pub fn from_setting(value: &str) -> Option<Self> {
        match value {
            "system" => Some(ThemeMode::System),
            "light" => Some(ThemeMode::Light),
            "dark" => Some(ThemeMode::Dark),
            _ => None,
        }
    }
}

/// Настройки интерфейса, которые ядро помнит между запусками.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct UiPrefs {
    pub theme: ThemeMode,
    pub reduce_motion: bool,
    /// Быстрая анимация меню (режим Quick). Хранится только на этом устройстве.
    pub quick_menus: bool,
    /// То же для меню выбора (Quick); отдельно от `quick_menus`.
    pub quick_select: bool,
    /// Liquid Glass: окно «Настройки» вытекает из верха окна быстро (Quick); по умолчанию — да.
    pub quick_sheet: bool,
    /// Liquid Glass: меню «⋯» вырастает из кнопки быстро (Quick).
    pub quick_dots: bool,
    /// Показывать в Discord, что играет (Rich Presence).
    pub discord_presence: bool,
    /// Проверять обновления на GitHub при запуске.
    pub check_updates: bool,
    /// «Добавить в плейлист» ставит треки в начало плейлиста, а не в конец.
    pub playlist_add_top: bool,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self { theme: ThemeMode::default(), reduce_motion: false, quick_menus: false, quick_select: false, quick_sheet: true, quick_dots: false, discord_presence: true, check_updates: true, playlist_add_top: false }
    }
}

#[derive(Clone, Debug)]
pub struct PlaybackSnapshot {
    pub revision: Revision,
    pub status: PlaybackStatus,
    pub active_entry_id: Option<QueueEntryId>,
    pub active_recording_id: Option<RecordingId>,
    pub active_candidate_id: Option<CandidateId>,
    pub pending_entry_id: Option<QueueEntryId>,
    pub pending_candidate_id: Option<CandidateId>,
    pub pending_transfer_id: Option<TransferId>,
    /// Во время подготовки трека нажали паузу: он откроется на паузе.
    pub pending_paused: bool,
    pub position_ms: u64,
    pub duration_ms: Option<u64>,
    pub position_updated_monotonic_ms: u64, // База для локальной интерполяции в UI
    pub volume: f32,
    pub muted: bool,
    pub repeat_mode: RepeatMode,
    pub shuffle: bool,
    pub error_reason: Option<ReasonCode>,
    /// Скорость воспроизведения (1.0 — обычная); позиция в UI интерполируется с этой скоростью.
    pub speed: f32,
    /// Включённый таймер сна.
    pub sleep_timer: Option<SleepTimer>,
}

/// Таймер сна: остановить воспроизведение в момент времени или после текущего трека.
/// Перед остановкой звук плавно затихает.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SleepTimer {
    /// Остановка через `remaining_ms` от момента отправки снимка.
    At { remaining_ms: u64 },
    /// Остановка в конце текущего трека.
    EndOfTrack,
}

/// Запрос таймера сна из UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SleepTimerRequest {
    Minutes(u32),
    EndOfTrack,
}

// ============================================================================
// 5. Команды UI -> Ядро и События Ядро -> UI
// ============================================================================

#[derive(Clone, Debug)]
pub enum UiCommand {
    // Воспроизведение (ядро внутри инкрементирует внутренний `play_request_seq`)
    PlayQueueEntry {
        entry_id: QueueEntryId,
        candidate_override: Option<CandidateId>,
    },
    PlayRecording {
        recording_id: RecordingId,
        candidate_id: Option<CandidateId>,
        enqueue_mode: EnqueueMode,
    },
    Pause,
    Resume,
    Stop,
    CancelPendingPlay,
    Seek { position_ms: u64 },
    NextTrack,
    PreviousTrack,
    SetVolume { volume: f32 },
    SetMuted { muted: bool },
    /// Режим ReplayGain и преамп (дБ) для тега. Применяется к текущему треку сразу и сохраняется.
    SetReplayGain { mode: ReplayGainMode, preamp_db: f32 },
    /// Эквалайзер. Применяется сразу и сохраняется.
    SetEqualizer { eq: Equalizer },
    /// Тема и «уменьшить движение». Только сохраняются ядром (UI уже показывает эти значения).
    SetUiPrefs { prefs: UiPrefs },
    /// Разрешить запросы к сетевым сервисам метаданных (MusicBrainz, CAA, Deezer, iTunes, LRCLIB).
    SetOnlineMetadata { enabled: bool },
    /// Принудительно обновить метаданные, обложку и текст записи из сети (кнопка «Обновить»).
    RefreshMetadata { recording_id: RecordingId },
    SetRepeatMode { mode: RepeatMode },
    SetShuffle { enabled: bool },
    SetEqEnabled { enabled: bool },
    SetEqBandGain { band_index: u8, gain_db: f32 },
    /// Скорость воспроизведения с сохранением тона (0.5–2.0). Сохраняется.
    SetSpeed { speed: f32 },
    /// Кроссфейд между треками, мс (0 — беспрерывный переход). Сохраняется.
    SetCrossfade { ms: u32 },
    /// Продолжать трек с места, где его остановили в прошлый раз. Сохраняется.
    SetResumePlayback { enabled: bool },
    /// Таймер сна; `None` — выключить.
    SetSleepTimer { timer: Option<SleepTimerRequest> },
    /// Запросить список устройств вывода: придёт `OutputDevices`.
    ListOutputDevices,
    /// Устройство вывода по имени; `None` — системное по умолчанию. Сохраняется.
    SetOutputDevice { device: Option<String> },

    // Очередь
    EnqueueRecording {
        recording_id: RecordingId,
        candidate_id: Option<CandidateId>,
        mode: EnqueueMode,
    },
    /// Несколько записей одной командой (список, альбом, избранное): очередь пересобирается
    /// и рассылается один раз. `mode` — `AppendEnd` или `PlayNext` (порядок списка сохраняется).
    EnqueueRecordings { recording_ids: Vec<RecordingId>, mode: EnqueueMode },
    RemoveQueueEntry { entry_id: QueueEntryId },
    MoveQueueEntry { entry_id: QueueEntryId, new_index: usize },
    SelectEntryCandidate { entry_id: QueueEntryId, candidate_id: CandidateId },
    ClearQueue { keep_active: bool },
    /// Радио: очередь заменяется похожими треками от seed и дополняется, пока сессия активна.
    StartRadio { seed: RadioSeed },

    // Загрузки и локальный кеш
    StartCandidateDownload { candidate_id: CandidateId, pin_offline: bool },
    CancelTransfer { transfer_id: TransferId },
    PinCandidateOffline { candidate_id: CandidateId },
    UnpinCandidateOffline { candidate_id: CandidateId },
    RelinkLocalFile { candidate_id: CandidateId, new_path: String },
    SetAudioCacheLimitBytes { limit_bytes: u64 },
    ClearEphemeralAudioCache,

    // Поиск, детали, обложки и окно
    StartSearch {
        request_id: SearchRequestId,
        query: String,
        provider_filter: Option<ProviderId>,
        local_only: bool,
    },
    CancelSearch { request_id: SearchRequestId },
    /// Повторить запрос к одному источнику в рамках уже идущей выдачи: остальные источники не прерываются.
    RetrySearchSource { request_id: SearchRequestId, provider_id: ProviderId },
    GetRecordingDetails { recording_id: RecordingId },
    GetCandidateDetails { candidate_id: CandidateId },
    RequestCover { cover_key: CoverKey, bucket_px: u16 },
    SetWindowState { visible: bool, minimized: bool },
    RequestFreshSnapshot,

    // Локальная библиотека
    Library(LibraryCommand),
    /// Настройка сетевых источников.
    Sources(SourcesCommand),
    /// Плейлисты и импорт.
    Playlist(PlaylistCommand),
    /// 2.0: умные плейлисты по правилам (core/service/smart.rs).
    Smart(SmartCommand),
    /// Внешние адаптеры и аккаунты в них.
    Adapters(AdapterCommand),
    /// Онлайн-данные исполнителя и релизов.
    Online(OnlineCommand),
    /// 2.0: «Главная» — итоги, новые релизы, «давно не слушали» (core/service/home.rs).
    Home(HomeCommand),
    /// «Моя волна».
    Wave(WaveCommand),
    /// Скробблинг в ListenBrainz (1.5).
    Scrobble(ScrobbleCommand),
    /// Аккаунт ZeroDB (облако Supabase): вход, регистрация, выход.
    Account(AccountCommand),
    /// Перенести музыку на устройство аккаунта (в том числе на это): тот же трек, место и очередь.
    MoveMusic { device: String },
    /// Комната «Слушать вместе» (ADR 0006).
    Room(RoomCommand),
    /// Корректное завершение ядра.
    Shutdown,
}

/// Затравка радио: трек (его исполнитель) или исполнитель по имени.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RadioSeed {
    Track { recording_id: RecordingId },
    Artist { name: String },
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum EnqueueMode {
    PlayNow,
    PlayNext,
    AppendEnd,
}

#[derive(Clone, Debug)]
pub enum QueueDeltaOp {
    Insert { index: usize, row: QueueRow },
    Remove { entry_id: QueueEntryId },
    Move { entry_id: QueueEntryId, to_index: usize },
    UpdateRow { entry_id: QueueEntryId, row: QueueRow },
    Reset(Vec<QueueRow>),
}

#[derive(Clone, Debug)]
pub struct TransferProgressItem {
    pub transfer_id: TransferId,
    pub candidate_id: CandidateId,
    pub recording_id: RecordingId,
    pub phase: TransferPhase,
    pub received_bytes: u64,
    pub total_bytes: Option<u64>,
    pub reason_code: ReasonCode,
    pub next_action: NextAction,
}

#[derive(Clone, Debug)]
pub struct SearchSourceWarning {
    pub provider_id: ProviderId,
    pub provider_name: String,
    pub reason_code: ReasonCode,
}

#[derive(Clone, Debug)]
pub enum CoreEvent {
    /// Полный снимок состояния: отправляется при старте и после восстановления свёрнутого окна.
    FullSnapshot {
        revision: Revision,
        playback: PlaybackSnapshot,
        queue: Vec<QueueRow>,
        active_transfers: Vec<TransferProgressItem>,
        /// Сохранённые настройки ReplayGain (режим и преамп, дБ).
        replay_gain_mode: ReplayGainMode,
        replay_gain_preamp_db: f32,
        /// Сохранённый эквалайзер.
        equalizer: Equalizer,
        /// Сохранённые настройки интерфейса.
        ui_prefs: UiPrefs,
        /// Разрешены ли запросы к сетевым сервисам метаданных.
        online_metadata: bool,
        /// Кроссфейд, мс (0 — выключен).
        crossfade_ms: u32,
        /// Продолжать треки с места остановки.
        resume_playback: bool,
        /// Выбранное устройство вывода (`None` — системное по умолчанию).
        output_device: Option<String>,
    },
    /// Доступные устройства вывода (ответ на `ListOutputDevices`) и выбранное.
    OutputDevices { devices: Vec<String>, selected: Option<String> },
    PlaybackUpdated(PlaybackSnapshot),
    QueueDelta {
        revision: Revision,
        ops: Vec<QueueDeltaOp>,
    },
    /// Инкрементальная выдача поиска (локальный FTS5 сразу, сетевые/адаптеры по мере ответа).
    SearchBatch {
        request_id: SearchRequestId,
        provider_id: ProviderId,
        is_final_for_provider: bool,
        all_providers_done: bool,
        /// Провайдеры, от которых ещё ждём ответ (для строки «Ищем в: …»).
        pending: Vec<ProviderId>,
        rows: Vec<SearchRecordingRow>,
        warning: Option<SearchSourceWarning>,
    },
    /// Устойчивая привязка временной поисковой записи при добавлении в очередь/избранное/кеш.
    RecordingPromoted {
        transient_recording_id: RecordingId,
        persistent_recording_id: RecordingId,
        candidate_id_map: Vec<(CandidateId, CandidateId)>,
    },
    /// Батч-обновление загрузок (в фазе Downloading троттлится до ≤ 4 Гц; финальные фазы — сразу).
    TransfersUpdated {
        revision: Revision,
        items: Vec<TransferProgressItem>,
    },
    RecordingDetailsLoaded {
        recording_id: RecordingId,
        candidates: Vec<CandidateDetails>,
        has_lyrics: bool,
    },
    CandidateDetailsLoaded {
        details: CandidateDetails,
    },
    CoverPrepared {
        cover_key: CoverKey,
        bucket_px: u16,
        file_path: String,
        accent_rgb: u32,
    },
    CacheStatsUpdated {
        ephemeral_used_bytes: u64,
        ephemeral_limit_bytes: u64,
        pinned_used_bytes: u64,
    },
    /// Локальная библиотека.
    /// Состояние всех сетевых источников (после старта и после любого изменения/проверки).
    SourcesState { sources: Vec<SourceState> },
    /// Итог проверки формы Subsonic/Navidrome (`TestSubsonicForm`): `Ok` или текст ошибки без секретов.
    SubsonicFormTested { result: Result<(), String> },
    /// Заполнение аудиокеша (после загрузки, вытеснения, очистки, смены лимита).
    CacheStats { ephemeral_bytes: u64, pinned_bytes: u64, limit_bytes: u64 },
    Library(LibraryEvent),
    /// Плейлисты и импорт.
    Playlist(PlaylistEvent),
    /// 2.0: умные плейлисты.
    Smart(SmartEvent),
    /// Установленные адаптеры, их сервисы и аккаунты.
    AdaptersState { adapters: Vec<AdapterRow> },
    /// Онлайн-данные исполнителя и релизов.
    Online(OnlineEvent),
    /// 2.0: события экрана «Главная».
    Home(HomeEvent),
    /// «Моя волна»: состояние потока.
    Wave(WaveState),
    /// Лайки и плейлисты аккаунта в сервисе адаптера (ответ на `AdapterCommand::Collections`).
    AdapterCollections { adapter_id: String, service: String, result: Result<Vec<CollectionRow>, String> },
    /// Ход импорта плейлиста из сервиса адаптера.
    AdapterImport { adapter_id: String, service: String, state: AdapterImportState },
    /// Скробблинг в ListenBrainz: состояние после старта и после каждого действия.
    Scrobble(ScrobbleStatus),
    /// Аккаунт ZeroDB: состояние после старта и после каждого действия.
    Account(AccountStatus),
    /// Устройства аккаунта в сети: после каждого изменения списка или связи.
    Devices(DevicesStatus),
    /// Комната: приходит при запуске и при каждом изменении.
    Room(RoomStatus),
    /// Ошибка, которую стоит показать пользователю.
    Error { message: String },
}

// ============================================================================
// 6. Локальная библиотека (дополнение к v2)
// ============================================================================

/// Компактная строка фонотеки (экран «Треки»).
#[derive(Clone, Debug)]
pub struct LibraryTrackRow {
    pub recording_id: RecordingId,
    pub candidate_id: CandidateId,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: Option<u32>,
    pub cover_key: Option<CoverKey>,
    pub is_favorite: bool,
    /// Источник копии для сетевой записи («Jamendo», «Audius»…); `None` — локальный файл.
    pub source: Option<String>,
    /// Оценка 0–5 звёзд; 0 — без оценки.
    pub rating: u8,
    pub year: Option<i32>,
    pub disc_no: Option<u32>,
    pub track_no: Option<u32>,
    /// Когда запись появилась в базе, мс Unix.
    pub added_at_ms: i64,
    /// Сколько раз прослушана (записи истории).
    pub plays: u32,
}

/// Строка истории прослушивания (экран «История»): трек и момент начала прослушивания.
#[derive(Clone, Debug)]
pub struct HistoryEntry {
    pub track: LibraryTrackRow,
    /// Начало прослушивания, UTC, миллисекунды Unix.
    pub played_at_ms: i64,
    /// Сколько реально прослушано, мс (без пауз; порог записи — см. `ListenSession` в ядре).
    pub listened_ms: u64,
    /// Дослушан до конца.
    pub completed: bool,
}

/// Строка списка исполнителей (экран «Исполнители»). Группировка: `album_artist`, если задан, иначе `artist`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtistRow {
    pub name: String,
    /// Число треков фонотеки (записей с локальным файлом) этого исполнителя.
    pub track_count: u32,
    /// Число различных непустых названий альбомов.
    pub album_count: u32,
    /// Обложка для аватара: из самой свежей записи с обложкой.
    pub cover_key: Option<CoverKey>,
}

/// Строка альбома исполнителя (экран «Исполнитель»).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlbumRow {
    /// Название альбома; пустая строка — треки без альбома.
    pub title: String,
    pub track_count: u32,
    pub duration_ms: u64,
    pub cover_key: Option<CoverKey>,
}

#[derive(Clone, Debug)]
pub enum LibraryCommand {
    AddRoot { path: String },
    RemoveRoot { path: String },
    Rescan,
    /// Запросить полный список треков (страница `offset..offset+limit`).
    ListTracks { offset: u32, limit: u32 },
    SetFavorite { recording_id: RecordingId, favorite: bool },
    /// Запросить избранное (от новых добавлений к старым).
    ListFavorites,
    /// Переставить запись в «Избранном» на позицию `new_index` (после переноса мышью).
    MoveFavorite { recording_id: RecordingId, new_index: usize },
    /// Запросить последние `limit` прослушиваний (сначала новые).
    ListHistory { limit: u32 },
    /// Запросить всю историю (экран «История»: отбор и сортировка).
    ListAllHistory,
    /// Посчитать страницу «Профиль»: ядро пришлёт `LibraryEvent::Profile`.
    GetProfile(ProfileQuery),
    /// Очистить историю прослушиваний; избранное не меняется.
    ClearHistory,
    /// Убрать одно прослушивание из истории.
    RemoveHistoryEntry { recording_id: RecordingId, played_at_ms: i64 },
    /// Запросить список исполнителей.
    ListArtists,
    /// Открыть страницу исполнителя: ядро пришлёт `LibraryEvent::ArtistDetail`.
    OpenArtist { name: String },
    /// Оценка записи 0–5 (0 — снять). Сохраняется в базе.
    SetRating { recording_id: RecordingId, rating: u8 },
    /// Порядок экрана «Треки». Сохраняется; ядро присылает список заново.
    SetTrackSort { sort: TrackSort },
    /// Следить за папками фонотеки (новые и удалённые файлы попадают в фонотеку сами). Сохраняется.
    SetWatchFolders { enabled: bool },
    /// Искать текст записи только у одного провайдера (пункт меню «Искать в …»). Найденный текст
    /// заменит прежний в базе и придёт `LibraryEvent::Lyrics`.
    SearchLyrics { recording_id: RecordingId, provider: LyricsProvider },
    /// Текст, вставленный пользователем (обычный или LRC с метками времени). Сохраняется как «свой текст».
    SetLyricsManual { recording_id: RecordingId, text: String },
    /// «Сбросить»: удалить сохранённый текст записи и заново запустить автоматический поиск.
    ResetLyrics { recording_id: RecordingId },
    /// Смещение текста относительно звука, мс (`+` — строки появляются раньше). Сохраняется для записи.
    SetLyricsOffset { recording_id: RecordingId, offset_ms: i64 },
    /// Показывать кириллицу транслитом («Латиница»). Сохраняется.
    SetLyricsTransliterate { enabled: bool },
    /// Запросить теги записей для редактора: придёт `LibraryEvent::TagInfo`.
    GetTags { recording_ids: Vec<RecordingId> },
    /// Записать теги в файлы записей (только локальные файлы) и обновить фонотеку.
    EditTags { recording_ids: Vec<RecordingId>, edit: TagEdit },
    /// Найти дубликаты и файлы, которые не удалось прочитать: придёт `LibraryEvent::Problems`.
    FindProblems,
    /// Файлы удалены (UI отправил их в корзину): убрать из фонотеки.
    ForgetFiles { paths: Vec<String> },
    /// Сохранить резервную копию (избранное, плейлисты, история, оценки, настройки) в файл.
    ExportBackup { path: String },
    /// Восстановить данные из резервной копии; существующие данные дополняются, а не стираются.
    ImportBackup { path: String },
    /// Открыть файлы и папки снаружи (Проводник, перетаскивание): `play` — играть сразу, иначе в конец
    /// очереди. Файлы вне фонотеки играют без добавления в неё.
    OpenPaths { paths: Vec<String>, play: bool },
    /// Статистика прослушиваний за период (экран «Статистика»): придёт `LibraryEvent::Stats`.
    /// `tz_offset_min` — смещение локального времени от UTC, минуты (UTC+3 = 180): дни и часы локальные.
    GetStats { period: StatsPeriod, tz_offset_min: i32 },
}

/// Порядок экрана «Треки».
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum TrackSort {
    /// Исполнитель → альбом → диск → номер.
    #[default]
    Artist,
    Title,
    /// Сначала недавно добавленные.
    Added,
    /// Сначала самые прослушиваемые.
    Plays,
    /// Сначала новые по году.
    Year,
    /// Сначала с высокой оценкой.
    Rating,
}

impl TrackSort {
    pub const ALL: [TrackSort; 6] =
        [TrackSort::Artist, TrackSort::Title, TrackSort::Added, TrackSort::Plays, TrackSort::Year, TrackSort::Rating];

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|s| *s == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// Правка тегов. `None` — поле не меняется; пустая строка — очистить поле.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TagEdit {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub year: Option<String>,
    pub genre: Option<String>,
    pub track_no: Option<String>,
    /// Картинка, которая станет обложкой (передней) в файле.
    pub cover_path: Option<String>,
}

/// Текущие теги для редактора. Поле пусто и `mixed`, если у выбранных треков значения расходятся.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TagFields {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub year: String,
    pub genre: String,
    pub track_no: String,
}

/// Группа дубликатов: одна песня (название + исполнитель, близкая длительность) в нескольких файлах.
#[derive(Clone, Debug, PartialEq)]
pub struct DuplicateGroup {
    pub title: String,
    pub artist: String,
    pub files: Vec<DuplicateFile>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DuplicateFile {
    pub recording_id: RecordingId,
    pub path: String,
    pub album: String,
    pub duration_ms: Option<u32>,
    pub size_bytes: u64,
    pub codec: Option<String>,
    pub bitrate_kbps: Option<u32>,
}

/// Файл, который не удалось прочитать, или трек без длительности.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrokenFile {
    pub path: String,
    pub reason: String,
}

#[derive(Clone, Debug)]
pub enum LibraryEvent {
    Roots(Vec<String>),
    ScanProgress { scanned: u32, added: u32, updated: u32, removed: u32, done: bool },
    Tracks { offset: u32, total: u32, rows: Vec<LibraryTrackRow> },
    /// Полный список избранного. Ядро присылает его после каждого изменения избранного.
    Favorites { rows: Vec<LibraryTrackRow> },
    /// Последние прослушивания, сначала новые. Ядро присылает их после каждой записи и очистки.
    History { rows: Vec<HistoryEntry> },
    /// Вся история, сначала новые (ответ на `LibraryCommand::ListAllHistory`).
    AllHistory { rows: Vec<HistoryEntry> },
    /// Ответ на `LibraryCommand::GetProfile`.
    Profile(ProfileSummary),
    /// Текст песни для записи (обычно — для текущего трека). `None` — текста нет или он не найден.
    Lyrics { recording_id: RecordingId, lyrics: Option<LyricsData> },
    /// Настройка «Латиница» для текстов песен (присылается при запуске вместе со снимком).
    LyricsPrefs { transliterate: bool },
    /// У записи появилась (или сменилась) обложка: UI перезапрашивает миниатюры по новому ключу.
    CoverUpdated { recording_id: RecordingId, cover_key: String },
    /// Список исполнителей. Ядро присылает его по запросу, после сканирования и после удаления папки.
    Artists { rows: Vec<ArtistRow> },
    /// Страница исполнителя `name`: альбомы и треки (треки — по альбому, диску и номеру).
    ArtistDetail { name: String, albums: Vec<AlbumRow>, tracks: Vec<LibraryTrackRow> },
    /// Текущий порядок экрана «Треки» и слежение за папками (при запуске и после изменения).
    LibraryPrefs { sort: TrackSort, watch_folders: bool },
    /// Теги для редактора: `editable` — сколько из запрошенных записей — локальные файлы.
    TagInfo { recording_ids: Vec<RecordingId>, fields: TagFields, editable: u32 },
    /// Теги записаны: `written` файлов, `errors` — пути и причины.
    TagsWritten { written: u32, errors: Vec<String> },
    /// Результат проверки фонотеки.
    Problems { duplicates: Vec<DuplicateGroup>, broken: Vec<BrokenFile> },
    /// Резервная копия сохранена или восстановлена: сообщение для пользователя.
    BackupDone { message: String },
    /// Статистика прослушиваний за период (ответ на `LibraryCommand::GetStats`).
    Stats { period: StatsPeriod, summary: StatsSummary },
}

/// Слово (или слог) строки: `text` — с пробелом после слова. `end_ms: None` — до следующего слова.
#[derive(Clone, Debug, PartialEq)]
pub struct LyricWord {
    pub start_ms: u64,
    pub end_ms: Option<u64>,
    pub text: String,
}

/// Строка синхронизированного текста. Пустой `text` — пение здесь закончилось (проигрыш).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LyricLine {
    pub time_ms: u64,
    pub text: String,
    /// Слова по времени; пусто, если источник разметил только строки.
    pub words: Vec<LyricWord>,
}

/// Текст песни. `synced` пуст, если есть только обычный текст.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LyricsData {
    pub plain: Option<String>,
    pub synced: Vec<LyricLine>,
    pub instrumental: bool,
    /// Откуда текст, для подписи в UI (например, "LRCLIB").
    pub source: String,
    /// Смещение синхронизации записи, мс (хранится ядром; `+` — строки показываются раньше).
    pub offset_ms: i64,
}

/// Провайдер текста песни для ручного поиска («Искать в …»).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LyricsProvider {
    LrcLib,
    NetEase,
    LyricsOvh,
    Genius,
}

/// Результат чтения одного локального файла сканером (providers::local) — вход для storage.
#[derive(Clone, Debug, Default)]
pub struct ScannedTrack {
    pub path: String,
    pub size_bytes: u64,
    pub mtime_ms: i64,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub track_no: Option<u32>,
    pub disc_no: Option<u32>,
    pub year: Option<i32>,
    pub genre: String,
    pub duration_ms: Option<u32>,
    pub codec: Option<String>,
    pub sample_rate_hz: Option<u32>,
    pub bitrate_kbps: Option<u32>,
    pub isrc: Option<String>,
    pub mb_recording_id: Option<String>,
    pub replaygain_track_gain_db: Option<f32>,
    pub replaygain_track_peak: Option<f32>,
    pub replaygain_album_gain_db: Option<f32>,
    pub replaygain_album_peak: Option<f32>,
    /// BLAKE3 исходного изображения обложки; миниатюры уже записаны в CoverStore.
    pub cover_key: Option<CoverKey>,
    /// Приглушённый акцентный цвет обложки 0x00RRGGBB.
    pub accent_rgb: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_gain_mode_round_trips_and_rejects_unknown() {
        for mode in [ReplayGainMode::Off, ReplayGainMode::Track, ReplayGainMode::Album] {
            assert_eq!(ReplayGainMode::from_setting(mode.as_setting()), Some(mode));
        }
        assert_eq!(ReplayGainMode::from_setting("TRACK"), None);
        assert_eq!(ReplayGainMode::from_setting(""), None);
    }

    #[test]
    fn theme_mode_round_trips_and_rejects_unknown() {
        for theme in [ThemeMode::System, ThemeMode::Light, ThemeMode::Dark] {
            assert_eq!(ThemeMode::from_setting(theme.as_setting()), Some(theme));
        }
        assert_eq!(ThemeMode::from_setting("auto"), None);
    }
}

// ============================================================================
// Сетевые источники
// ============================================================================

/// Команды настройки источников. Пароль Subsonic хранится в Диспетчере учётных данных Windows,
/// в базу и в события он не попадает. `Debug` написан вручную: пароль в выводе скрыт.
#[derive(Clone)]
pub enum SourcesCommand {
    /// Добавить или изменить свой сервер Subsonic/Navidrome. `password: None` — оставить сохранённый.
    SetSubsonic { server_id: Option<String>, display_name: String, base_url: String, username: String, password: Option<String> },
    RemoveSubsonic { server_id: String },
    /// Ключ Jamendo (client_id); пустая строка отключает источник.
    SetJamendoClientId { client_id: String },
    SetSourceEnabled { provider_id: ProviderId, enabled: bool },
    /// Проверить соединение (ping/пробный запрос); результат придёт в `SourcesState`.
    TestSource { provider_id: ProviderId },
    /// Проверить сервер Subsonic/Navidrome по данным формы, ничего не сохраняя.
    /// `password: None` — взять сохранённый пароль сервера `server_id`. Результат — `SubsonicFormTested`.
    TestSubsonicForm { server_id: Option<String>, base_url: String, username: String, password: Option<String> },
}

impl std::fmt::Debug for SourcesCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SetSubsonic { server_id, display_name, base_url, username, password } => f
                .debug_struct("SetSubsonic")
                .field("server_id", server_id)
                .field("display_name", display_name)
                .field("base_url", base_url)
                .field("username", username)
                .field("password", &password.as_ref().map(|_| "<скрыт>"))
                .finish(),
            Self::RemoveSubsonic { server_id } => f.debug_struct("RemoveSubsonic").field("server_id", server_id).finish(),
            Self::SetJamendoClientId { client_id } => {
                f.debug_struct("SetJamendoClientId").field("client_id_len", &client_id.len()).finish()
            }
            Self::SetSourceEnabled { provider_id, enabled } => f
                .debug_struct("SetSourceEnabled")
                .field("provider_id", provider_id)
                .field("enabled", enabled)
                .finish(),
            Self::TestSource { provider_id } => f.debug_struct("TestSource").field("provider_id", provider_id).finish(),
            Self::TestSubsonicForm { server_id, base_url, username, password } => f
                .debug_struct("TestSubsonicForm")
                .field("server_id", server_id)
                .field("base_url", base_url)
                .field("username", username)
                .field("password", &password.as_ref().map(|_| "<скрыт>"))
                .finish(),
        }
    }
}

#[cfg(test)]
mod sources_command_debug_tests {
    use super::*;

    #[test]
    fn debug_never_prints_the_password() {
        let cmd = SourcesCommand::SetSubsonic {
            server_id: None,
            display_name: "Дом".into(),
            base_url: "https://music.example".into(),
            username: "me".into(),
            password: Some("hunter2-secret".into()),
        };
        let text = format!("{cmd:?}");
        assert!(!text.contains("hunter2-secret"));
        assert!(text.contains("<скрыт>"));
    }

    #[test]
    fn account_debug_never_prints_the_password() {
        for cmd in [
            AccountCommand::SignIn { email: "a@b.c".into(), password: "hunter2-secret".into() },
            AccountCommand::SignUp { email: "a@b.c".into(), password: "hunter2-secret".into() },
        ] {
            let text = format!("{cmd:?}");
            assert!(!text.contains("hunter2-secret"), "{text}");
            assert!(text.contains("a@b.c"));
        }
    }
}

/// Команды скробблинга в ListenBrainz. `Debug` написан вручную: токен в выводе скрыт.
#[derive(Clone)]
pub enum ScrobbleCommand {
    /// Сохранить токен после проверки; результат придёт в `CoreEvent::Scrobble`.
    SetToken { token: String },
    /// Отправлять прослушивания или нет (токен при этом не меняется).
    SetEnabled { enabled: bool },
    /// Удалить токен и очередь неотправленных прослушиваний.
    Disconnect,
}

impl std::fmt::Debug for ScrobbleCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SetToken { token } => f.debug_struct("SetToken").field("token_len", &token.len()).finish(),
            Self::SetEnabled { enabled } => f.debug_struct("SetEnabled").field("enabled", enabled).finish(),
            Self::Disconnect => f.write_str("Disconnect"),
        }
    }
}

/// Состояние скробблинга для настроек.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScrobbleStatus {
    /// Отправлять прослушивания.
    pub enabled: bool,
    /// Имя пользователя ListenBrainz, если токен сохранён.
    pub user: Option<String>,
    /// Токен проверяется.
    pub busy: bool,
    /// Итог последнего действия или ошибка отправки (по-русски); пусто — показать состояние.
    pub message: String,
    /// Прослушиваний в очереди на отправку.
    pub pending: u32,
}

/// Команды аккаунта ZeroDB. `Debug` написан вручную: пароль в выводе скрыт.
#[derive(Clone)]
pub enum AccountCommand {
    /// Вход по почте и паролю; итог придёт в `CoreEvent::Account`.
    SignIn { email: String, password: String },
    /// Регистрация; обычно после неё нужно подтвердить почту по ссылке из письма.
    SignUp { email: String, password: String },
    /// Письмо со ссылкой для нового пароля.
    ResetPassword { email: String },
    /// Выйти на этом устройстве.
    SignOut,
    /// Синхронизировать коллекцию сейчас (не дожидаясь очередного раза).
    SyncNow,
    /// Вход через внешний сервис (Google, GitHub): ядро открывает браузер и ждёт ответа
    /// на локальном адресе; итог придёт в `CoreEvent::Account`.
    SignInWith { provider: OAuthProvider },
    /// Отменить ожидание входа через браузер.
    CancelSignIn,
    /// Новая аватарка из файла (ядро уменьшает картинку и загружает в облако).
    SetAvatar { path: std::path::PathBuf },
    /// Убрать аватарку.
    RemoveAvatar,
    /// Имя, которое видно в меню аккаунта.
    SetDisplayName { name: String },
}

/// Внешний сервис входа (Supabase OAuth).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OAuthProvider {
    Google,
    GitHub,
}

impl OAuthProvider {
    /// Имя провайдера в Supabase Auth (`/authorize?provider=…`).
    pub fn id(self) -> &'static str {
        match self {
            Self::Google => "google",
            Self::GitHub => "github",
        }
    }
}

impl std::fmt::Debug for AccountCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SignIn { email, password } => {
                f.debug_struct("SignIn").field("email", email).field("password_len", &password.len()).finish()
            }
            Self::SignUp { email, password } => {
                f.debug_struct("SignUp").field("email", email).field("password_len", &password.len()).finish()
            }
            Self::ResetPassword { email } => f.debug_struct("ResetPassword").field("email", email).finish(),
            Self::SignOut => f.write_str("SignOut"),
            Self::SyncNow => f.write_str("SyncNow"),
            Self::SignInWith { provider } => f.debug_struct("SignInWith").field("provider", provider).finish(),
            Self::CancelSignIn => f.write_str("CancelSignIn"),
            Self::SetAvatar { path } => f.debug_struct("SetAvatar").field("path", path).finish(),
            Self::RemoveAvatar => f.write_str("RemoveAvatar"),
            Self::SetDisplayName { name } => f.debug_struct("SetDisplayName").field("name", name).finish(),
        }
    }
}

/// Состояние аккаунта ZeroDB для настроек.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountStatus {
    /// Почта, если вход выполнен (в том числе без связи: сессия сохранена на устройстве).
    pub email: Option<String>,
    /// Идёт запрос к серверу.
    pub busy: bool,
    /// Итог последнего действия (на языке интерфейса); пусто — показать состояние.
    pub message: String,
    /// `message` — ошибка (показывается акцентным цветом).
    pub error: bool,
    /// Синхронизация коллекции.
    pub sync: SyncStatus,
    /// Имя для меню аккаунта: заданное пользователем, из профиля Google/GitHub или часть почты
    /// до `@`. Пусто — вход не выполнен.
    pub display_name: String,
    /// Аватарка: локальная копия в папке данных (`account/avatar.png`); `None` — нет аватарки.
    pub avatar: Option<std::path::PathBuf>,
    /// Меняется при каждой новой аватарке (путь тот же, содержимое другое): UI перечитывает файл.
    pub avatar_rev: u64,
    /// Открыт браузер для входа через Google/GitHub, ядро ждёт ответа.
    pub waiting_browser: bool,
    /// Чем вошли: `google`, `github`, `email`; пусто — вход не выполнен или ещё неизвестно.
    pub provider: String,
}

/// Устройства аккаунта, которые сейчас в сети (ADR 0004).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DevicesStatus {
    pub link: DevicesLink,
    /// Это устройство первым, остальные по имени. Без связи — пусто.
    pub devices: Vec<DeviceRow>,
    /// Музыка сейчас на другом устройстве: его и показывает плеер (ADR 0004, «Один проигрыватель на аккаунт»).
    pub active: Option<ActiveDevice>,
    /// На это устройство музыка сейчас переносится.
    pub moving: Option<String>,
}

/// Другое устройство, на котором музыка аккаунта.
#[derive(Clone, Debug, PartialEq)]
pub struct ActiveDevice {
    pub id: String,
    pub name: String,
    pub playing: DevicePlaying,
    /// Своя запись этого трека, если она есть: избранное, текст, обложка.
    pub recording: Option<RecordingId>,
    pub cover_key: Option<CoverKey>,
}

/// Связь с каналом устройств.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum DevicesLink {
    /// Вход в аккаунт не выполнен.
    #[default]
    SignedOut,
    /// Подключаемся (или ждём интернет).
    Connecting,
    Online,
    /// На сервере не применён SQL 0004.
    NotSetUp,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceRow {
    pub id: String,
    pub name: String,
    pub platform: DevicePlatform,
    /// Это устройство.
    pub this: bool,
    /// Музыка аккаунта сейчас на нём.
    pub active: bool,
    /// Что на нём играет (у этого устройства — всегда `None`).
    pub playing: Option<DevicePlaying>,
}

/// Что сделать на другом устройстве.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum DeviceAction {
    Play,
    Pause,
    Next,
    Previous,
    Seek { position_ms: u64 },
    SetVolume { volume: f32 },
}

/// Трек на другом устройстве и всё, чтобы досчитать позицию между сообщениями.
#[derive(Clone, Debug, PartialEq)]
pub struct DevicePlaying {
    pub title: String,
    pub artist: String,
    pub status: DevicePlayStatus,
    /// Позиция в момент `at`.
    pub position_ms: u64,
    pub duration_ms: Option<u64>,
    pub speed: f64,
    /// Громкость 0…1; `None` — устройство её не сообщило.
    pub volume: Option<f32>,
    /// Не ответило на последнюю команду.
    pub silent: bool,
    /// Когда сообщение получено (свои монотонные часы).
    pub at: std::time::Instant,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DevicePlayStatus {
    Playing,
    Paused,
    Loading,
}

impl DevicePlaying {
    /// Позиция в момент `now`: идёт только при воспроизведении и не дальше конца трека.
    pub fn position_at(&self, now: std::time::Instant) -> u64 {
        let mut position = self.position_ms;
        if self.status == DevicePlayStatus::Playing {
            position += (now.saturating_duration_since(self.at).as_millis() as f64 * self.speed) as u64;
        }
        self.duration_ms.map_or(position, |d| position.min(d))
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DevicePlatform {
    Windows,
    Android,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoomCommand {
    /// Создать комнату: это устройство — ведущий.
    Create,
    /// Войти по коду или ссылке.
    Join { code: String },
    Leave,
    /// Ведущий: могут ли гости управлять музыкой.
    SetEveryone { on: bool },
}

/// Комната «Слушать вместе» (ADR 0006).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoomStatus {
    /// Код без дефиса; пусто — комнаты нет.
    pub code: String,
    /// Связь с каналом есть.
    pub online: bool,
    /// Это устройство — ведущий.
    pub hosting: bool,
    /// Гости управляют музыкой.
    pub everyone: bool,
    /// Ведущий первым, остальные по имени.
    pub members: Vec<RoomMember>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomMember {
    pub name: String,
    pub host: bool,
    pub this: bool,
}

/// Знаки кода комнаты: без похожих I, L, O, 0, 1.
const ROOM_ALPHABET: &str = "ABCDEFGHJKMNPQRSTUVWXYZ23456789";
pub const ROOM_CODE_LEN: usize = 8;

/// Код комнаты из 8 байт случайности на входе итератора; `None` — байтов не хватило.
pub fn room_code_from(bytes: impl IntoIterator<Item = u8>) -> Option<String> {
    let n = ROOM_ALPHABET.len();
    // Хвост диапазона отбрасываем: иначе первые знаки выпадали бы чаще.
    let limit = 256 / n * n;
    let code: String = bytes
        .into_iter()
        .map(usize::from)
        .filter(|b| *b < limit)
        .map(|b| char::from(ROOM_ALPHABET.as_bytes()[b % n]))
        .take(ROOM_CODE_LEN)
        .collect();
    (code.len() == ROOM_CODE_LEN).then_some(code)
}

/// Код из того, что ввели или вставили: `abcd-efgh`, `ABCDEFGH`, `zerodb://room/ABCD-EFGH`.
pub fn parse_room_code(text: &str) -> Option<String> {
    let text = text.trim().trim_end_matches('/');
    let tail = text.rsplit(['/', '#']).next().unwrap_or(text);
    let code: String = tail.chars().filter(|c| !matches!(c, '-' | ' ')).map(|c| c.to_ascii_uppercase()).collect();
    (code.chars().count() == ROOM_CODE_LEN && code.chars().all(|c| ROOM_ALPHABET.contains(c))).then_some(code)
}

/// Код для показа: `ABCD-EFGH`.
pub fn show_room_code(code: &str) -> String {
    match (code.get(..4), code.get(4..)) {
        (Some(a), Some(b)) if !b.is_empty() => format!("{a}-{b}"),
        _ => code.to_owned(),
    }
}

/// Ссылка-приглашение.
pub fn room_link(code: &str) -> String {
    format!("zerodb://room/{}", show_room_code(code))
}

#[cfg(test)]
mod room_tests {
    use super::*;

    #[test]
    fn code_survives_link_and_typing() {
        let code = room_code_from([0, 255, 30, 31, 8, 9, 10, 11, 12]).unwrap();
        assert_eq!(code, "A9AJKMNP", "255 — за пределом, пропущен");
        assert_eq!(room_code_from([255; 40]), None);
        for text in [room_link(&code), show_room_code(&code), code.to_lowercase(), format!("  {} ", room_link(&code)) + "/"] {
            assert_eq!(parse_room_code(&text).as_deref(), Some(code.as_str()), "{text}");
        }
        for bad in ["", "ABCD", "ABCD-EFG0", "zerodb://room/", "https://x/ABCDEFGHJ"] {
            assert_eq!(parse_room_code(bad), None, "{bad}");
        }
    }
}

/// Состояние синхронизации коллекции (плейлисты, избранное, история).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncStatus {
    /// Идёт обмен с сервером.
    pub running: bool,
    /// Время последней удачной синхронизации, мс Unix.
    pub last_ok_ms: Option<i64>,
    /// Ошибка последней попытки (на языке интерфейса); пусто — всё в порядке.
    pub error: String,
    /// Сколько строк пришло с других устройств в последний раз.
    pub received: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SourceStatus {
    NotConfigured,
    Disabled,
    Ok,
    Testing,
    Error(String),
}

#[derive(Clone, Debug)]
pub struct SourceState {
    pub provider_id: ProviderId,
    pub display_name: String,
    pub enabled: bool,
    pub status: SourceStatus,
    /// Для Subsonic — адрес и логин (без пароля); для Jamendo — признак, что ключ задан.
    pub base_url: Option<String>,
    pub username: Option<String>,
    pub has_secret: bool,
}
