//! Presenter: CoreEvent → модели Slint. Живёт в UI-потоке.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use core_model::i18n::{tr, trf, trn};
use core_model::*;
use phono_core::{CoreHandle, sanitize_preamp_db};
use providers::covers::CoverStore;
use chrono::{DateTime, Datelike, Local};
use slint::{Color, ComponentHandle, Image, Model, ModelRc, SharedString, Timer, TimerMode, VecModel, Weak};

use crate::artwork::{Artwork, Decoded, Target};
use crate::lyrics::{
    LyricsMenuAction, LyricsMode, ShownLine, caption, current_line_index, format_offset, lyrics_mode, menu_entries, shifted_position,
    timeline, transliterate,
};
use crate::media_controls::{MediaSmtc, Playback, TrackMeta};
use crate::{AlbumData, AppWindow, ArtistData, CoverSync, HistoryRowData, LyricsActions, QueueRowData, SearchItemData, TrackRowData, TransferRowData};

mod adapters;
mod blur_zones;
mod albums_online;
mod artist_online;
mod equalizer;
mod history;
mod home;
mod lang;
mod mixes;
mod wave;
mod playback;
mod profile;
mod playlists;
mod account;
mod devices;
pub mod room;
mod onboarding;
mod scrobble;
mod search;
mod services;
mod search_history;
mod pins;
mod tools;
mod stats;
mod smart;

/// Пауза после которой ожидание трека показывает статус (первую секунду индикатора нет).
const WAIT_STATUS_AFTER: Duration = Duration::from_secs(1);
/// После этого срока предлагаем «Взять другую копию».
const WAIT_OFFER_AFTER: Duration = Duration::from_secs(10);
/// Сколько удалённых записей автоматически запрашиваем на лицензию (остальные — по раскрытию).
const REMOTE_DETAILS_PREFETCH: usize = 20;
/// Минимальная длина поискового запроса (после trim), при которой он отправляется в ядро.
pub const MIN_SEARCH_CHARS: usize = 2;

/// Что стоит за строкой выдачи поиска: заголовок, запись или копия.
#[derive(Clone, Copy, PartialEq, Debug)]
enum SearchMeta {
    Header,
    /// Ряд плиток исполнителей вкладки «Всё».
    Strip,
    /// Строка вкладки «Исполнители».
    Artist,
    /// Ряд плиток альбомов вкладки «Всё».
    AlbumStrip,
    /// Ряд плиток публичных плейлистов вкладки «Всё».
    PlaylistStrip,
    /// Строка вкладки «Альбомы» (индекс в `albums_online.hits`).
    Album(usize),
    /// Строка вкладки «Плейлисты» (индекс в `visible_playlists`).
    Playlist,
    Record { recording: RecordingId, remote: bool },
    Copy { recording: RecordingId, candidate: CandidateId },
}

/// Сколько последних текстов песен держим в памяти (показываем только текст текущего трека).
const LYRICS_CACHE: usize = 8;
/// Сколько ждём текст из интернета, прежде чем показать «Текст не найден».
const LYRICS_WAIT: Duration = Duration::from_secs(20);
/// Пауза после смены ширины окна, прежде чем переносить строки текста заново.
const LYRICS_REWRAP_DELAY: Duration = Duration::from_millis(150);

/// Строка короче сменяется быстрее, чтобы список не отставал от песни.
const LYRICS_QUICK_MS: u64 = 1_200;

/// Для чего нарисованы картинки строк текста песни.
#[derive(PartialEq)]
struct LyricsPicKey {
    lines: Vec<SharedString>,
    scale: u32,
    width: u32,
}

type LyricsRows = std::sync::Arc<std::sync::Mutex<Option<Vec<Vec<crate::lyrics_blur::Row>>>>>;
const ROW_COVER_PX: u16 = 64;
const TILE_COVER_PX: u16 = 256;
const NOW_COVER_PX: u16 = 128;
/// Скругление обложки текущего трека в пикселях (доля стороны): мини-обложки нижней панели и трея
/// (8 px на 48 px) и крупная — панель и экран «Сейчас играет» (радиус там = сторона / 16).
const NOW_SMALL_ROUND: f32 = 1.0 / 6.0;
const NOW_BIG_ROUND: f32 = 1.0 / 16.0;
/// Экран «Сейчас играет»: обложка 400 px → берём бакет 512 (providers::covers::SIZES).
const NOW_LARGE_COVER_PX: u16 = 512;

struct Album {
    title: String,
    artist: String,
    tracks: Vec<usize>,
    cover_key: Option<CoverKey>,
    duration_ms: u64,
}

pub struct Presenter {
    ui: Weak<AppWindow>,
    /// Своё воспроизведение: `playback` ниже — то, что показывает плеер, и это может быть другое устройство.
    local_playback: Option<PlaybackSnapshot>,
    /// Музыка сейчас на другом устройстве.
    other: Option<ActiveDevice>,
    /// Комната «Слушать вместе» (пустой код — нет).
    room: core_model::RoomStatus,
    core: CoreHandle,
    covers: CoverStore,
    artwork: Artwork,

    tracks: Vec<LibraryTrackRow>,
    track_index: HashMap<i64, usize>,
    tracks_model: Rc<VecModel<TrackRowData>>,

    albums: Vec<Album>,
    albums_model: Rc<VecModel<AlbumData>>,
    open_album: Option<usize>,
    album_tracks_model: Rc<VecModel<TrackRowData>>,
    album_cover_key: Option<CoverKey>,

    /// Номер текущего запроса: батчи других запросов отбрасываются.
    search_seq: u64,
    search_filter: i32,
    search_query: String,
    /// Выдача по провайдерам (локальный — первый); ответы одного провайдера дописываются.
    search_buckets: Vec<(ProviderId, Vec<SearchRecordingRow>)>,
    search_warnings: Vec<SearchSourceWarning>,
    search_items_model: Rc<VecModel<SearchItemData>>,
    /// Для каждой строки модели `search_items_model`: что это и какие обложки.
    search_meta: Vec<SearchMeta>,
    search_covers: Vec<Option<CoverKey>>,
    /// Записи с раскрытыми «Копиями».
    search_expanded: HashSet<i64>,
    /// Отложенная пересборка выдачи поиска (объединяет серию событий с деталями).
    search_rebuild_pending: bool,
    /// Вкладки поиска, исполнители выдачи и список ожидаемых источников (presenter/search.rs).
    search_ui: search::SearchUi,
    /// Подробности (копии) по записи; запрошены ли уже.
    details: HashMap<i64, Vec<CandidateDetails>>,
    /// Последняя фаза каждой загрузки: при смене фазы детали копии перезапрашиваются.
    transfer_phases: HashMap<u64, TransferPhase>,
    details_requested: HashSet<i64>,
    /// Лицензия короткой подписью для удалённых записей (из первой копии с лицензией).

    /// Состояние источников (настройки) и идентификатор сервера Navidrome, если настроен.
    sources: Vec<SourceState>,
    sub_server_id: Option<String>,
    sources_form_filled: bool,

    transfers: Vec<TransferProgressItem>,
    transfers_model: Rc<VecModel<TransferRowData>>,

    /// Ожидание трека: когда пошло pending-воспроизведение и какая загрузка за ним стоит.
    pending_since: Option<Instant>,
    pending_transfer: Option<TransferId>,

    favorites: Vec<LibraryTrackRow>,
    /// Сердечко сетевого трека, переключённое до ответа ядра (сбрасывается, когда пришёл список избранного).
    remote_favorites: HashMap<i64, bool>,
    favorites_model: Rc<VecModel<TrackRowData>>,

    history: Vec<HistoryEntry>,
    history_model: Rc<VecModel<HistoryRowData>>,
    /// Экран «История»: вся история, отбор и порядок (presenter/history.rs).
    history_view: history::HistoryState,
    /// Страница «Профиль» (presenter/profile.rs).
    profile: profile::ProfileState,

    artists: Vec<ArtistRow>,
    /// Строки экрана «Исполнители»: фонотека и сетевые исполнители из истории (см. `screen_artists`).
    /// Индексы совпадают с `artists_model` и с `Target::ArtistAvatar`.
    artists_screen: Vec<ScreenArtist>,
    artists_model: Rc<VecModel<ArtistData>>,
    /// Имя открытого исполнителя. По нему отсекаются устаревшие ответы ядра.
    artist_name: Option<String>,
    artist_albums: Vec<AlbumRow>,
    artist_albums_model: Rc<VecModel<AlbumData>>,
    artist_tracks: Vec<LibraryTrackRow>,
    artist_tracks_model: Rc<VecModel<TrackRowData>>,
    artist_cover_key: Option<CoverKey>,
    artist_band_rgb: Option<u32>,

    queue_rows: Vec<QueueRow>,
    queue_model: Rc<VecModel<QueueRowData>>,

    playback: Option<PlaybackSnapshot>,
    active_recording: Option<RecordingId>,
    /// Прошлая запись с флагом `playing` в моделях треков (для точечного обновления).
    playing_flag_rec: Option<i64>,
    /// Прошлая «играющая» строка в `history_model` (для точечного обновления).
    history_playing: Option<usize>,
    /// Скрытые экраны (Главная, Избранное, Плейлисты) пропускали запрос обложки — при показе будим таймеры.
    hidden_cover_asks: bool,
    active_candidate: Option<CandidateId>,
    /// Кандидат, для которого уже отправлен `GetCandidateDetails` (чтобы не дублировать запросы).
    now_format_requested: Option<CandidateId>,
    now_cover_key: Option<CoverKey>,
    album_band_rgb: Option<u32>,
    /// Сохранённые настройки из первого `FullSnapshot` уже применены к UI.
    settings_applied: bool,

    /// Последние тексты песен по записи; на экране показывается только текст текущего трека.
    lyrics_cache: Vec<(RecordingId, Option<LyricsData>)>,
    /// Времена строк синхронизированного текста текущего трека, мс по возрастанию.
    lyrics_times: Vec<u64>,
    /// Сами строки (спетые и проигрыши): по ним считается заливка.
    lyrics_shown: Vec<ShownLine>,
    /// Подсвеченная строка (`-1` — нет).
    lyrics_index: i32,
    lyrics_model: Rc<VecModel<SharedString>>,
    /// Размытые картинки строк (lyrics_blur.rs): слабое и сильное размытие, по строке на элемент
    /// (у пустых строк — пустая картинка). Считаются в фоне один раз на текст и масштаб окна.
    lyrics_pics: [Rc<VecModel<Image>>; 4],
    /// Для какого текста и масштаба уже посчитаны (или считаются) картинки.
    lyrics_blur_key: Option<LyricsPicKey>,
    /// Ширина области текста на экране «Сейчас играет», px (0 — экран ещё не открывали): по ней длинные
    /// строки переносятся. Смена ширины ждёт паузы — окно могут тянуть за край.
    lyrics_width: u32,
    lyrics_width_timer: Timer,
    /// Ряды строк, показанные сейчас: те же переносы при другой ширине заново не рисуются.
    lyrics_rows: LyricsRows,
    /// Запись, для которой сейчас показано «Загрузка текста…» (`None` — не ждём).
    lyrics_loading_for: Option<RecordingId>,
    /// Таймаут ожидания текста: по истечении показывает «Текст не найден».
    lyrics_timeout: Timer,
    /// Смещение синхронизации текущей записи, мс (`+` — строки раньше). Хранит ядро.
    lyrics_offset_ms: i64,
    /// «Латиница»: кириллица в текстах показывается транслитом (настройка ядра).
    lyrics_translit: bool,
    /// Действия пунктов меню «⋯» в порядке показа; собираются при открытии меню.
    lyrics_menu: Vec<LyricsMenuAction>,

    /// Системные медиа-элементы управления (SMTC); `None`, если недоступны.
    media: Option<MediaSmtc>,
    /// Ключ, позиция (мс) и момент последней синхронизации SMTC/Discord.
    last_media_sync: Option<(MediaSyncKey, u64, Instant)>,
    /// Скорость, таймер сна, устройства вывода (1.3).
    extras: playback::PlaybackExtras,
    /// Обновления и Discord (presenter/services.rs).
    services: services::ServicesState,

    /// Плейлисты, импорт и отчёт сопоставления (presenter/playlists.rs).
    playlists: playlists::PlaylistState,
    /// Экран «Главная» (presenter/home.rs).
    home: home::HomeState,
    /// Миксы: раздел «Главной» и страница микса (presenter/mixes.rs).
    mixes: mixes::MixesState,
    /// «Моя волна» (presenter/wave.rs).
    wave: wave::WaveUi,
    /// Онлайн-раздел страницы исполнителя и онлайн-релиз на экране «Альбом».
    online_artist: artist_online::OnlineArtistState,
    /// Альбомы в поиске и сохранённые релизы (presenter/albums_online.rs).
    albums_online: albums_online::AlbumsState,
    /// Закреплённые плейлисты (presenter/pins.rs).
    pins: pins::PinState,
    /// История поиска (presenter/search_history.rs).
    search_history: search_history::SearchHistoryState,
    /// Адаптеры и аккаунты (presenter/adapters.rs).
    adapters: adapters::AdaptersState,
    eq: equalizer::EqState,
    /// Фонотека 1.4: порядок, оценки, теги, проверка, копия, перетаскивание (presenter/tools.rs).
    tools: tools::ToolsState,
    /// Статистика прослушиваний: период и модели экрана (presenter/stats.rs).
    stats: stats::StatsState,
    /// 2.0: умные плейлисты — раздел, экран плейлиста, редактор правил (presenter/smart.rs).
    smart: smart::SmartState,
    /// Последние статусы для пересборки строк при смене языка (presenter/lang.rs).
    lang: lang::LangState,
    /// Аватарка аккаунта, которая уже загружена в окно: (путь, версия). Файл читается только при смене.
    acc_avatar_key: Option<(Option<std::path::PathBuf>, u64)>,
    /// Файл `onboarding.json` в папке данных; `None`, пока онбординг не запущен (presenter/onboarding.rs).
    onboarding_path: Option<std::path::PathBuf>,
    /// `blur.json`: в каких частях окна размытая обложка (настройка «Размытие»)
    blur_zones_path: Option<std::path::PathBuf>,
}

impl Presenter {
    pub fn new(ui: &AppWindow, core: CoreHandle, covers: CoverStore, artwork: Artwork) -> Self {
        let p = Self {
            ui: ui.as_weak(),
            local_playback: None,
            other: None,
            room: Default::default(),
            core,
            covers,
            artwork,
            tracks: Vec::new(),
            track_index: HashMap::new(),
            tracks_model: Rc::new(VecModel::default()),
            albums: Vec::new(),
            albums_model: Rc::new(VecModel::default()),
            open_album: None,
            album_tracks_model: Rc::new(VecModel::default()),
            album_cover_key: None,
            search_seq: 0,
            search_filter: 0,
            search_query: String::new(),
            search_buckets: Vec::new(),
            search_warnings: Vec::new(),
            search_items_model: Rc::new(VecModel::default()),
            search_meta: Vec::new(),
            search_covers: Vec::new(),
            search_expanded: HashSet::new(),
            search_rebuild_pending: false,
            search_ui: search::SearchUi::new(ui),
            details: HashMap::new(),
            transfer_phases: HashMap::new(),
            details_requested: HashSet::new(),
            sources: Vec::new(),
            sub_server_id: None,
            sources_form_filled: false,
            transfers: Vec::new(),
            transfers_model: Rc::new(VecModel::default()),
            pending_since: None,
            pending_transfer: None,
            favorites: Vec::new(),
            remote_favorites: HashMap::new(),
            favorites_model: Rc::new(VecModel::default()),
            history: Vec::new(),
            history_model: Rc::new(VecModel::default()),
            history_view: history::HistoryState::new(ui),
            profile: profile::ProfileState::new(ui),
            artists: Vec::new(),
            artists_screen: Vec::new(),
            artists_model: Rc::new(VecModel::default()),
            artist_name: None,
            artist_albums: Vec::new(),
            artist_albums_model: Rc::new(VecModel::default()),
            artist_tracks: Vec::new(),
            artist_tracks_model: Rc::new(VecModel::default()),
            artist_cover_key: None,
            artist_band_rgb: None,
            queue_rows: Vec::new(),
            queue_model: Rc::new(VecModel::default()),
            playback: None,
            active_recording: None,
            playing_flag_rec: None,
            history_playing: None,
            hidden_cover_asks: false,
            active_candidate: None,
            now_format_requested: None,
            now_cover_key: None,
            album_band_rgb: None,
            settings_applied: false,
            lyrics_cache: Vec::new(),
            lyrics_times: Vec::new(),
            lyrics_shown: Vec::new(),
            lyrics_index: -1,
            lyrics_model: Rc::new(VecModel::default()),
            lyrics_pics: std::array::from_fn(|_| Rc::new(VecModel::default())),
            lyrics_blur_key: None,
            lyrics_width: 0,
            lyrics_width_timer: Timer::default(),
            lyrics_rows: LyricsRows::default(),
            lyrics_loading_for: None,
            lyrics_timeout: Timer::default(),
            lyrics_offset_ms: 0,
            lyrics_translit: false,
            lyrics_menu: Vec::new(),
            media: None,
            last_media_sync: None,
            extras: Default::default(),
            services: Default::default(),
            playlists: playlists::PlaylistState::new(ui),
            home: home::HomeState::new(ui),
            mixes: mixes::MixesState::new(ui),
            wave: wave::WaveUi::new(ui),
            online_artist: artist_online::OnlineArtistState::new(ui),
            albums_online: albums_online::AlbumsState::new(ui),
            tools: tools::ToolsState::new(ui),
            stats: stats::StatsState::new(ui),
            smart: smart::SmartState::new(ui),
            pins: pins::PinState::default(),
            search_history: Default::default(),
            adapters: adapters::AdaptersState::new(ui),
            eq: equalizer::EqState::new(ui),
            lang: lang::LangState::default(),
            acc_avatar_key: None,
            onboarding_path: None,
            blur_zones_path: None,
        };
        ui.set_lyrics_lines(ModelRc::from(p.lyrics_model.clone()));
        ui.set_lyrics_pic_sharp(ModelRc::from(p.lyrics_pics[0].clone()));
        ui.set_lyrics_pic_b1(ModelRc::from(p.lyrics_pics[1].clone()));
        ui.set_lyrics_pic_b2(ModelRc::from(p.lyrics_pics[2].clone()));
        ui.set_lyrics_pic_b3(ModelRc::from(p.lyrics_pics[3].clone()));
        ui.set_tracks(ModelRc::from(p.tracks_model.clone()));
        ui.set_albums(ModelRc::from(p.albums_model.clone()));
        ui.set_album_tracks(ModelRc::from(p.album_tracks_model.clone()));
        ui.set_search_items(ModelRc::from(p.search_items_model.clone()));
        ui.set_transfers(ModelRc::from(p.transfers_model.clone()));
        ui.set_favorites(ModelRc::from(p.favorites_model.clone()));
        ui.set_history(ModelRc::from(p.history_model.clone()));
        ui.set_artists(ModelRc::from(p.artists_model.clone()));
        ui.set_artist_albums(ModelRc::from(p.artist_albums_model.clone()));
        ui.set_artist_tracks(ModelRc::from(p.artist_tracks_model.clone()));
        ui.set_queue(ModelRc::from(p.queue_model.clone()));
        p
    }

    pub fn core(&self) -> &CoreHandle {
        &self.core
    }

    fn ui(&self) -> Option<AppWindow> {
        self.ui.upgrade()
    }

    // ================================================================= события ядра

    pub fn apply(&mut self, event: CoreEvent) {
        let Some(ui) = self.ui() else { return };
        let media_dirty = match &event {
            CoreEvent::PlaybackUpdated(p) => {
                let (prev, elapsed) = match self.last_media_sync {
                    Some((k, pos, at)) => (Some((k, pos)), at.elapsed()),
                    None => (None, Duration::ZERO),
                };
                should_sync_media_playback(prev, elapsed, MediaSyncKey::from_playback(p), p.position_ms)
            }
            _ => affects_media(&event, self.active_recording),
        };
        match event {
            CoreEvent::FullSnapshot {
                playback,
                queue,
                replay_gain_mode,
                replay_gain_preamp_db,
                equalizer,
                ui_prefs,
                online_metadata,
                active_transfers,
                crossfade_ms,
                resume_playback,
                output_device,
                ..
            } => {
                self.set_queue(queue);
                self.set_transfers(&ui, active_transfers, true);
                self.set_playback(&ui, playback);
                // Только первый снимок: дальше UI сам держит свои значения и шлёт изменения ядру,
                // а повторный снимок (восстановление свёрнутого окна) их не перезаписывает.
                if !self.settings_applied {
                    self.settings_applied = true;
                    self.apply_saved_settings(&ui, replay_gain_mode, replay_gain_preamp_db, ui_prefs, online_metadata);
                    self.show_equalizer(&ui, equalizer);
                    self.show_audio_settings(&ui, crossfade_ms, output_device);
                    ui.set_resume_playback(resume_playback);
                }
            }
            CoreEvent::OutputDevices { devices, selected } => self.set_output_devices(&ui, devices, selected),
            CoreEvent::PlaybackUpdated(p) => self.set_playback(&ui, p),
            CoreEvent::QueueDelta { ops, .. } => {
                for op in ops {
                    match op {
                        QueueDeltaOp::Reset(rows) => self.set_queue(rows),
                        QueueDeltaOp::UpdateRow { row, .. } => self.update_queue_row(row),
                        // Вставки и перестановки ядро присылает целым Reset.
                        _ => {}
                    }
                }
                // Строка готовящегося трека могла прийти позже статуса: показываем его.
                let shown = self.playback.as_ref().and_then(|p| self.shown_recording(p));
                if shown != self.active_recording {
                    self.active_recording = shown;
                    self.refresh_playing_flags();
                    self.refresh_now(&ui);
                    self.refresh_lyrics(&ui);
                } else if self.active_recording.is_some_and(|r| !self.track_index.contains_key(&r.0)) {
                    // Сетевой трек: название берётся из строки очереди, которая может прийти позже статуса.
                    self.refresh_now(&ui);
                } else {
                    // У локального трека selected_candidate_id тоже приходит со строкой очереди.
                    self.refresh_now_format(&ui);
                }
            }
            CoreEvent::SearchBatch { request_id, provider_id, rows, warning, pending, .. } => {
                if request_id.0 == self.search_seq {
                    self.search_ui.searching = !pending.is_empty();
                    self.search_ui.pending = pending;
                    self.merge_search(provider_id, rows, warning);
                }
            }
            CoreEvent::RecordingDetailsLoaded { recording_id, candidates, .. } => {
                self.details_loaded(recording_id, candidates);
            }
            CoreEvent::CandidateDetailsLoaded { details } => {
                let cand_id = details.candidate_id;
                let list = self.details.entry(details.recording_id.0).or_default();
                match list.iter_mut().find(|c| c.candidate_id == cand_id) {
                    Some(slot) => *slot = details,
                    None => list.push(details),
                }
                if self.active_candidate_id() == Some(cand_id) {
                    self.refresh_now_format(&ui);
                    if self.discord_active() {
                        let meta = self.media_track();
                        self.sync_discord(&meta); // у Discord появилась страница источника для обложки
                    }
                }
                self.schedule_search_rebuild();
            }
            CoreEvent::RecordingPromoted { transient_recording_id, persistent_recording_id, candidate_id_map } => {
                self.recording_promoted(transient_recording_id, persistent_recording_id, &candidate_id_map);
                self.refresh_now(&ui);
            }
            CoreEvent::TransfersUpdated { items, .. } => self.set_transfers(&ui, items, false),
            CoreEvent::CacheStats { ephemeral_bytes, pinned_bytes, limit_bytes } => {
                set_cache(&ui, ephemeral_bytes, pinned_bytes, limit_bytes);
            }
            CoreEvent::CacheStatsUpdated { ephemeral_used_bytes, ephemeral_limit_bytes, pinned_used_bytes } => {
                set_cache(&ui, ephemeral_used_bytes, pinned_used_bytes, ephemeral_limit_bytes);
            }
            CoreEvent::SourcesState { sources } => {
                self.lang.sources = Some(sources.clone());
                self.set_sources(&ui, sources);
            }
            CoreEvent::AdaptersState { adapters } => {
                self.lang.adapters = Some(adapters.clone());
                self.set_adapters(&ui, adapters);
            }
            CoreEvent::Account(s) => {
                self.lang.account = Some(s.clone());
                self.set_account(&ui, s);
            }
            CoreEvent::Devices(s) => self.set_devices(&ui, s),
            CoreEvent::Room(s) => self.set_room(&ui, s),
            CoreEvent::Scrobble(s) => {
                self.lang.scrobble = Some(s.clone());
                self.set_scrobble(&ui, s);
            }
            CoreEvent::Online(e) => self.on_online_event(&ui, e),
            CoreEvent::AdapterCollections { adapter_id, service, result } => {
                self.svc_import_collections(&ui, &adapter_id, &service, result);
            }
            CoreEvent::AdapterImport { state, .. } => self.svc_import_state(&ui, state),
            CoreEvent::SubsonicFormTested { result } => match result {
                Ok(()) => {
                    ui.set_sub_status_text(tr("Соединение есть").into());
                    ui.set_sub_status_kind(2);
                }
                Err(message) => {
                    ui.set_sub_status_text(message.into());
                    ui.set_sub_status_kind(4);
                }
            },
            CoreEvent::CoverPrepared { .. } => {}
            CoreEvent::Library(LibraryEvent::Roots(roots)) => {
                let roots: Vec<SharedString> = roots.into_iter().map(Into::into).collect();
                ui.set_roots(ModelRc::new(VecModel::from(roots)));
            }
            CoreEvent::Library(LibraryEvent::ScanProgress { scanned, added, removed, done, .. }) => {
                ui.set_scanning(!done);
                self.lang.scan = Some((scanned, added, removed, done));
                ui.set_scan_status(lang::scan_status(scanned, added, removed, done).into());
            }
            CoreEvent::Library(LibraryEvent::Tracks { offset, total, rows }) => {
                if offset == 0 {
                    self.set_tracks(&ui, total, rows);
                }
            }
            CoreEvent::Library(LibraryEvent::Favorites { rows }) => self.set_favorites(&ui, rows),
            CoreEvent::Library(LibraryEvent::History { rows }) => self.set_history(&ui, rows),
            CoreEvent::Library(LibraryEvent::AllHistory { rows }) => self.set_all_history(rows),
            CoreEvent::Library(LibraryEvent::Profile(p)) => self.apply_profile(&ui, p),
            CoreEvent::Library(LibraryEvent::Artists { rows }) => {
                self.set_artists(rows);
                // Страница открытого исполнителя могла устареть (сканирование, удаление папки).
                if let Some(name) = self.artist_name.clone() {
                    self.core.send(UiCommand::Library(LibraryCommand::OpenArtist { name }));
                }
            }
            CoreEvent::Library(LibraryEvent::ArtistDetail { name, albums, tracks }) => {
                if self.artist_name.as_deref() == Some(name.as_str()) {
                    self.set_artist_detail(&ui, albums, tracks);
                }
            }
            CoreEvent::Library(LibraryEvent::Lyrics { recording_id, lyrics }) => self.set_lyrics(&ui, recording_id, lyrics),
            CoreEvent::Library(LibraryEvent::LyricsPrefs { transliterate }) => {
                self.lyrics_translit = transliterate;
                self.refresh_lyrics(&ui);
            }
            CoreEvent::Library(LibraryEvent::CoverUpdated { recording_id, cover_key }) => {
                self.cover_updated(&ui, recording_id, CoverKey(cover_key));
            }
            CoreEvent::Library(LibraryEvent::LibraryPrefs { sort, watch_folders }) => {
                self.apply_library_prefs(&ui, sort, watch_folders);
            }
            CoreEvent::Library(LibraryEvent::TagInfo { recording_ids, fields, editable }) => {
                self.on_tag_info(&ui, recording_ids, fields, editable);
            }
            CoreEvent::Library(LibraryEvent::TagsWritten { written, errors }) => self.on_tags_written(&ui, written, errors),
            CoreEvent::Library(LibraryEvent::Problems { duplicates, broken }) => self.on_problems(&ui, duplicates, broken),
            CoreEvent::Library(LibraryEvent::Stats { period, summary }) => self.apply_stats(&ui, period, summary),
            CoreEvent::Home(e) => self.apply_home(&ui, e),
            CoreEvent::Wave(s) => self.apply_wave(&ui, s),
            CoreEvent::Library(LibraryEvent::BackupDone { message }) => ui.set_backup_status(message.into()),
            CoreEvent::Error { message } => {
                self.mix_error(&ui);
                ui.set_error_text(message.into());
            }
            CoreEvent::Playlist(e) => self.apply_playlist(&ui, e),
            CoreEvent::Smart(e) => self.on_smart_event(&ui, e),
        }
        if media_dirty {
            self.sync_media();
        }
        crate::refresh_taskbar(&ui);
    }

    /// Подключает системные медиа-элементы управления к окну (после `show()`).
    pub fn attach_media(&mut self, window: &slint::Window) {
        match MediaSmtc::new(window, self.core.clone()) {
            Ok(m) => self.media = Some(m),
            Err(e) => log::warn!("SMTC недоступен, работаем без системных элементов управления: {e:#}"),
        }
        self.sync_media();
    }

    /// Передаёт системе текущий трек и состояние; SMTC сам отсекает неизменившиеся значения.
    fn sync_media(&mut self) {
        let need_discord = self.discord_active();
        let need_media = self.media.is_some();
        if !need_discord && !need_media {
            return;
        }
        let progress_ms = self.live_position_ms();
        self.last_media_sync =
            self.playback.as_ref().map(|p| (MediaSyncKey::from_playback(p), progress_ms, Instant::now()));
        let track = self.media_track();
        if need_discord {
            self.sync_discord(&track);
        }
        if !need_media {
            return;
        }
        let state = self.playback.as_ref().and_then(|p| Playback::from_status(p.status));
        let speed = self.playback.as_ref().map_or(1.0, |p| p.speed);
        let Some(media) = self.media.as_mut() else { return };
        media.set_track(track);
        if let Some(state) = state {
            media.set_playback(state, progress_ms, speed);
        }
    }

    /// Метаданные текущего трека: из библиотеки, затем из очереди или результатов поиска.
    fn media_track(&self) -> Option<TrackMeta> {
        if let Some(o) = &self.other {
            return Some(TrackMeta {
                title: o.playing.title.clone(),
                artist: o.playing.artist.clone(),
                album: String::new(),
                cover_path: o.cover_key.as_ref().and_then(|k| self.covers.thumbnail_path(k, TILE_COVER_PX)),
                duration: o.playing.duration_ms.map(Duration::from_millis),
            });
        }
        let rec = self.active_recording?;
        let active_entry = self.playback.as_ref().and_then(|p| p.active_entry_id);
        let playback_duration = self.playback.as_ref().and_then(|p| p.duration_ms);
        let (title, artist, album, cover_key, duration_ms) = if let Some(t) =
            self.track_index.get(&rec.0).map(|&i| &self.tracks[i])
        {
            (t.title.clone(), t.artist.clone(), t.album.clone(), t.cover_key.clone(), t.duration_ms.map(u64::from))
        } else if let Some(q) = active_entry.and_then(|e| self.queue_rows.iter().find(|r| r.entry_id == e)) {
            (q.title.clone(), q.artist.clone(), String::new(), q.cover_key.clone(), q.duration_ms.map(u64::from))
        } else {
            let s = self.search_row(rec)?;
            (s.title.clone(), s.artist.clone(), s.album.clone(), s.cover_key.clone(), s.duration_ms.map(u64::from))
        };
        Some(TrackMeta {
            title,
            artist,
            album,
            cover_path: cover_key.and_then(|k| self.covers.thumbnail_path(&k, TILE_COVER_PX)),
            duration: duration_ms.or(playback_duration).map(Duration::from_millis),
        })
    }

    /// Запись, которую показывать как текущую: готовящаяся (ещё грузится), иначе играющая.
    /// Так внизу сразу видно выбранный трек, а не прежний, пока источник отдаёт файл.
    fn shown_recording(&self, p: &PlaybackSnapshot) -> Option<RecordingId> {
        p.pending_entry_id
            .and_then(|e| self.queue_rows.iter().find(|q| q.entry_id == e))
            .map(|q| q.recording_id)
            .or(p.active_recording_id)
    }

    fn set_playback(&mut self, ui: &AppWindow, p: PlaybackSnapshot) {
        self.local_playback = Some(p.clone());
        // Музыка на другом устройстве: своё покажем, когда она вернётся сюда.
        if self.other.is_none() {
            self.show_playback(ui, p);
        }
    }

    fn show_playback(&mut self, ui: &AppWindow, p: PlaybackSnapshot) {
        // Пока трек готовится, кнопка показывает «Пауза» (нажатие — открыть его на паузе).
        let preparing = p.status == PlaybackStatus::PreparingPending;
        ui.set_is_playing(p.status == PlaybackStatus::Playing || (preparing && !p.pending_paused));
        ui.set_position_ms(p.position_ms.min(i32::MAX as u64) as i32);
        ui.set_duration_ms(p.duration_ms.unwrap_or(0).min(i32::MAX as u64) as i32);
        ui.set_volume(p.volume);
        ui.set_muted(p.muted);
        ui.set_shuffle(p.shuffle);
        ui.set_repeat_mode(match p.repeat_mode {
            RepeatMode::Off => 0,
            RepeatMode::All => 1,
            RepeatMode::One => 2,
        });
        self.update_pending(ui, &p);
        self.show_playback_extras(ui, &p);
        let shown = self.shown_recording(&p);
        let rec_changed = self.active_recording != shown;
        let cand_changed = self.active_candidate != p.active_candidate_id;
        let active_entry = p.active_entry_id;
        let prev_entry = self.playback.as_ref().and_then(|q| q.active_entry_id);
        self.active_recording = shown;
        self.active_candidate = p.active_candidate_id;
        self.playback = Some(p);
        if rec_changed || cand_changed {
            self.refresh_playing_flags();
            self.refresh_now(ui);
        }
        if rec_changed {
            self.refresh_lyrics(ui);
        }
        // Подсветка текущего в очереди (и его номер — для «Далее в очереди» на панели).
        if prev_entry != active_entry {
            if let Some(prev) = prev_entry
                && let Some(i) = self.queue_rows.iter().position(|r| r.entry_id == prev)
                && let Some(mut d) = self.queue_model.row_data(i)
                && d.current
            {
                d.current = false;
                self.queue_model.set_row_data(i, d);
            }
            let new_pos = active_entry.and_then(|e| self.queue_rows.iter().position(|r| r.entry_id == e));
            if let Some(i) = new_pos
                && let Some(mut d) = self.queue_model.row_data(i)
                && !d.current
            {
                d.current = true;
                self.queue_model.set_row_data(i, d);
            }
            ui.set_queue_current(new_pos.map_or(-1, |i| i as i32));
            self.refresh_queue_next(ui);
        }
        self.show_wave_playback(ui);
    }

    fn refresh_now(&mut self, ui: &AppWindow) {
        if let Some(other) = self.other.clone() {
            self.refresh_now_elsewhere(ui, &other);
            return;
        }
        let track = self.active_recording.and_then(|r| self.track_index.get(&r.0)).map(|&i| &self.tracks[i]);
        ui.set_has_track(self.active_recording.is_some());
        ui.set_now_recording_id(self.active_recording.map_or(-1, |r| r.0 as i32));
        // Трек не из фонотеки (сеть): название из строки очереди или выдачи поиска.
        let remote = match (track, self.active_recording) {
            (None, Some(rec)) => self
                .queue_rows
                .iter()
                .find(|q| q.recording_id == rec)
                .map(|q| (q.title.clone(), q.artist.clone(), q.cover_key.clone()))
                .or_else(|| self.search_row(rec).map(|r| (r.title.clone(), r.artist.clone(), r.cover_key.clone()))),
            _ => None,
        };
        // Источник для бейджа: у сетевого трека — провайдер из строки очереди.
        let source = match (track, self.active_recording) {
            (Some(_), _) => tr("Локально"),
            (None, Some(rec)) => self
                .queue_rows
                .iter()
                .find(|q| q.recording_id == rec)
                .map(|q| q.provider_badge.clone())
                .unwrap_or_default(),
            (None, None) => String::new(),
        };
        ui.set_now_source(source.into());
        let remote_favorite = self.active_recording.is_some_and(|rec| self.remote_is_favorite(rec.0));
        match (track, &remote) {
            (Some(t), _) => {
                ui.set_now_title(t.title.clone().into());
                ui.set_now_artist(artist_label(&t.artist).into());
                ui.set_now_favorite(t.is_favorite);
            }
            (None, Some((title, artist, _))) => {
                ui.set_now_title(title.clone().into());
                ui.set_now_artist(artist_label(artist).into());
                ui.set_now_favorite(remote_favorite);
            }
            (None, None) => {
                let title = if self.active_recording.is_some() { tr("Загрузка…") } else { tr("Ничего не играет") };
                ui.set_now_title(title.into());
                ui.set_now_artist("".into());
                ui.set_now_favorite(false);
            }
        }
        let key = track.and_then(|t| t.cover_key.clone()).or_else(|| remote.and_then(|r| r.2));
        self.show_now_cover(ui, key);
        self.refresh_now_format(ui);
    }

    fn show_now_cover(&mut self, ui: &AppWindow, key: Option<CoverKey>) {
        self.now_cover_key = key.clone();
        ui.set_now_has_cover(false);
        ui.set_now_big_has_cover(false);
        // Прежний размытый фон остаётся, пока не готов новый: иначе между треками мелькает пустая страница.
        if key.is_none() {
            set_now_big(ui, Image::default(), false);
        }
        if let Some(key) = key {
            if let Some((img, _)) = self.request(&key, NOW_COVER_PX, Target::Now) {
                ui.set_now_cover(crate::artwork::rounded(&img, NOW_SMALL_ROUND));
                ui.set_now_has_cover(true);
            }
            if let Some((img, _)) = self.request(&key, NOW_LARGE_COVER_PX, Target::NowLarge) {
                set_now_big(ui, img, true);
            }
        }
    }

    fn refresh_playing_flags(&mut self) {
        self.refresh_playlist_playing();
        self.refresh_home_recent_playing();
        // tracks_model совпадает с self.tracks по порядку (set_tracks сортирует до построения track_index).
        let prev = self.playing_flag_rec;
        let curr = self.active_recording.map(|r| r.0);
        self.playing_flag_rec = curr;
        if prev != curr
            && let Some(id) = prev
            && let Some(&i) = self.track_index.get(&id)
            && let Some(mut d) = self.tracks_model.row_data(i)
            && d.playing
        {
            d.playing = false;
            self.tracks_model.set_row_data(i, d);
        }
        if let Some(id) = curr
            && let Some(&i) = self.track_index.get(&id)
            && let Some(mut d) = self.tracks_model.row_data(i)
            && !d.playing
        {
            d.playing = true;
            self.tracks_model.set_row_data(i, d);
        }
        let active = self.active_recording.map(|r| r.0 as i32);
        // album_tracks_model: локальный альбом проверяем по self.albums/self.tracks без клона строк;
        // онлайн-релиз (artist_online.rs) может менять recording_id через online_promoted — там полный проход.
        if let Some(oi) = self.open_album
            && self.online_artist.release_tracks.is_none()
            && let Some(album) = self.albums.get(oi)
            && album.tracks.len() == self.album_tracks_model.row_count()
        {
            update_track_playing(&self.album_tracks_model, prev, curr, |i| {
                album.tracks.get(i).and_then(|&ti| self.tracks.get(ti)).map(|t| t.recording_id.0)
            });
        } else {
            for i in 0..self.album_tracks_model.row_count() {
                if let Some(mut d) = self.album_tracks_model.row_data(i) {
                    let playing = Some(d.recording_id) == active;
                    if d.playing != playing {
                        d.playing = playing;
                        self.album_tracks_model.set_row_data(i, d);
                    }
                }
            }
        }
        update_track_playing(&self.favorites_model, prev, curr, |i| self.favorites.get(i).map(|t| t.recording_id.0));
        update_track_playing(&self.artist_tracks_model, prev, curr, |i| self.artist_tracks.get(i).map(|t| t.recording_id.0));
        let [home_liked, _] = self.home.song_models();
        update_track_playing(home_liked, prev, curr, |i| self.favorites.get(i).map(|t| t.recording_id.0));
        update_track_playing(self.mixes.track_model(), prev, curr, |i| self.mixes.track_id(i));
        // online_top: данные приватны в artist_online.rs (вне списка файлов), оставляем полный проход.
        let online_top = self.online_artist.top_model();
        for i in 0..online_top.row_count() {
            let mut d = online_top.row_data(i).unwrap();
            let playing = Some(d.recording_id) == active;
            if d.playing != playing {
                d.playing = playing;
                online_top.set_row_data(i, d);
            }
        }
        if prev != curr {
            for (i, meta) in self.search_meta.iter().enumerate() {
                let SearchMeta::Record { recording, .. } = *meta else { continue };
                let playing = if Some(recording.0) == curr {
                    true
                } else if Some(recording.0) == prev {
                    false
                } else {
                    continue;
                };
                if let Some(mut d) = self.search_items_model.row_data(i)
                    && d.kind == 0
                    && d.playing != playing
                {
                    d.playing = playing;
                    self.search_items_model.set_row_data(i, d);
                }
            }
        }
        let history_playing = self.history_playing_index();
        if self.history_playing != history_playing {
            if let Some(i) = self.history_playing
                && let Some(mut d) = self.history_model.row_data(i)
                && d.playing
            {
                d.playing = false;
                self.history_model.set_row_data(i, d);
            }
            if let Some(i) = history_playing
                && let Some(mut d) = self.history_model.row_data(i)
                && !d.playing
            {
                d.playing = true;
                self.history_model.set_row_data(i, d);
            }
            self.history_playing = history_playing;
        }
    }

    fn track_row(&self, t: &LibraryTrackRow) -> TrackRowData {
        TrackRowData {
            recording_id: t.recording_id.0 as i32,
            title: t.title.clone().into(),
            artist: artist_label(&t.artist).into(),
            album: t.album.clone().into(),
            duration: format_duration(t.duration_ms.map(u64::from)).into(),
            cover: Image::default(),
            has_cover: false,
            favorite: t.is_favorite,
            playing: Some(t.recording_id) == self.active_recording,
            // строки фонотеки — локальные файлы; офлайн-признака у LibraryTrackRow нет
            source: t.source.clone().unwrap_or_else(|| tr("Локально")).into(),
            offline: false,
            rating: i32::from(t.rating),
        }
    }

    /// Поля текущего локального трека, от которых зависит `refresh_now`.
    fn now_track_snapshot(&self) -> Option<(String, String, bool, Option<CoverKey>)> {
        let rec = self.active_recording?;
        let &i = self.track_index.get(&rec.0)?;
        let t = &self.tracks[i];
        Some((t.title.clone(), t.artist.clone(), t.is_favorite, t.cover_key.clone()))
    }

    fn set_tracks(&mut self, ui: &AppWindow, total: u32, rows: Vec<LibraryTrackRow>) {
        let now_before = self.now_track_snapshot();
        self.artwork.forget_targets(|t| matches!(t, Target::Track(_) | Target::Album(_)));
        self.tracks = rows;
        tools::sort_tracks(&mut self.tracks, self.tools.sort);
        self.track_index = self.tracks.iter().enumerate().map(|(i, t)| (t.recording_id.0, i)).collect();
        let data: Vec<_> = self.tracks.iter().map(|t| self.track_row(t)).collect();
        self.tracks_model.set_vec(data);
        self.playing_flag_rec = self.active_recording.map(|r| r.0);
        ui.set_track_count(total as i32);
        self.rebuild_albums();
        if self.now_track_snapshot() != now_before {
            self.refresh_now(ui);
        }
        if let Some(i) = self.open_album
            && i < self.albums.len()
        {
            self.fill_album(ui, i);
        }
    }

    fn rebuild_albums(&mut self) {
        let mut map: HashMap<(String, String), usize> = HashMap::new();
        let mut albums: Vec<Album> = Vec::new();
        for (i, t) in self.tracks.iter().enumerate() {
            let title = album_title_or_placeholder(&t.album);
            let key = (title.to_lowercase(), t.artist.to_lowercase());
            let idx = *map.entry(key).or_insert_with(|| {
                albums.push(Album {
                    title: title.clone(),
                    artist: t.artist.clone(),
                    tracks: Vec::new(),
                    cover_key: None,
                    duration_ms: 0,
                });
                albums.len() - 1
            });
            let a = &mut albums[idx];
            a.tracks.push(i);
            a.duration_ms += t.duration_ms.unwrap_or(0) as u64;
            if a.cover_key.is_none() {
                a.cover_key = t.cover_key.clone();
            }
        }
        // Треки альбома — по диску и номеру, какой бы порядок ни был у списка «Треки».
        for a in &mut albums {
            let tracks = &self.tracks;
            a.tracks.sort_by_cached_key(|&i| {
                let t = &tracks[i];
                (t.disc_no, t.track_no, t.title.to_lowercase())
            });
        }
        albums.sort_by_cached_key(|a| (a.artist.to_lowercase(), a.title.clone()));
        let data: Vec<_> = albums
            .iter()
            .map(|a| AlbumData {
                title: a.title.clone().into(),
                artist: artist_label(&a.artist).into(),
                track_count: a.tracks.len() as i32,
                year: SharedString::new(),
                cover: Image::default(),
                has_cover: false,
            })
            .collect();
        self.albums = albums;
        self.albums_model.set_vec(data);
    }

    /// Избранное: модель и счётчик. Обложки строки запрашивают сами (`request-favorite-cover`).
    fn set_favorites(&mut self, ui: &AppWindow, rows: Vec<LibraryTrackRow>) {
        self.artwork.forget_targets(|t| matches!(t, Target::Favorite(_)));
        let data: Vec<_> = rows.iter().map(|t| self.track_row(t)).collect();
        ui.set_favorites_count(rows.len() as i32);
        self.favorites = rows;
        // список пришёл от ядра — он главнее наших предположений о сетевых треках
        self.remote_favorites.clear();
        self.favorites_model.set_vec(data);
        self.rebuild_home_liked();
        self.refresh_profile();
        // Сетевой трек: его «избранность» знает только этот список.
        if let Some(rec) = self.active_recording
            && !self.track_index.contains_key(&rec.0)
        {
            ui.set_now_favorite(self.remote_is_favorite(rec.0));
        }
    }

    /// Последние прослушивания: для «Главной» и «Исполнителей»; экран «История» — в presenter/history.rs.
    fn set_history(&mut self, ui: &AppWindow, rows: Vec<HistoryEntry>) {
        self.history = rows;
        self.history_changed(ui);
        self.rebuild_home_recent();
        self.rebuild_home_artists();
        self.rebuild_artists_screen();
        self.refresh_profile();
    }

    // Меню «Очередь» в нижней панели: до 5 следующих треков после играющего и пункт «Вся очередь» последним
    // (если следующих нет — «Очередь пуста»). Щелчок по треку — queue-play(id), как в панели очереди.
    fn refresh_queue_next(&self, ui: &AppWindow) {
        let next = &self.queue_rows[self.queue_next_range()];
        let ids: Vec<i32> = next.iter().map(|r| r.entry_id.0 as i32).collect();
        let mut items: Vec<SharedString> = next
            .iter()
            .map(|r| {
                let artist = artist_label(&r.artist);
                let label = if artist.is_empty() { r.title.clone() } else { format!("{} — {artist}", r.title) };
                SharedString::from(label)
            })
            .collect();
        if items.is_empty() {
            items.push(SharedString::from(tr("Очередь пуста")));
        }
        items.push(SharedString::from(tr("Вся очередь")));
        ui.set_queue_next_ids(ModelRc::new(VecModel::from(ids)));
        ui.set_queue_menu_items(ModelRc::new(VecModel::from(items)));
        ui.set_queue_menu_covers(self.queue_menu_covers());
    }

    /// Строки очереди, которые показаны в меню «Очередь»: до 5 после играющего (индексы в `queue_rows`).
    fn queue_next_range(&self) -> std::ops::Range<usize> {
        let active = self.playback.as_ref().and_then(|p| p.active_entry_id);
        let len = self.queue_rows.len();
        let start = self.queue_rows.iter().position(|r| Some(r.entry_id) == active).map_or(0, |i| i + 1).min(len);
        start..(start + 5).min(len)
    }

    /// Обложки меню «Очередь» — из модели очереди (той же, что у строк окна); без обложки — пустая картинка.
    fn queue_menu_covers(&self) -> ModelRc<Image> {
        let covers: Vec<Image> =
            self.queue_next_range().map(|i| self.queue_model.row_data(i).map_or_else(Image::default, |d| d.cover)).collect();
        ModelRc::new(VecModel::from(covers))
    }

    fn set_queue(&mut self, rows: Vec<QueueRow>) {
        self.artwork.forget_targets(|t| matches!(t, Target::Queue(_)));
        let active = self.playback.as_ref().and_then(|p| p.active_entry_id);
        let data: Vec<_> = rows.iter().map(|r| queue_row_data(r, active)).collect();
        let current = rows.iter().position(|r| Some(r.entry_id) == active).map_or(-1, |i| i as i32);
        self.queue_rows = rows;
        self.queue_model.set_vec(data);
        if let Some(ui) = self.ui() {
            ui.set_queue_current(current);
            self.refresh_queue_next(&ui);
        }
        // Заранее — только обложки меню «Очередь»; остальные просят строки панели, когда видны на экране.
        for i in self.queue_next_range() {
            self.request_queue_cover(i);
        }
    }

    pub fn request_queue_cover(&mut self, i: usize) {
        if Self::row_has_cover(self.queue_model.row_data(i).map(|d| d.has_cover)) {
            return;
        }
        if let Some(key) = self.queue_rows.get(i).and_then(|r| r.cover_key.clone())
            && let Some((img, _)) = self.request(&key, ROW_COVER_PX, Target::Queue(i))
        {
            self.set_target_image(Target::Queue(i), Some(img));
        }
    }

    /// Одна строка очереди изменилась (название, обложка, загрузка): правим только её, без пересборки.
    fn update_queue_row(&mut self, row: QueueRow) {
        let Some(i) = self.queue_rows.iter().position(|r| r.entry_id == row.entry_id) else { return };
        let active = self.playback.as_ref().and_then(|p| p.active_entry_id);
        let old = &self.queue_rows[i];
        let cover_changed = old.cover_key != row.cover_key;
        let text_changed = old.title != row.title || old.artist != row.artist || old.provider_badge != row.provider_badge;
        let mut data = queue_row_data(&row, active);
        if !cover_changed && let Some(prev) = self.queue_model.row_data(i) {
            data.cover = prev.cover;
            data.has_cover = prev.has_cover;
        }
        if data == self.queue_model.row_data(i).unwrap_or_default() && !cover_changed {
            self.queue_rows[i] = row;
            return;
        }
        self.queue_rows[i] = row;
        self.queue_model.set_row_data(i, data);
        if cover_changed {
            if let Some(key) = self.queue_rows[i].cover_key.clone()
                && let Some((img, _)) = self.request(&key, ROW_COVER_PX, Target::Queue(i))
            {
                self.set_target_image(Target::Queue(i), Some(img));
            }
        }
        if (cover_changed || text_changed) && self.queue_next_range().contains(&i) {
            if let Some(ui) = self.ui() {
                self.refresh_queue_next(&ui);
            }
        }
    }

    // ================================================================= поиск

    /// Временная запись поиска стала постоянной: id в выдаче, деталях и раскрытых строках меняются на новые.
    fn recording_promoted(&mut self, from: RecordingId, to: RecordingId, map: &[(CandidateId, CandidateId)]) {
        let remap = |c: CandidateId| map.iter().find(|(a, _)| *a == c).map_or(c, |(_, b)| *b);
        for (_, rows) in &mut self.search_buckets {
            for r in rows.iter_mut().filter(|r| r.recording_id == from) {
                r.recording_id = to;
                r.preferred_candidate_id = r.preferred_candidate_id.map(remap);
            }
        }
        if let Some(mut list) = self.details.remove(&from.0) {
            for c in &mut list {
                c.recording_id = to;
                c.candidate_id = remap(c.candidate_id);
            }
            self.details.insert(to.0, list);
        }
        if self.search_expanded.remove(&from.0) {
            self.search_expanded.insert(to.0);
        }
        self.active_candidate = self.active_candidate.map(remap);
        self.now_format_requested = self.now_format_requested.map(remap);
        self.online_promoted(from, to, remap);
        self.mix_promoted(from, to);
        self.rebuild_search();
    }

    /// Строка выдачи по id записи среди всех провайдеров.
    fn search_row(&self, rec: RecordingId) -> Option<&SearchRecordingRow> {
        self.search_buckets.iter().flat_map(|(_, rows)| rows.iter()).find(|r| r.recording_id == rec)
    }

    /// Новый запрос (или пустой: выдача очищается, идущий поиск прерывается).
    fn start_search(&mut self) {
        let previous = SearchRequestId(self.search_seq);
        self.search_seq += 1;
        self.search_buckets.clear();
        self.search_warnings.clear();
        self.search_expanded.clear();
        let (provider_filter, local_only) = match self.search_filter {
            1 => (None, true),
            2 => (
                Some(ProviderId::OpenSubsonic { server_id: self.sub_server_id.clone().unwrap_or_default() }),
                false,
            ),
            3 => (Some(ProviderId::Jamendo), false),
            4 => (Some(ProviderId::InternetArchive), false),
            5 => (Some(ProviderId::Audius), false),
            n => (self.adapters.provider_for_filter(n), false),
        };
        let trimmed_len = self.search_query.trim().chars().count();
        if trimmed_len < MIN_SEARCH_CHARS {
            self.core.send(UiCommand::CancelSearch { request_id: previous });
            self.search_ui.searching = false;
            self.search_ui.pending.clear();
            if let Some(ui) = self.ui() {
                ui.set_search_too_short(trimmed_len > 0);
            }
            self.rebuild_search();
            return;
        }
        if let Some(ui) = self.ui() {
            ui.set_search_too_short(false);
        }
        self.request_search_albums();
        self.request_search_playlists();
        self.search_ui.searching = true;
        // С чипом одного источника локального батча нет: ждём именно этот источник.
        self.search_ui.pending = match &provider_filter {
            Some(p) if *p != ProviderId::LocalLibrary => vec![p.clone()],
            _ => Vec::new(),
        };
        self.core.send(UiCommand::StartSearch {
            request_id: SearchRequestId(self.search_seq),
            query: self.search_query.clone(),
            provider_filter,
            local_only,
        });
        self.rebuild_search();
    }

    pub fn search(&mut self, query: &str) {
        if self.search_query != query {
            // новый запрос — вкладка снова «Всё»
            self.search_ui.tab = 0;
            if let Some(ui) = self.ui() {
                ui.set_search_tab(0);
            }
        }
        self.search_query = query.to_string();
        self.search_history_record(query);
        self.start_search();
    }

    /// Чип источника: тот же запрос с другим фильтром.
    pub fn search_filter_changed(&mut self, filter: i32) {
        self.search_filter = filter;
        self.reset_search_albums();
        if self.search_query.trim().chars().count() >= MIN_SEARCH_CHARS {
            self.start_search();
        }
    }

    /// Плашка «не ответил — повторить»: запрос только к первому источнику с предупреждением.
    /// Выдача та же, поэтому источники, которые ещё отвечают, не прерываются.
    pub fn search_retry(&mut self) {
        if let Some(provider) = self.search_warnings.first().map(|w| w.provider_id.clone()) {
            self.search_warnings.retain(|w| w.provider_id != provider);
            self.search_ui.searching = true;
            if !self.search_ui.pending.contains(&provider) {
                self.search_ui.pending.push(provider.clone());
            }
            let request_id = SearchRequestId(self.search_seq);
            self.core.send(UiCommand::RetrySearchSource { request_id, provider_id: provider });
            self.rebuild_search();
        }
    }

    /// Порция выдачи одного провайдера: дописываем к его списку и перерисовываем.
    fn merge_search(&mut self, provider: ProviderId, rows: Vec<SearchRecordingRow>, warning: Option<SearchSourceWarning>) {
        let idx = match self.search_buckets.iter().position(|(p, _)| *p == provider) {
            Some(i) => i,
            None => {
                self.search_buckets.push((provider.clone(), Vec::new()));
                self.search_buckets.len() - 1
            }
        };
        for row in rows {
            // Запись уже показана (возможно, строкой другого провайдера — копия слилась с ней): меняем на месте.
            let existing = self.search_buckets.iter().enumerate().find_map(|(b, (_, list))| {
                list.iter().position(|r| r.recording_id == row.recording_id).map(|pos| (b, pos))
            });
            match existing {
                Some((b, pos)) => self.search_buckets[b].1[pos] = row,
                None => self.search_buckets[idx].1.push(row),
            }
        }
        // В «Все» сервис адаптера, которому нужен вход, просто молчит: баннер «не ответил» тут ни к чему.
        let quiet = self.search_filter == 0
            && matches!(provider, ProviderId::ExternalAdapter { .. })
            && warning.as_ref().is_some_and(|w| w.reason_code == ReasonCode::AuthRequired);
        if let Some(w) = warning.filter(|_| !quiet) {
            self.search_warnings.retain(|x| x.provider_id != w.provider_id);
            self.search_warnings.push(w);
        }
        if provider != ProviderId::LocalLibrary {
            let ids: Vec<RecordingId> =
                self.search_buckets[idx].1.iter().take(REMOTE_DETAILS_PREFETCH).map(|r| r.recording_id).collect();
            for id in ids {
                self.request_details(id);
            }
        }
        self.rebuild_search();
    }

    /// Подробности записи (копии, лицензии) — один запрос на запись.
    fn request_details(&mut self, rec: RecordingId) {
        if self.details.contains_key(&rec.0) || !self.details_requested.insert(rec.0) {
            return;
        }
        self.core.send(UiCommand::GetRecordingDetails { recording_id: rec });
    }

    fn details_loaded(&mut self, rec: RecordingId, candidates: Vec<CandidateDetails>) {
        self.details.insert(rec.0, candidates);
        if self.active_recording == Some(rec)
            && let Some(ui) = self.ui()
        {
            self.refresh_now_format(&ui);
        }
        self.schedule_search_rebuild();
    }

    /// Откладывает `rebuild_search()` на 40 мс, объединяя серию событий с деталями.
    fn schedule_search_rebuild(&mut self) {
        if self.search_rebuild_pending {
            return;
        }
        self.search_rebuild_pending = true;
        Timer::single_shot(Duration::from_millis(40), || {
            crate::with_presenter(|p| {
                p.search_rebuild_pending = false;
                p.rebuild_search();
            });
        });
    }

    /// Активный кандидат: из снимка воспроизведения или из текущей строки очереди.
    fn active_candidate_id(&self) -> Option<CandidateId> {
        if let Some(c) = self.active_candidate {
            return Some(c);
        }
        let active_entry = self.playback.as_ref().and_then(|p| p.active_entry_id);
        if let Some(entry_id) = active_entry
            && let Some(c) = self.queue_rows.iter().find(|q| q.entry_id == entry_id).and_then(|q| q.selected_candidate_id)
        {
            return Some(c);
        }
        self.active_recording
            .and_then(|rec| self.queue_rows.iter().find(|q| q.recording_id == rec))
            .and_then(|q| q.selected_candidate_id)
    }

    /// Формат и битрейт активного кандидата для экрана «Сейчас играет».
    fn refresh_now_format(&mut self, ui: &AppWindow) {
        let Some(cand) = self.active_candidate_id() else {
            self.now_format_requested = None;
            ui.set_now_format("".into());
            return;
        };
        let found = self
            .active_recording
            .and_then(|r| self.details.get(&r.0))
            .and_then(|cs| cs.iter().find(|c| c.candidate_id == cand))
            .or_else(|| self.details.values().flatten().find(|c| c.candidate_id == cand));
        if let Some(c) = found {
            ui.set_now_format(now_format_label(c).into());
        } else {
            ui.set_now_format("".into());
            if self.now_format_requested != Some(cand) {
                self.now_format_requested = Some(cand);
                self.core.send(UiCommand::GetCandidateDetails { candidate_id: cand });
            }
        }
    }

    /// Раскрыть/свернуть «Копии (N)» строки записи (index — строка модели).
    pub fn search_toggle_copies(&mut self, index: usize) {
        let Some(SearchMeta::Record { recording, .. }) = self.search_meta.get(index).copied() else { return };
        if !self.search_expanded.remove(&recording.0) {
            self.search_expanded.insert(recording.0);
            self.request_details(recording);
        }
        self.rebuild_search();
    }

    /// Действие над копией: 0 играть, 1 скачать, 2 сохранить офлайн, 3 открыть источник, 4 убрать офлайн.
    pub fn search_copy_action(&mut self, index: usize, action: i32) {
        let Some(SearchMeta::Copy { recording, candidate }) = self.search_meta.get(index).copied() else { return };
        let Some(c) = self.details.get(&recording.0).and_then(|cs| cs.iter().find(|c| c.candidate_id == candidate)) else {
            return;
        };
        let a = c.allowed_actions;
        match action {
            0 if a.can_play_now || a.can_download_and_play || a.can_stream_and_play => {
                self.core.send(UiCommand::PlayRecording {
                    recording_id: recording,
                    candidate_id: Some(candidate),
                    enqueue_mode: EnqueueMode::PlayNow,
                });
            }
            // «только слушать» (SoundCloud): ядро скачает ту же запись из другого источника
            1 if a.can_download_and_play || a.can_stream_and_play => {
                self.core.send(UiCommand::StartCandidateDownload { candidate_id: candidate, pin_offline: false });
            }
            2 if a.can_pin_offline || a.can_stream_and_play => {
                // уже лежит в кеше или в библиотеке — закрепляем на месте, иначе скачиваем с закреплением
                let on_disk = matches!(c.local_copy, LocalCopyState::LocalLibrary { .. } | LocalCopyState::CachedEphemeral { .. });
                if on_disk {
                    self.core.send(UiCommand::PinCandidateOffline { candidate_id: candidate });
                } else {
                    self.core.send(UiCommand::StartCandidateDownload { candidate_id: candidate, pin_offline: true });
                }
            }
            3 if a.can_open_external_url => {
                if let Some(url) = c.external_url.clone() {
                    open_external(&url);
                }
            }
            4 if a.can_unpin_offline => {
                self.core.send(UiCommand::UnpinCandidateOffline { candidate_id: candidate });
            }
            _ => {}
        }
    }

    /// Пересобирает модель выдачи: «Треки» (локальные), «Из источников» (удалённые), раскрытые копии.
    fn rebuild_search(&mut self) {
        self.artwork.forget_targets(|t| matches!(t, Target::Search(_)));
        let active = self.active_recording;
        let mut items: Vec<SearchItemData> = Vec::new();
        let mut meta: Vec<SearchMeta> = Vec::new();
        let mut covers: Vec<Option<CoverKey>> = Vec::new();

        let local: Vec<SearchRecordingRow> = self
            .search_buckets
            .iter()
            .filter(|(p, _)| *p == ProviderId::LocalLibrary)
            .flat_map(|(_, rows)| rows.iter().cloned())
            .collect();
        let remote: Vec<(String, SearchRecordingRow)> = self
            .search_buckets
            .iter()
            .filter(|(p, _)| *p != ProviderId::LocalLibrary)
            .flat_map(|(p, rows)| {
                let label = provider_label(p);
                rows.iter().map(move |r| (label.clone(), r.clone()))
            })
            .collect();

        // Исполнители выдачи нужны вкладкам «Всё» (плитки) и «Исполнители».
        self.search_ui.artists = self.collect_search_artists();
        self.collect_album_hits();
        let tab = self.search_ui.tab;

        if tab == 4 {
            let rows: Vec<(String, String, String, Option<CoverKey>)> = self
                .visible_playlists()
                .into_iter()
                .map(|p| (p.title.clone(), Self::playlist_subtitle(p), Self::playlist_source(p), p.cover_key.clone()))
                .collect();
            for (i, (title, artist, detail, cover)) in rows.into_iter().enumerate() {
                items.push(SearchItemData {
                    kind: 8,
                    recording_id: i as i32,
                    title: title.into(),
                    artist: artist.into(),
                    detail: detail.into(),
                    ..Default::default()
                });
                meta.push(SearchMeta::Playlist);
                covers.push(cover);
            }
        } else if tab == 3 {
            for (i, h) in self.albums_online.hits.iter().enumerate() {
                let (title, artist, detail, cover) = self.album_hit_view(h);
                items.push(SearchItemData {
                    kind: 6,
                    recording_id: i as i32,
                    title: title.into(),
                    artist: artist.into(),
                    detail: detail.into(),
                    ..Default::default()
                });
                meta.push(SearchMeta::Album(i));
                covers.push(cover);
            }
        } else if tab == 2 {
            for a in self.search_ui.artists.iter().take(search::MAX_ARTIST_ROWS) {
                items.push(SearchItemData {
                    kind: 4,
                    title: a.name.clone().into(),
                    detail: a.summary().into(),
                    ..Default::default()
                });
                meta.push(SearchMeta::Artist);
                covers.push(a.cover.clone());
            }
        } else {
            if tab == 0 && !self.search_ui.artists.is_empty() {
                push_search_header(&mut items, &mut meta, &mut covers, &tr("Исполнители"));
                items.push(SearchItemData { kind: 3, ..Default::default() });
                meta.push(SearchMeta::Strip);
                covers.push(None);
            }
            if tab == 0 && !self.albums_online.hits.is_empty() {
                push_search_header(&mut items, &mut meta, &mut covers, &tr("Альбомы"));
                items.push(SearchItemData { kind: 5, ..Default::default() });
                meta.push(SearchMeta::AlbumStrip);
                covers.push(None);
            }
            if tab == 0 && !self.visible_playlists().is_empty() {
                push_search_header(&mut items, &mut meta, &mut covers, &tr("Плейлисты"));
                items.push(SearchItemData { kind: 7, ..Default::default() });
                meta.push(SearchMeta::PlaylistStrip);
                covers.push(None);
            }
            if !local.is_empty() {
                push_search_header(&mut items, &mut meta, &mut covers, &tr("Треки"));
                for r in &local {
                    self.push_search_record(&mut items, &mut meta, &mut covers, r, &tr("Локально"), false, active);
                }
            }
            if !remote.is_empty() {
                push_search_header(&mut items, &mut meta, &mut covers, &tr("Из источников"));
                for (label, r) in &remote {
                    self.push_search_record(&mut items, &mut meta, &mut covers, r, label, true, active);
                }
            }
        }

        let banner = self.search_warnings.first().map(|w| trf("Источник {} не ответил — повторить", &[&w.provider_name]));
        self.sync_search_items(items, meta, covers);
        let pending = self.search_ui.pending_text();
        let searching = self.search_ui.searching;
        if let Some(ui) = self.ui() {
            ui.set_search_warning(banner.unwrap_or_default().into());
            ui.set_search_pending(pending.into());
            ui.set_search_searching(searching);
        }
        self.refresh_search_tiles();
        self.refresh_album_tiles();
        self.refresh_playlist_tiles();
        // Выдача короткая — обложки сразу для первых строк.
        for i in 0..self.search_meta.len().min(60) {
            if let Some(key) = self.search_covers[i].clone()
                && let Some((img, _)) = self.request(&key, ROW_COVER_PX, Target::Search(i))
                && !Self::row_has_cover(self.search_items_model.row_data(i).map(|d| d.has_cover))
            {
                self.set_target_image(Target::Search(i), Some(img));
            }
        }
    }

    /// Обновляет модель выдачи на месте: общий префикс правится построчно, хвост добавляется или
    /// удаляется. Список не пересоздаётся целиком, поэтому прокрутка и уже показанные строки стабильны.
    fn sync_search_items(&mut self, mut items: Vec<SearchItemData>, meta: Vec<SearchMeta>, covers: Vec<Option<CoverKey>>) {
        // Обложка остаётся у строки, если на её месте та же запись с тем же ключом.
        for (i, item) in items.iter_mut().enumerate() {
            if self.search_meta.get(i) == Some(&meta[i])
                && self.search_covers.get(i) == Some(&covers[i])
                && let Some(old) = self.search_items_model.row_data(i)
            {
                item.cover = old.cover;
                item.has_cover = old.has_cover;
            }
        }
        let model = self.search_items_model.clone();
        let old_len = model.row_count();
        for (i, item) in items.iter().enumerate() {
            if i < old_len {
                if model.row_data(i).as_ref() != Some(item) {
                    model.set_row_data(i, item.clone());
                }
            } else {
                model.push(item.clone());
            }
        }
        while model.row_count() > items.len() {
            model.remove(model.row_count() - 1);
        }
        self.search_meta = meta;
        self.search_covers = covers;
    }

    #[allow(clippy::too_many_arguments)]
    fn push_search_record(
        &self,
        items: &mut Vec<SearchItemData>,
        meta: &mut Vec<SearchMeta>,
        covers: &mut Vec<Option<CoverKey>>,
        r: &SearchRecordingRow,
        source: &str,
        remote: bool,
        active: Option<RecordingId>,
    ) {
        let rec = r.recording_id;
        let details = self.details.get(&rec.0);
        let license = details.and_then(|cs| cs.iter().find_map(|c| c.license_label.clone())).unwrap_or_default();
        let expanded = self.search_expanded.contains(&rec.0);
        let copies = r.candidate_count.max(details.map_or(0, |cs| cs.len() as u16)) as i32;
        items.push(SearchItemData {
            kind: 0,
            recording_id: rec.0 as i32,
            title: r.title.clone().into(),
            artist: artist_label(&r.artist).into(),
            album: r.album.clone().into(),
            duration: format_duration(r.duration_ms.map(u64::from)).into(),
            source: source.into(),
            license: license.into(),
            copies,
            // удалённые записи всегда раскрываются (там лицензии и выбор копии); локальные — если копий несколько
            expandable: remote || r.candidate_count > 1,
            expanded,
            favorite: r.is_favorite,
            playing: Some(rec) == active,
            offline: matches!(r.badge, AvailabilityBadge::PinnedOffline | AvailabilityBadge::CachedReady),
            ..Default::default()
        });
        meta.push(SearchMeta::Record { recording: rec, remote });
        covers.push(r.cover_key.clone());
        if expanded
            && let Some(list) = details
        {
            for c in list {
                items.push(search_copy_item(c, rec));
                meta.push(SearchMeta::Copy { recording: rec, candidate: c.candidate_id });
                covers.push(None);
            }
        }
    }

    // ================================================================= загрузки и ожидание

    fn recording_title(&self, rec: RecordingId) -> String {
        if let Some(&i) = self.track_index.get(&rec.0) {
            return self.tracks[i].title.clone();
        }
        if let Some(r) = self.search_row(rec) {
            return r.title.clone();
        }
        if let Some(q) = self.queue_rows.iter().find(|q| q.recording_id == rec) {
            return q.title.clone();
        }
        trf("Трек {}", &[&rec.0])
    }

    /// Список загрузок: индикатор (количество и средний %), строки с фазой и отменой.
    /// `full` — полный список (снимок ядра); иначе ядро шлёт только изменившиеся загрузки, и их
    /// надо слить с уже известными: счётчик «Загрузки» по одной порции врал (зависал на ушедшей
    /// загрузке или прятал ещё идущую, когда в фоне качалось несколько треков избранного).
    fn set_transfers(&mut self, ui: &AppWindow, changed: Vec<TransferProgressItem>, full: bool) {
        let items = merge_transfers(if full { Vec::new() } else { std::mem::take(&mut self.transfers) }, &changed);
        let active: Vec<&TransferProgressItem> = items
            .iter()
            .filter(|t| matches!(t.phase, TransferPhase::Queued | TransferPhase::Downloading | TransferPhase::Verifying))
            .collect();
        let known: Vec<u64> = active
            .iter()
            .filter(|t| t.phase == TransferPhase::Downloading)
            .filter_map(|t| t.total_bytes.filter(|&total| total > 0).map(|total| (t.received_bytes.saturating_mul(100) / total).min(100)))
            .collect();
        let pct = if known.is_empty() { -1 } else { (known.iter().sum::<u64>() / known.len() as u64) as i32 };
        ui.set_transfers_active(active.len() as i32);
        ui.set_transfers_pct(pct);

        // Сменилась фаза загрузки копии, которая показана в поиске: статус копии («В кеше» и т.п.) обновляем.
        for t in &changed {
            if self.transfer_phases.insert(t.transfer_id.0, t.phase) == Some(t.phase) {
                continue;
            }
            let shown = self.details.values().flatten().any(|c| c.candidate_id == t.candidate_id);
            if shown {
                self.core.send(UiCommand::GetCandidateDetails { candidate_id: t.candidate_id });
            }
        }

        self.transfers = items;
        if self.transfers.is_empty() {
            self.transfers_model.set_vec(Vec::new());
            ui.set_transfers_open(false);
        } else if ui.get_transfers_open() {
            self.refresh_transfer_rows();
        } else if self.transfers_model.row_count() != self.transfers.len() {
            // закрытому списку нужно только число строк (по нему считается высота)
            self.transfers_model.set_vec(vec![TransferRowData::default(); self.transfers.len()]);
        }
        self.refresh_wait_status(ui);
    }

    /// Строки списка загрузок: собираются, только пока он открыт. Меняются лишь отличающиеся строки.
    pub fn refresh_transfer_rows(&mut self) {
        let rows: Vec<TransferRowData> = self
            .transfers
            .iter()
            .map(|t| TransferRowData {
                transfer_id: t.transfer_id.0 as i32,
                title: self.recording_title(t.recording_id).into(),
                phase: transfer_phase_label(t.phase, t.received_bytes, t.total_bytes).into(),
                reason: if t.phase == TransferPhase::Failed { reason_label(t.reason_code).into() } else { SharedString::new() },
                progress: match (t.phase, t.total_bytes) {
                    (TransferPhase::Downloading, Some(total)) if total > 0 => {
                        (t.received_bytes.saturating_mul(100) / total).min(100) as i32
                    }
                    _ => -1,
                },
                cancellable: matches!(t.phase, TransferPhase::Queued | TransferPhase::Downloading | TransferPhase::Verifying),
            })
            .collect();
        if rows.len() != self.transfers_model.row_count() {
            self.transfers_model.set_vec(rows);
            return;
        }
        for (i, row) in rows.into_iter().enumerate() {
            if self.transfers_model.row_data(i).as_ref() != Some(&row) {
                self.transfers_model.set_row_data(i, row);
            }
        }
    }

    /// Отменить загрузку из списка.
    pub fn cancel_transfer(&self, transfer_id: i32) {
        self.core.send(UiCommand::CancelTransfer { transfer_id: TransferId(transfer_id as u64) });
    }

    /// Запоминаем начало ожидания pending-воспроизведения.
    fn update_pending(&mut self, ui: &AppWindow, p: &PlaybackSnapshot) {
        if p.status == PlaybackStatus::PreparingPending {
            if self.pending_since.is_none() {
                self.pending_since = Some(Instant::now());
            }
            self.pending_transfer = p.pending_transfer_id;
            if !ui.get_wait_pending() {
                ui.set_wait_pending(true);
            }
            self.refresh_wait_status(ui);
        } else {
            self.pending_since = None;
            self.pending_transfer = None;
            if ui.get_wait_pending() {
                ui.set_wait_pending(false);
            }
            if !ui.get_wait_text().is_empty() {
                ui.set_wait_text("".into());
            }
            if ui.get_wait_offer() {
                ui.set_wait_offer(false);
            }
        }
    }

    /// Таймер ожидания (250 мс, пока идёт pending): текст статуса и предложение другой копии.
    pub fn wait_tick(&mut self) {
        if let Some(ui) = self.ui() {
            self.refresh_wait_status(&ui);
        }
    }

    /// Текст ожидания: первая секунда — пусто; дальше фаза загрузки; после 10 с — предложение.
    fn refresh_wait_status(&self, ui: &AppWindow) {
        let Some(since) = self.pending_since else {
            if !ui.get_wait_text().is_empty() {
                ui.set_wait_text("".into());
            }
            if ui.get_wait_offer() {
                ui.set_wait_offer(false);
            }
            return;
        };
        let elapsed = since.elapsed();
        // Готовится трек на другом устройстве: этапов загрузки мы не знаем, другую копию предложить не можем.
        if elapsed < WAIT_STATUS_AFTER || self.other.is_some() {
            if !ui.get_wait_text().is_empty() {
                ui.set_wait_text("".into());
            }
            if ui.get_wait_offer() {
                ui.set_wait_offer(false);
            }
            return;
        }
        let text: SharedString = match self.pending_transfer.and_then(|id| self.transfers.iter().find(|t| t.transfer_id == id)) {
            Some(t) => transfer_phase_label(t.phase, t.received_bytes, t.total_bytes),
            None => tr("Подготовка…"),
        }
        .into();
        let offer = elapsed >= WAIT_OFFER_AFTER;
        if ui.get_wait_text() != text {
            ui.set_wait_text(text);
        }
        if ui.get_wait_offer() != offer {
            ui.set_wait_offer(offer);
        }
    }

    /// «Отменить ожидание»: отмена pending-воспроизведения и его загрузки.
    pub fn cancel_wait(&self) {
        self.core.send(UiCommand::CancelPendingPlay);
        if let Some(id) = self.pending_transfer {
            self.core.send(UiCommand::CancelTransfer { transfer_id: id });
        }
    }

    /// «Взять другую копию»: отменяем текущее ожидание и играем другую копию записи.
    pub fn take_other_copy(&mut self) {
        let Some(entry) = self.playback.as_ref().and_then(|p| p.pending_entry_id) else { return };
        let Some(rec) = self.queue_rows.iter().find(|q| q.entry_id == entry).map(|q| q.recording_id) else { return };
        let bad = self.playback.as_ref().and_then(|p| p.pending_candidate_id);
        let other = self.details.get(&rec.0).and_then(|cs| {
            cs.iter()
                .find(|c| Some(c.candidate_id) != bad && (c.allowed_actions.can_play_now || c.allowed_actions.can_download_and_play || c.allowed_actions.can_stream_and_play))
                .map(|c| c.candidate_id)
        });
        match other {
            Some(candidate) => {
                self.core.send(UiCommand::CancelPendingPlay);
                self.core.send(UiCommand::PlayRecording {
                    recording_id: rec,
                    candidate_id: Some(candidate),
                    enqueue_mode: EnqueueMode::PlayNow,
                });
            }
            None => {
                self.request_details(rec);
                if let Some(ui) = self.ui() {
                    ui.set_error_text(tr("Другой копии пока нет: проверяем источники").into());
                }
            }
        }
    }

    // ================================================================= источники и кеш

    fn set_sources(&mut self, ui: &AppWindow, sources: Vec<SourceState>) {
        let sub = sources.iter().find(|s| matches!(s.provider_id, ProviderId::OpenSubsonic { .. })).cloned();
        self.sub_server_id = sub.as_ref().and_then(|s| match &s.provider_id {
            ProviderId::OpenSubsonic { server_id } if !server_id.is_empty() => Some(server_id.clone()),
            _ => None,
        });
        match &sub {
            Some(s) => {
                let (text, kind) = source_status_text(s);
                ui.set_sub_status_text(text.into());
                ui.set_sub_status_kind(kind);
                ui.set_sub_enabled(s.enabled);
                // форма заполняется один раз из сохранённого сервера; пароль сюда не попадает (его нет в состоянии)
                if !self.sources_form_filled {
                    self.sources_form_filled = true;
                    ui.set_sub_name(s.display_name.clone().into());
                    ui.set_sub_address(s.base_url.clone().unwrap_or_default().into());
                    ui.set_sub_login(s.username.clone().unwrap_or_default().into());
                }
            }
            None => {
                ui.set_sub_status_text(tr("Не настроен").into());
                ui.set_sub_status_kind(0);
                ui.set_sub_enabled(false);
            }
        }
        let by_id = |id: &ProviderId| sources.iter().find(|s| s.provider_id == *id);
        match by_id(&ProviderId::Jamendo) {
            Some(s) => {
                let (text, kind) = source_status_text(s);
                ui.set_jam_status_text(text.into());
                ui.set_jam_status_kind(kind);
                ui.set_jam_enabled(s.enabled);
            }
            None => {
                ui.set_jam_status_text(tr("Не настроен").into());
                ui.set_jam_status_kind(0);
                ui.set_jam_enabled(false);
            }
        }
        match by_id(&ProviderId::InternetArchive) {
            Some(s) => {
                let (text, kind) = source_status_text(s);
                ui.set_ia_status_text(text.into());
                ui.set_ia_status_kind(kind);
                ui.set_ia_enabled(s.enabled);
            }
            None => {
                ui.set_ia_status_text(tr("Выключен").into());
                ui.set_ia_status_kind(1);
                ui.set_ia_enabled(false);
            }
        }
        match by_id(&ProviderId::Audius) {
            Some(s) => {
                let (text, kind) = source_status_text(s);
                ui.set_au_status_text(text.into());
                ui.set_au_status_kind(kind);
                ui.set_au_enabled(s.enabled);
            }
            None => {
                ui.set_au_status_text(tr("Выключен").into());
                ui.set_au_status_kind(1);
                ui.set_au_enabled(false);
            }
        }
        self.sources = sources;
    }

    /// Сохранить сервер Navidrome. Пароль уходит ядру один раз; в состоянии презентера не хранится.
    pub fn sub_save(&self, name: String, address: String, login: String, password: String) {
        let address = address.trim().to_string();
        let display_name = if name.trim().is_empty() { address.clone() } else { name.trim().to_string() };
        self.core.send(UiCommand::Sources(SourcesCommand::SetSubsonic {
            server_id: self.sub_server_id.clone(),
            display_name,
            base_url: address,
            username: login.trim().to_string(),
            password: if password.is_empty() { None } else { Some(password) },
        }));
    }

    /// «Проверить»: сервер проверяется по данным формы, без сохранения. Пустой пароль — сохранённый.
    pub fn sub_test(&self, address: String, login: String, password: String) {
        if let Some(ui) = self.ui() {
            ui.set_sub_status_text(tr("Проверяем…").into());
            ui.set_sub_status_kind(3);
        }
        self.core.send(UiCommand::Sources(SourcesCommand::TestSubsonicForm {
            server_id: self.sub_server_id.clone(),
            base_url: address.trim().to_string(),
            username: login.trim().to_string(),
            password: if password.is_empty() { None } else { Some(password) },
        }));
    }

    pub fn sub_remove(&self) {
        if let Some(id) = &self.sub_server_id {
            self.core.send(UiCommand::Sources(SourcesCommand::RemoveSubsonic { server_id: id.clone() }));
        }
    }

    pub fn sub_enabled_changed(&self, enabled: bool) {
        if let Some(id) = &self.sub_server_id {
            self.source_enabled(ProviderId::OpenSubsonic { server_id: id.clone() }, enabled);
        }
    }

    pub fn jam_save(&self, client_id: String) {
        self.core.send(UiCommand::Sources(SourcesCommand::SetJamendoClientId { client_id: client_id.trim().to_string() }));
    }

    pub fn jam_enabled_changed(&self, enabled: bool) {
        self.source_enabled(ProviderId::Jamendo, enabled);
    }

    pub fn ia_enabled_changed(&self, enabled: bool) {
        self.source_enabled(ProviderId::InternetArchive, enabled);
    }

    pub fn au_enabled_changed(&self, enabled: bool) {
        self.source_enabled(ProviderId::Audius, enabled);
    }

    fn source_enabled(&self, provider_id: ProviderId, enabled: bool) {
        self.core.send(UiCommand::Sources(SourcesCommand::SetSourceEnabled { provider_id, enabled }));
    }

    /// Лимит временного кеша в ГБ (0 — кеш выключен).
    pub fn cache_limit_changed(&self, gb: i32) {
        let limit_bytes = (gb.max(0) as u64) * 1024 * 1024 * 1024;
        self.core.send(UiCommand::SetAudioCacheLimitBytes { limit_bytes });
    }

    pub fn clear_ephemeral_cache(&self) {
        self.core.send(UiCommand::ClearEphemeralAudioCache);
    }
    // ================================================================= обложки

    fn request(&mut self, key: &CoverKey, px: u16, target: Target) -> Option<(Image, u32)> {
        let covers = &self.covers;
        self.artwork.request((key.0.clone(), px), || covers.thumbnail_path(key, px), target)
    }

    /// Строка уже держит свою обложку в модели: повторный запрос (прокрутка назад) не нужен.
    fn row_has_cover(has_cover: Option<bool>) -> bool {
        has_cover == Some(true)
    }

    pub fn request_track_cover(&mut self, index: usize) {
        if Self::row_has_cover(self.tracks_model.row_data(index).map(|d| d.has_cover)) {
            return;
        }
        if let Some(key) = self.tracks.get(index).and_then(|t| t.cover_key.clone())
            && let Some((img, _)) = self.request(&key, ROW_COVER_PX, Target::Track(index))
        {
            self.set_target_image(Target::Track(index), Some(img));
        }
    }

    pub fn request_album_cover(&mut self, index: usize) {
        if Self::row_has_cover(self.albums_model.row_data(index).map(|d| d.has_cover)) {
            return;
        }
        if let Some(key) = self.albums.get(index).and_then(|a| a.cover_key.clone())
            && let Some((img, _)) = self.request(&key, TILE_COVER_PX, Target::Album(index))
        {
            self.set_target_image(Target::Album(index), Some(img));
        }
    }

    pub fn request_favorite_cover(&mut self, index: usize) {
        let Some(ui) = self.ui() else { return };
        if ui.get_page() != 6 {
            self.hidden_cover_asks = true;
            return;
        }
        if Self::row_has_cover(self.favorites_model.row_data(index).map(|d| d.has_cover)) {
            return;
        }
        if let Some(key) = self.favorites.get(index).and_then(|t| t.cover_key.clone())
            && let Some((img, _)) = self.request(&key, ROW_COVER_PX, Target::Favorite(index))
        {
            self.set_target_image(Target::Favorite(index), Some(img));
        }
    }

    pub fn on_cover_decoded(&mut self, d: Decoded) {
        let key_str = d.key.0.clone();
        let (targets, image, evicted) = self.artwork.complete(d);
        for t in evicted {
            self.set_target_image(t, None);
        }
        let Some((img, avg)) = image else { return };
        for t in targets {
            // Цель могла смениться, пока шло декодирование: сверяем ключ.
            if self.target_key(t).as_deref() == Some(key_str.as_str()) {
                match t {
                    Target::AlbumHeader => self.album_band_rgb = Some(avg),
                    Target::ArtistHeader => self.artist_band_rgb = Some(avg),
                    _ => {}
                }
                if matches!(t, Target::AlbumHeader | Target::ArtistHeader) {
                    self.apply_album_band();
                }
                self.set_target_image(t, Some(img.clone()));
            }
        }
    }

    fn target_key(&self, t: Target) -> Option<String> {
        let k = match t {
            Target::Track(i) => self.tracks.get(i)?.cover_key.clone(),
            Target::Album(i) => self.albums.get(i)?.cover_key.clone(),
            Target::Search(i) => self.search_covers.get(i)?.clone(),
            Target::Favorite(i) => self.favorites.get(i)?.cover_key.clone(),
            Target::History(i) => self.history_view.cover_key(i),
            Target::Queue(i) => self.queue_rows.get(i)?.cover_key.clone(),
            Target::Now | Target::NowLarge => self.now_cover_key.clone(),
            Target::AlbumHeader => self.album_cover_key.clone(),
            Target::ArtistAvatar(i) => self.artists_screen.get(i)?.row.cover_key.clone(),
            Target::ArtistAlbum(i) => self.artist_albums.get(i)?.cover_key.clone(),
            Target::ArtistTrack(i) => self.artist_tracks.get(i)?.cover_key.clone(),
            Target::ArtistHeader => self.artist_cover_key.clone(),
            Target::PlaylistTile(_) | Target::PlaylistTrack(_) | Target::PlaylistCover(_) => self.playlist_target_key(t),
            Target::SmartTrack(i) => self.smart_target_key(i),
            Target::HomePlaylist(_)
            | Target::HomeArtist(_)
            | Target::HomeLiked(_)
            | Target::HomeRecent(_)
            | Target::HomeRelease(_)
            | Target::HomeForgotten(_) => self.home_target_key(t),
            Target::HomeMix(..) | Target::MixCover(_) | Target::MixTrack(_) => self.mix_target_key(t),
            Target::HomeWave(i) => self.wave_cover_key(i),
            Target::SearchTile(i) => self.search_tile_key(i),
            Target::SearchAlbumTile(i) => self.album_tile_key(i),
            Target::SearchPlaylistTile(i) => self.playlist_tile_key(i),
            Target::ProfileArtist(_) | Target::ProfileTrack(_) => self.profile.cover_key(t),
            Target::SavedAlbum(i) => self.saved_album_key(i),
            Target::OnlineTop(_) | Target::OnlineLatest(_) | Target::OnlineAlbum(_) => self.online_target_key(t),
        };
        k.map(|k| k.0)
    }

    fn set_target_image(&mut self, t: Target, img: Option<Image>) {
        let has = img.is_some();
        let img = img.unwrap_or_default();
        let set_track = |m: &VecModel<TrackRowData>, i: usize, img: Image| {
            if let Some(mut d) = m.row_data(i) {
                d.cover = img;
                d.has_cover = has;
                m.set_row_data(i, d);
            }
        };
        match t {
            Target::Track(i) => set_track(&self.tracks_model, i, img),
            Target::Search(i) => {
                if let Some(mut d) = self.search_items_model.row_data(i) {
                    d.cover = img;
                    d.has_cover = has;
                    self.search_items_model.set_row_data(i, d);
                }
            }
            Target::Favorite(i) => set_track(&self.favorites_model, i, img),
            Target::History(i) => {
                if let Some(mut d) = self.history_model.row_data(i) {
                    d.cover = img;
                    d.has_cover = has;
                    self.history_model.set_row_data(i, d);
                }
            }
            Target::Album(i) => {
                if let Some(mut d) = self.albums_model.row_data(i) {
                    d.cover = img;
                    d.has_cover = has;
                    self.albums_model.set_row_data(i, d);
                }
            }
            Target::Queue(i) => {
                if let Some(mut d) = self.queue_model.row_data(i) {
                    d.cover = img;
                    d.has_cover = has;
                    self.queue_model.set_row_data(i, d);
                }
                // Обложка строки попала в меню «Очередь» — пересобрать его обложки (не больше 5)
                if self.queue_next_range().contains(&i) {
                    if let Some(ui) = self.ui() {
                        ui.set_queue_menu_covers(self.queue_menu_covers());
                    }
                }
            }
            Target::Now => {
                if let Some(ui) = self.ui() {
                    ui.set_now_cover(if has { crate::artwork::rounded(&img, NOW_SMALL_ROUND) } else { img });
                    ui.set_now_has_cover(has);
                }
            }
            Target::NowLarge => {
                if let Some(ui) = self.ui() {
                    set_now_big(&ui, img, has);
                }
            }
            Target::AlbumHeader => {
                if let Some(ui) = self.ui() {
                    set_album_header(&ui, img, has);
                }
            }
            Target::ArtistAvatar(i) => {
                if let Some(mut d) = self.artists_model.row_data(i) {
                    d.cover = img;
                    d.has_cover = has;
                    self.artists_model.set_row_data(i, d);
                }
            }
            Target::ArtistAlbum(i) => {
                if let Some(mut d) = self.artist_albums_model.row_data(i) {
                    d.cover = img;
                    d.has_cover = has;
                    self.artist_albums_model.set_row_data(i, d);
                }
            }
            Target::ArtistTrack(i) => set_track(&self.artist_tracks_model, i, img),
            Target::ArtistHeader => {
                if let Some(ui) = self.ui() {
                    set_artist_header(&ui, img, has);
                }
            }
            Target::PlaylistTile(_) | Target::PlaylistCover(_) | Target::PlaylistTrack(_) => self.set_playlist_image(t, img, has),
            Target::SmartTrack(i) => self.set_smart_image(i, img, has),
            Target::HomePlaylist(_)
            | Target::HomeArtist(_)
            | Target::HomeLiked(_)
            | Target::HomeRecent(_)
            | Target::HomeRelease(_)
            | Target::HomeForgotten(_) => self.set_home_image(t, img, has),
            Target::HomeMix(..) | Target::MixCover(_) | Target::MixTrack(_) => self.set_mix_image(t, img, has),
            Target::HomeWave(i) => self.set_wave_image(i, img, has),
            Target::SearchTile(i) => self.set_search_tile_image(i, img, has),
            Target::SearchAlbumTile(i) => self.set_album_tile_image(i, img, has),
            Target::SearchPlaylistTile(i) => self.set_playlist_tile_image(i, img, has),
            Target::ProfileArtist(_) | Target::ProfileTrack(_) => self.profile.set_image(t, img, has),
            Target::SavedAlbum(i) => self.set_saved_album_image(i, img, has),
            Target::OnlineTop(_) | Target::OnlineLatest(_) | Target::OnlineAlbum(_) => self.set_online_image(t, img, has),
        }
    }

    /// Окно свёрнуто: отдать всю память обложек.
    pub fn release_artwork(&mut self) {
        for t in self.artwork.clear() {
            self.set_target_image(t, None);
        }
    }

    /// Окно восстановлено: вернуть обложки «сейчас играет», альбома и очереди. Строки списков
    /// запросят свои сами при пересоздании.
    pub fn restore_artwork(&mut self) {
        if let Some(ui) = self.ui() {
            self.refresh_now(&ui);
            if let Some(i) = self.open_album {
                self.fill_album(&ui, i);
            }
            self.request_artist_header(&ui);
            // Окно могло пробыть свёрнутым до другого времени суток.
            self.greeting_tick();
            // Строки на экране (треки, альбомы, исполнители, страница исполнителя) сами перезапросят
            // обложки: смена эпохи будит только видимые строки, а не весь список.
            let epoch = ui.global::<CoverSync>().get_epoch();
            ui.global::<CoverSync>().set_epoch(epoch.wrapping_add(1));
        }
        let rows = std::mem::take(&mut self.queue_rows);
        self.set_queue(rows);
    }

    // ================================================================= альбом

    pub fn open_album(&mut self, index: usize) {
        let Some(ui) = self.ui() else { return };
        if index >= self.albums.len() {
            return;
        }
        self.open_album = Some(index);
        self.leave_online_album();
        self.fill_album(&ui, index);
        ui.set_page(2);
    }

    fn fill_album(&mut self, ui: &AppWindow, index: usize) {
        self.artwork.forget_targets(|t| matches!(t, Target::AlbumHeader));
        let a = &self.albums[index];
        ui.set_album_title(a.title.clone().into());
        ui.set_album_artist(a.artist.clone().into());
        let minutes = a.duration_ms / 60_000;
        ui.set_album_meta(trf("{} · {} мин", &[&tracks_word(a.tracks.len()), &minutes]).into());
        let rows: Vec<_> = a.tracks.iter().map(|&i| self.track_row(&self.tracks[i])).collect();
        self.album_tracks_model.set_vec(rows);
        self.album_cover_key = a.cover_key.clone();
        self.album_band_rgb = None;
        self.apply_album_band();
        set_album_header(&ui, Image::default(), false);
        if let Some(key) = self.album_cover_key.clone()
            && let Some((img, avg)) = self.request(&key, TILE_COVER_PX, Target::AlbumHeader)
        {
            self.album_band_rgb = Some(avg);
            self.apply_album_band();
            set_album_header(&ui, img, true);
        }
    }

    /// Подложки альбома и исполнителя: приглушённый цвет обложки под текущую тему.
    pub fn apply_album_band(&self) {
        let Some(ui) = self.ui() else { return };
        let dark = is_dark(&ui);
        ui.set_album_band(band_color(self.album_band_rgb, dark));
        ui.set_artist_band(band_color(self.artist_band_rgb, dark));
    }

    // ================================================================= исполнители

    fn set_artists(&mut self, rows: Vec<ArtistRow>) {
        self.artists = rows;
        self.rebuild_artists_screen();
        self.rebuild_home_artists();
        self.refresh_profile();
    }

    /// Экран «Исполнители»: фонотека плюс сетевые исполнители из истории (как на главной).
    /// Модель пересобирается, только если список поменялся.
    fn rebuild_artists_screen(&mut self) {
        let list = screen_artists(&self.artists, self.history.iter().map(|h| (h.track.artist.as_str(), h.track.cover_key.clone())));
        if list == self.artists_screen {
            return;
        }
        self.artwork.forget_targets(|t| matches!(t, Target::ArtistAvatar(_)));
        let data: Vec<ArtistData> = list
            .iter()
            .map(|s| ArtistData {
                name: artist_label(&s.row.name).into(),
                summary: if s.heard {
                    tr("Из сети").into()
                } else {
                    artist_counts(s.row.album_count as usize, s.row.track_count as usize).into()
                },
                cover: Image::default(),
                has_cover: false,
            })
            .collect();
        self.artists_screen = list;
        self.artists_model.set_vec(data);
    }

    /// Строка «Исполнители» (или страница): открываем сразу, данные придут от ядра (`ArtistDetail`).
    pub fn open_artist(&mut self, name: String) {
        let Some(ui) = self.ui() else { return };
        // На экране заглушка переведена, а в базе хранится по-русски.
        let name = if name == tr("Неизвестный исполнитель") { "Неизвестный исполнитель".to_string() } else { name };
        self.artist_name = Some(name.clone());
        self.set_artist_detail(&ui, Vec::new(), Vec::new());
        self.request_artist_online(&ui, &name);
        self.core.send(UiCommand::Library(LibraryCommand::OpenArtist { name }));
    }

    fn set_artist_detail(&mut self, ui: &AppWindow, albums: Vec<AlbumRow>, tracks: Vec<LibraryTrackRow>) {
        self.artwork.forget_targets(|t| {
            matches!(t, Target::ArtistAlbum(_) | Target::ArtistTrack(_) | Target::ArtistHeader)
        });
        let name = self.artist_name.clone().unwrap_or_default();
        ui.set_artist_name(artist_label(&name).into());
        // Как в списке исполнителей: группа «Без альбома» (пустое название) альбомом не считается.
        let real_albums = albums.iter().filter(|a| !a.title.trim().is_empty()).count();
        self.set_artist_header_counts(ui, real_albums, tracks.len());
        self.artist_cover_key = albums
            .iter()
            .find_map(|a| a.cover_key.clone())
            .or_else(|| tracks.iter().find_map(|t| t.cover_key.clone()))
            .or_else(|| self.online_artist_picture());

        let album_rows: Vec<AlbumData> = albums
            .iter()
            .map(|a| AlbumData {
                title: album_title_or_placeholder(&a.title).into(),
                artist: name.clone().into(),
                track_count: a.track_count as i32,
                year: SharedString::new(),
                cover: Image::default(),
                has_cover: false,
            })
            .collect();
        self.artist_albums_model.set_vec(album_rows);
        self.artist_albums = albums;

        let track_rows: Vec<TrackRowData> = tracks.iter().map(|t| self.track_row(t)).collect();
        self.artist_tracks_model.set_vec(track_rows);
        self.artist_tracks = tracks;
        // меню альбомов на странице исполнителя: индекс каждого альбома в фонотеке (-1 — нет)
        let lib: Vec<i32> = (0..self.artist_albums.len())
            .map(|i| self.artist_album_library_index(i).map_or(-1, |x| x as i32))
            .collect();
        ui.set_artist_album_lib(ModelRc::new(VecModel::from(lib)));

        self.artist_band_rgb = None;
        set_artist_header(&ui, Image::default(), false);
        self.apply_album_band();
        self.request_artist_header(ui);
    }

    /// Обложка 184 px и цвет подложки страницы исполнителя.
    fn request_artist_header(&mut self, ui: &AppWindow) {
        if let Some(key) = self.artist_cover_key.clone()
            && let Some((img, avg)) = self.request(&key, TILE_COVER_PX, Target::ArtistHeader)
        {
            self.artist_band_rgb = Some(avg);
            self.apply_album_band();
            set_artist_header(&ui, img, true);
        }
    }

    pub fn request_artist_cover(&mut self, index: usize) {
        if Self::row_has_cover(self.artists_model.row_data(index).map(|d| d.has_cover)) {
            return;
        }
        if let Some(key) = self.artists_screen.get(index).and_then(|a| a.row.cover_key.clone())
            && let Some((img, _)) = self.request(&key, ROW_COVER_PX, Target::ArtistAvatar(index))
        {
            self.set_target_image(Target::ArtistAvatar(index), Some(img));
        }
    }

    pub fn request_artist_album_cover(&mut self, index: usize) {
        if Self::row_has_cover(self.artist_albums_model.row_data(index).map(|d| d.has_cover)) {
            return;
        }
        if let Some(key) = self.artist_albums.get(index).and_then(|a| a.cover_key.clone())
            && let Some((img, _)) = self.request(&key, TILE_COVER_PX, Target::ArtistAlbum(index))
        {
            self.set_target_image(Target::ArtistAlbum(index), Some(img));
        }
    }

    pub fn request_artist_track_cover(&mut self, index: usize) {
        if Self::row_has_cover(self.artist_tracks_model.row_data(index).map(|d| d.has_cover)) {
            return;
        }
        if let Some(key) = self.artist_tracks.get(index).and_then(|t| t.cover_key.clone())
            && let Some((img, _)) = self.request(&key, ROW_COVER_PX, Target::ArtistTrack(index))
        {
            self.set_target_image(Target::ArtistTrack(index), Some(img));
        }
    }

    /// Альбом из страницы исполнителя открывается как обычный альбом: находим его в списке альбомов
    /// по первой записи этого альбома (в группе исполнителя).
    pub fn open_artist_album(&mut self, index: usize) {
        if let Some(album) = self.artist_album_library_index(index) {
            self.open_album(album);
        }
    }

    /// Индекс в `albums` (фонотека) для альбома `index` со страницы исполнителя (`artist_albums`).
    /// `None`, если альбома нет в фонотеке (например, группа «Без альбома»).
    pub fn artist_album_library_index(&self, index: usize) -> Option<usize> {
        let title = &self.artist_albums.get(index)?.title;
        let &track = self
            .artist_tracks
            .iter()
            .find(|t| &t.album == title)
            .and_then(|t| self.track_index.get(&t.recording_id.0))?;
        self.albums.iter().position(|a| a.tracks.contains(&track))
    }

    fn artist_ids(&self) -> Vec<RecordingId> {
        self.artist_tracks.iter().map(|t| t.recording_id).collect()
    }

    pub fn play_artist(&self, shuffle: bool) {
        if self.artist_tracks.is_empty() {
            return self.play_online_top_all(shuffle);
        }
        let ids = self.artist_ids();
        let start = if shuffle { pseudo_random(ids.len()) } else { 0 };
        self.play_from(ids, start, shuffle);
    }

    /// Очередь = треки исполнителя с выбранной строки до конца страницы (как у «Избранное»).
    pub fn play_artist_track(&self, index: usize) {
        self.play_from(self.artist_ids(), index, false);
    }

    /// Переносит сохранённые настройки в UI. Установка свойств из Rust не вызывает колбэков,
    /// поэтому обратной записи в ядро здесь нет.
    fn apply_saved_settings(
        &mut self,
        ui: &AppWindow,
        rg_mode: ReplayGainMode,
        preamp_db: f32,
        prefs: UiPrefs,
        online_metadata: bool,
    ) {
        ui.set_theme_mode(theme_to_index(prefs.theme));
        ui.set_reduce_motion(prefs.reduce_motion);
        ui.set_quick_menus(prefs.quick_menus);
        ui.set_quick_select(prefs.quick_select);
        ui.set_quick_sheet(prefs.quick_sheet);
        ui.set_quick_dots(prefs.quick_dots);
        ui.set_online_metadata(online_metadata);
        ui.set_replay_gain_mode(replay_gain_to_index(rg_mode));
        ui.set_replay_gain_preamp(preamp_db);
        ui.set_replay_gain_preamp_text(format_preamp_db(preamp_db).into());
        self.apply_service_prefs(ui, prefs);
        // Фон альбома зависит от темы; пересчитываем, когда тема стала известна.
        self.apply_album_band();
    }

    /// Пользователь выбрал тему: обновляем подложку альбома и сохраняем настройки.
    pub fn theme_changed(&self) {
        self.apply_album_band();
        self.send_ui_prefs();
    }

    /// Пользователь переключил «Уменьшить движение»: сохраняем настройки.
    pub fn reduce_motion_changed(&self) {
        self.send_ui_prefs();
    }

    /// Пользователь выбрал скорость анимации меню или меню выбора: сохраняем настройки.
    pub fn quick_menus_changed(&self) {
        self.send_ui_prefs();
    }

    fn send_ui_prefs(&self) {
        let Some(ui) = self.ui() else { return };
        self.core.send(UiCommand::SetUiPrefs {
            prefs: UiPrefs {
                theme: theme_from_index(ui.get_theme_mode()),
                reduce_motion: ui.get_reduce_motion(),
                quick_menus: ui.get_quick_menus(),
                quick_select: ui.get_quick_select(),
                quick_sheet: ui.get_quick_sheet(),
                quick_dots: ui.get_quick_dots(),
                discord_presence: ui.get_discord_presence(),
                check_updates: ui.get_check_updates(),
                playlist_add_top: ui.get_playlist_add_top(),
            },
        });
    }

    /// Пользователь переключил «Загружать обложки и тексты из интернета».
    pub fn online_metadata_changed(&self, enabled: bool) {
        self.core.send(UiCommand::SetOnlineMetadata { enabled });
    }

    /// Пункт «Обновить обложку и текст» в меню строки или «Сейчас играет».
    pub fn refresh_metadata(&self, recording_id: i32) {
        self.core.send(UiCommand::RefreshMetadata { recording_id: RecordingId(recording_id as i64) });
    }

    /// Пользователь изменил режим ReplayGain или преамп (значения приходят из Slint).
    pub fn replay_gain_changed(&self, mode: i32, preamp_db: f32) {
        let preamp_db = sanitize_preamp_db(preamp_db);
        if let Some(ui) = self.ui() {
            ui.set_replay_gain_preamp_text(format_preamp_db(preamp_db).into());
        }
        self.core.send(UiCommand::SetReplayGain { mode: replay_gain_from_index(mode), preamp_db });
    }

    // ================================================================= текст песни

    fn set_lyrics(&mut self, ui: &AppWindow, recording_id: RecordingId, lyrics: Option<LyricsData>) {
        self.lyrics_cache.retain(|(r, _)| *r != recording_id);
        self.lyrics_cache.push((recording_id, lyrics));
        if self.lyrics_cache.len() > LYRICS_CACHE {
            self.lyrics_cache.remove(0);
        }
        self.refresh_lyrics(ui);
    }

    /// Блок текста для текущего трека. Текст другой записи не показывается.
    /// Нет текста в кеше: при включённых интернет-данных ждём ответ ядра («Загрузка текста…»),
    /// иначе сразу «Текст не найден». Ответ `Lyrics` для записи приходит в `set_lyrics`.
    fn refresh_lyrics(&mut self, ui: &AppWindow) {
        let base = match (self.cached_lyrics(), self.active_recording) {
            (Some(data), _) => lyrics_mode(data.as_ref()),
            (None, None) => LyricsMode::Hidden,
            (None, Some(_)) if ui.get_online_metadata() => LyricsMode::Loading,
            (None, Some(_)) => LyricsMode::NotFound,
        };
        let mode = self.lyrics_wait_mode(ui, base);
        let data = self.cached_lyrics().and_then(|d| d.as_ref());
        // «Латиница»: строки и обычный текст показываем транслитом (подписи источника не трогаем)
        let translit = self.lyrics_translit;
        let show = |s: &str| if translit { transliterate(s) } else { s.to_owned() };
        let duration = self.playback.as_ref().and_then(|p| p.duration_ms);
        let shown = match (mode, data) {
            (LyricsMode::Synced, Some(d)) => timeline(&d.synced, duration, show),
            _ => Vec::new(),
        };
        let lines: Vec<SharedString> = shown.iter().map(|l| SharedString::from(&l.text)).collect();
        let plain = match (mode, data) {
            (LyricsMode::Plain, Some(d)) => show(d.plain.as_deref().unwrap_or_default()),
            _ => String::new(),
        };
        let caption_text = match (mode, data) {
            (LyricsMode::Synced | LyricsMode::Plain, Some(d)) => caption(&d.source),
            _ => String::new(),
        };
        let offset = data.map_or(0, |d| d.offset_ms);
        self.lyrics_offset_ms = offset;
        ui.global::<LyricsActions>().set_offset_text(if offset == 0 { String::new() } else { format_offset(offset) }.into());
        self.lyrics_times = shown.iter().map(|l| l.start_ms).collect();
        self.lyrics_shown = shown;
        self.update_lyrics_blur(ui, &lines);
        self.lyrics_model.set_vec(lines);
        self.lyrics_index = -1;
        ui.set_lyrics_state(mode.code());
        ui.set_lyrics_plain(plain.into());
        ui.set_lyrics_caption(caption_text.into());
        ui.set_lyrics_index(-1);
        // Строку сразу выбираем по последнему снимку ядра: при паузе таймер окна не тикает.
        self.show_lyrics_position(ui);
    }

    /// Кеш текста текущей записи: `Some(None)` — ядро ответило «текста нет».
    fn cached_lyrics(&self) -> Option<&Option<LyricsData>> {
        let active = self.active_recording?;
        self.lyrics_cache.iter().rev().find(|(r, _)| *r == active).map(|(_, d)| d)
    }

    /// Размытые картинки строк для большого экрана: считаются в фоновом потоке, пока окно показывает
    /// строки текстом (без картинок `LyricLine` рисует их тусклым текстом). Тот же текст — ничего не делаем.
    fn update_lyrics_blur(&mut self, ui: &AppWindow, lines: &[SharedString]) {
        let scale = ui.window().scale_factor();
        let key = LyricsPicKey { lines: lines.to_vec(), scale: (scale * 100.0).round() as u32, width: self.lyrics_width };
        if self.lyrics_blur_key.as_ref() == Some(&key) {
            return;
        }
        // сменилась только ширина: старые картинки остаются на экране, пока не готовы новые
        let same_text = self.lyrics_blur_key.as_ref().is_some_and(|k| k.lines == key.lines && k.scale == key.scale);
        let width = key.width as f32;
        self.lyrics_blur_key = Some(key);
        // номер запроса: ответ устаревшего потока отбрасывается
        static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let generation = GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if !same_text {
            for m in &self.lyrics_pics {
                m.set_vec(Vec::new());
            }
            ui.global::<LyricsActions>().set_layout(ModelRc::default());
            *self.lyrics_rows.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        if lines.is_empty() {
            return;
        }
        let text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        let weak = ui.as_weak();
        let shown = self.lyrics_rows.clone();
        let _ = std::thread::Builder::new().name("lyrics-blur".into()).spawn(move || {
            let stale = || GENERATION.load(std::sync::atomic::Ordering::Relaxed) != generation;
            let old = shown.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let Some(out) = crate::lyrics_blur::render(&text, scale, width, old.as_deref(), stale) else { return };
            // картинки (Image) создаются только в потоке окна; модели — те же, что отдал презентер
            let _ = weak.upgrade_in_event_loop(move |ui| {
                if GENERATION.load(std::sync::atomic::Ordering::Relaxed) != generation {
                    return;
                }
                // плотность уровня одна на весь текст: берём у первой нарисованной строки
                let mut density = vec![1.0f32; 4];
                let mut cols: [Vec<Image>; 4] = Default::default();
                let layout: Vec<crate::LyricLayout> = crate::lyrics_blur::slots(&out.rows)
                    .into_iter()
                    .zip(&out.rows)
                    .map(|((top, height), rows)| {
                        let rows: Vec<crate::LyricSpan> = rows.iter().map(|r| crate::LyricSpan { before: r.before, width: r.width }).collect();
                        crate::LyricLayout { top, height, rows: ModelRc::new(VecModel::from(rows)) }
                    })
                    .collect();
                *shown.lock().unwrap_or_else(|e| e.into_inner()) = Some(out.rows);
                for line in out.pictures {
                    match line {
                        Some(l) => {
                            let [b1, b2, b3] = l.blur;
                            let pics = [l.sharp, b1, b2, b3];
                            for (k, p) in pics.into_iter().enumerate() {
                                density[k] = p.density;
                                cols[k].push(Image::from_rgba8(p.buf));
                            }
                        }
                        None => cols.iter_mut().for_each(|c| c.push(Image::default())),
                    }
                }
                ui.set_lyrics_pic_density(ModelRc::new(VecModel::from(density)));
                let set = |m: ModelRc<Image>, v: Vec<Image>| {
                    if let Some(vm) = m.as_any().downcast_ref::<VecModel<Image>>() {
                        vm.set_vec(v);
                    }
                };
                let [c0, c1, c2, c3] = cols;
                set(ui.get_lyrics_pic_sharp(), c0);
                set(ui.get_lyrics_pic_b1(), c1);
                set(ui.get_lyrics_pic_b2(), c2);
                set(ui.get_lyrics_pic_b3(), c3);
                ui.global::<LyricsActions>().set_layout(ModelRc::new(VecModel::from(layout)));
            });
        });
    }

    /// Область текста открылась или изменила ширину: длинные строки переносятся заново.
    pub fn lyrics_width_changed(&mut self, width: f32) {
        // запас справа, чтобы последняя буква не прижималась к краю
        let width = (width - 8.0).max(0.0) as u32;
        if width < 100 || width == self.lyrics_width {
            return;
        }
        let first = self.lyrics_width == 0;
        self.lyrics_width = width;
        let delay = if first { Duration::ZERO } else { LYRICS_REWRAP_DELAY };
        self.lyrics_width_timer.start(slint::TimerMode::SingleShot, delay, || {
            crate::with_presenter(|p| {
                if let Some(ui) = p.ui.upgrade() {
                    let lines: Vec<SharedString> = p.lyrics_model.iter().collect();
                    p.update_lyrics_blur(&ui, &lines);
                }
            });
        });
    }

    /// Режим ожидания текста. `Loading` — пока таймаут не истёк; после него та же запись снова
    /// даёт `NotFound` (события других записей не возвращают «Загрузка текста…»).
    fn lyrics_wait_mode(&mut self, ui: &AppWindow, mode: LyricsMode) -> LyricsMode {
        if mode != LyricsMode::Loading {
            self.lyrics_loading_for = None;
            self.lyrics_timeout.stop();
            return mode;
        }
        if self.lyrics_loading_for != self.active_recording {
            self.lyrics_loading_for = self.active_recording;
            let weak = ui.as_weak();
            self.lyrics_timeout.start(TimerMode::SingleShot, LYRICS_WAIT, move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_lyrics_state(LyricsMode::NotFound.code());
                }
            });
            return LyricsMode::Loading;
        }
        if self.lyrics_timeout.running() { LyricsMode::Loading } else { LyricsMode::NotFound }
    }

    /// Таймер открытого текста (пока музыка играет) или смена позиции в паузе.
    pub fn lyrics_tick(&mut self) {
        if let Some(ui) = self.ui() {
            self.show_lyrics_position(&ui);
        }
    }

    /// Щелчок по строке: песня перематывается на неё (с учётом смещения текста).
    pub fn lyrics_seek(&mut self, index: i32) {
        let Some(line) = usize::try_from(index).ok().and_then(|i| self.lyrics_shown.get(i)) else { return };
        self.core.send(UiCommand::Seek { position_ms: shifted_position(line.start_ms, -self.lyrics_offset_ms) });
    }

    /// Кнопки «−0,5 с» / «+0,5 с»: сдвиг текста относительно звука для текущей записи.
    pub fn lyrics_offset_step(&mut self, delta_ms: i32) {
        let Some(ui) = self.ui() else { return };
        self.lyrics_set_offset(&ui, self.lyrics_offset_ms + i64::from(delta_ms));
    }

    /// Нажали на смещение «+1,0 с»: возвращаем 0.
    pub fn lyrics_offset_reset(&mut self) {
        if let Some(ui) = self.ui() {
            self.lyrics_set_offset(&ui, 0);
        }
    }

    /// Смещение для текущей записи: UI, кеш текста и ядро (сохранение в kv_settings).
    fn lyrics_set_offset(&mut self, ui: &AppWindow, offset_ms: i64) {
        let Some(id) = self.active_recording else { return };
        // тот же предел, что в ядре (`service::lyrics`)
        let offset_ms = offset_ms.clamp(-60_000, 60_000);
        self.lyrics_offset_ms = offset_ms;
        if let Some((_, Some(d))) = self.lyrics_cache.iter_mut().find(|(r, _)| *r == id) {
            d.offset_ms = offset_ms;
        }
        self.core.send(UiCommand::Library(LibraryCommand::SetLyricsOffset { recording_id: id, offset_ms }));
        self.refresh_lyrics(ui);
    }

    /// Меню «⋯» открывается: пункты собираем заново (сеть и «Латиница» могли измениться).
    pub fn lyrics_menu_open(&mut self) {
        let Some(ui) = self.ui() else { return };
        let entries = menu_entries(ui.get_online_metadata(), self.lyrics_translit);
        self.lyrics_menu = entries.iter().map(|(_, action)| *action).collect();
        let labels: Vec<SharedString> = entries.into_iter().map(|(label, _)| SharedString::from(label)).collect();
        ui.global::<LyricsActions>().set_menu_items(ModelRc::new(VecModel::from(labels)));
    }

    /// Пункт меню с номером `index` (как в `lyrics_menu_open`).
    pub fn lyrics_menu_pick(&mut self, index: i32) {
        let Some(action) = usize::try_from(index).ok().and_then(|i| self.lyrics_menu.get(i)).copied() else { return };
        match action {
            LyricsMenuAction::Search(provider) => {
                if let Some(id) = self.active_recording {
                    self.core.send(UiCommand::Library(LibraryCommand::SearchLyrics { recording_id: id, provider }));
                }
            }
            LyricsMenuAction::Translit => self.lyrics_toggle_translit(),
            LyricsMenuAction::PasteOwn => {
                if let Some(ui) = self.ui() {
                    ui.global::<LyricsActions>().set_paste_open(true);
                }
            }
            LyricsMenuAction::Reset => self.lyrics_reset(),
        }
    }

    fn lyrics_toggle_translit(&mut self) {
        let Some(ui) = self.ui() else { return };
        self.lyrics_translit = !self.lyrics_translit;
        self.core.send(UiCommand::Library(LibraryCommand::SetLyricsTransliterate { enabled: self.lyrics_translit }));
        self.refresh_lyrics(&ui);
    }

    /// «Сбросить»: текст убираем из кеша (экран ждёт новый) и ядро ищет заново.
    fn lyrics_reset(&mut self) {
        let (Some(ui), Some(id)) = (self.ui(), self.active_recording) else { return };
        self.lyrics_cache.retain(|(r, _)| *r != id);
        self.core.send(UiCommand::Library(LibraryCommand::ResetLyrics { recording_id: id }));
        self.refresh_lyrics(&ui);
    }

    /// Окно «Свой текст»: отправляем текст текущей записи. Ядро разбирает LRC сам.
    pub fn lyrics_paste_save(&mut self, text: String) {
        let Some(id) = self.active_recording else { return };
        self.core.send(UiCommand::Library(LibraryCommand::SetLyricsManual { recording_id: id, text }));
    }

    fn show_lyrics_position(&mut self, ui: &AppWindow) {
        let at = shifted_position(self.live_position_ms(), self.lyrics_offset_ms);
        let current = current_line_index(&self.lyrics_times, at);
        let actions = ui.global::<LyricsActions>();
        let fill = current.map_or(0.0, |i| {
            let rows = self.lyrics_rows.lock().unwrap_or_else(|e| e.into_inner());
            self.lyrics_shown[i].fill(at, rows.as_ref().and_then(|r| r.get(i)).map(Vec::as_slice))
        });
        actions.set_progress(fill);
        let index = current.map_or(-1, |i| i as i32);
        if index != self.lyrics_index {
            self.lyrics_index = index;
            let quick = current.is_some_and(|i| self.lyrics_times.get(i + 1).is_some_and(|n| n - self.lyrics_times[i] < LYRICS_QUICK_MS));
            actions.set_quick(quick);
            ui.set_lyrics_index(index);
        }
    }

    // ================================================================= обложки: обновление

    /// Новая обложка у записи: меняем ключ во всех моделях, где она есть, и перезапрашиваем миниатюры.
    fn cover_updated(&mut self, ui: &AppWindow, recording_id: RecordingId, key: CoverKey) {
        let rid = recording_id.0;
        let mut reload: Vec<Target> = Vec::new();

        if let Some(&i) = self.track_index.get(&rid) {
            self.tracks[i].cover_key = Some(key.clone());
            reload.push(Target::Track(i));
            for (ai, a) in self.albums.iter_mut().enumerate() {
                if a.cover_key.is_none() && a.tracks.contains(&i) {
                    a.cover_key = Some(key.clone());
                    reload.push(Target::Album(ai));
                }
            }
            if let Some(oi) = self.open_album
                && self.albums.get(oi).is_some_and(|a| a.tracks.contains(&i))
            {
                self.fill_album(ui, oi);
            }
        }
        for (k, f) in self.favorites.iter_mut().enumerate() {
            if f.recording_id == recording_id {
                f.cover_key = Some(key.clone());
                reload.push(Target::Favorite(k));
            }
        }
        for h in self.history.iter_mut().filter(|h| h.track.recording_id == recording_id) {
            h.track.cover_key = Some(key.clone());
        }
        reload.extend(self.history_view.cover_updated(recording_id, &key).into_iter().map(Target::History));
        for k in 0..self.search_meta.len() {
            if let SearchMeta::Record { recording, .. } = self.search_meta[k]
                && recording == recording_id
            {
                self.search_covers[k] = Some(key.clone());
                reload.push(Target::Search(k));
            }
        }
        for (k, q) in self.queue_rows.iter_mut().enumerate() {
            if q.recording_id == recording_id {
                q.cover_key = Some(key.clone());
                reload.push(Target::Queue(k));
            }
        }
        for (k, t) in self.artist_tracks.iter_mut().enumerate() {
            if t.recording_id == recording_id {
                t.cover_key = Some(key.clone());
                reload.push(Target::ArtistTrack(k));
            }
        }
        // Страница исполнителя и список «Исполнители»: аватар, плитки альбомов и шапка.
        // Как у альбомов выше: пустой ключ заполняется, уже заданная обложка не меняется.
        if let Some(&i) = self.track_index.get(&rid) {
            let artist = self.tracks[i].artist.clone();
            let album = self.tracks[i].album.clone();
            for a in self.artists.iter_mut() {
                if a.name == artist && a.cover_key.is_none() {
                    a.cover_key = Some(key.clone());
                }
            }
            for (k, a) in self.artists_screen.iter_mut().enumerate() {
                if a.row.name == artist && a.row.cover_key.is_none() {
                    a.row.cover_key = Some(key.clone());
                    reload.push(Target::ArtistAvatar(k));
                }
            }
            if self.artist_name.as_deref() == Some(artist.as_str()) {
                for (k, a) in self.artist_albums.iter_mut().enumerate() {
                    if a.title == album && a.cover_key.is_none() {
                        a.cover_key = Some(key.clone());
                        reload.push(Target::ArtistAlbum(k));
                    }
                }
                if self.artist_cover_key.is_none() {
                    self.artist_cover_key = Some(key.clone());
                    reload.push(Target::ArtistHeader);
                }
            }
        }
        self.playlist_cover_updated(recording_id, &key);
        reload.extend(self.mix_cover_updated(recording_id, &key));
        for t in reload {
            self.reload_cover(t);
        }
        if self.active_recording == Some(recording_id) {
            self.refresh_now(ui);
        }
    }

    /// Снять старую миниатюру строки и запросить новую по её ключу.
    fn reload_cover(&mut self, t: Target) {
        self.artwork.forget_targets(|x| *x == t);
        self.set_target_image(t, None);
        match t {
            Target::Track(i) => self.request_track_cover(i),
            Target::Album(i) => self.request_album_cover(i),
            Target::Favorite(i) => self.request_favorite_cover(i),
            Target::History(i) => self.request_history_cover(i),
            Target::ArtistTrack(i) => self.request_artist_track_cover(i),
            Target::ArtistAvatar(i) => self.request_artist_cover(i),
            Target::MixTrack(i) => self.request_mix_track_cover(i as i32),
            Target::ArtistAlbum(i) => self.request_artist_album_cover(i),
            Target::ArtistHeader => {
                if let Some(ui) = self.ui() {
                    self.request_artist_header(&ui);
                }
            }
            Target::Search(i) => {
                if let Some(key) = self.search_covers.get(i).and_then(|k| k.clone())
                    && let Some((img, _)) = self.request(&key, ROW_COVER_PX, t)
                {
                    self.set_target_image(t, Some(img));
                }
            }
            Target::Queue(i) => {
                if let Some(key) = self.queue_rows.get(i).and_then(|r| r.cover_key.clone())
                    && let Some((img, _)) = self.request(&key, ROW_COVER_PX, t)
                {
                    self.set_target_image(t, Some(img));
                }
            }
            _ => {}
        }
    }

    // ================================================================= действия UI

    fn ids_from(&self, indices: &[usize]) -> Vec<RecordingId> {
        indices.iter().filter_map(|&i| self.tracks.get(i)).map(|t| t.recording_id).collect()
    }

    pub fn play_track(&self, index: usize) {
        let ids = self.ids_from(&(0..self.tracks.len()).collect::<Vec<_>>());
        self.play_from(ids, index, false);
    }

    pub fn play_all(&self, shuffle: bool) {
        let ids = self.ids_from(&(0..self.tracks.len()).collect::<Vec<_>>());
        let start = if shuffle { pseudo_random(ids.len()) } else { 0 };
        self.play_from(ids, start, shuffle);
    }

    pub fn play_album_track(&self, index: usize) {
        if let Some(ids) = self.online_album_ids() {
            return self.play_from(ids, index, false);
        }
        if let Some(a) = self.open_album.and_then(|i| self.albums.get(i)) {
            self.play_from(self.ids_from(&a.tracks), index, false);
        }
    }

    pub fn play_album(&self, shuffle: bool) {
        if let Some(ids) = self.online_album_ids() {
            let start = if shuffle { pseudo_random(ids.len()) } else { 0 };
            return self.play_from(ids, start, shuffle);
        }
        if let Some(a) = self.open_album.and_then(|i| self.albums.get(i)) {
            let start = if shuffle { pseudo_random(a.tracks.len()) } else { 0 };
            self.play_from(self.ids_from(&a.tracks), start, shuffle);
        }
    }

    /// Меню альбома: играть альбом `index` (индекс в `albums`) с начала.
    pub fn play_album_at(&self, index: usize, shuffle: bool) {
        let Some(a) = self.albums.get(index) else { return };
        let start = if shuffle { pseudo_random(a.tracks.len()) } else { 0 };
        self.play_from(self.ids_from(&a.tracks), start, shuffle);
    }

    /// Меню альбома: добавить альбом `index` в очередь — следующим (`next`) или в конец.
    /// «Следующим» вставляется сразу после текущего трека, поэтому идём с конца, чтобы порядок альбома сохранился.
    pub fn queue_album_at(&self, index: usize, next: bool) {
        let Some(a) = self.albums.get(index) else { return };
        let ids = self.ids_from(&a.tracks);
        let mode = if next { EnqueueMode::PlayNext } else { EnqueueMode::AppendEnd };
        self.core.send(UiCommand::EnqueueRecordings { recording_ids: ids, mode });
    }

    /// Избранное как очередь: «Играть» / двойной клик — с выбранной строки, до конца списка.
    pub fn play_favorite(&self, index: usize) {
        self.play_from(self.favorite_ids(), index, false);
    }

    pub fn play_favorites(&self, shuffle: bool) {
        let ids = self.favorite_ids();
        let start = if shuffle { pseudo_random(ids.len()) } else { 0 };
        self.play_from(ids, start, shuffle);
    }

    fn favorite_ids(&self) -> Vec<RecordingId> {
        self.favorites.iter().map(|t| t.recording_id).collect()
    }

    /// Перенос строки «Избранного» мышью: `from` — строка до переноса, `to` — новая позиция (индекс после удаления).
    pub fn move_favorite(&mut self, from: i32, to: i32) {
        let (Ok(from), Ok(new_index)) = (usize::try_from(from), usize::try_from(to)) else {
            return;
        };
        let Some(row) = self.favorites.get(from) else {
            return;
        };
        self.core.send(UiCommand::Library(LibraryCommand::MoveFavorite { recording_id: row.recording_id, new_index }));
    }

    /// Запись из короткой истории («Недавние песни»): играет только она, очередь не меняется.
    pub fn play_history_entry(&self, index: usize) {
        if let Some(h) = self.history.get(index) {
            self.play_history_recording(h.track.recording_id);
        }
    }

    fn play_history_recording(&self, recording_id: RecordingId) {
        self.core.send(UiCommand::PlayRecording { recording_id, candidate_id: None, enqueue_mode: EnqueueMode::PlayNow });
    }

    pub fn clear_history(&self) {
        self.core.send(UiCommand::Library(LibraryCommand::ClearHistory));
    }

    pub fn play_search_result(&self, index: usize) {
        if let Some(SearchMeta::Record { recording, .. }) = self.search_meta.get(index).copied() {
            let candidate = self.search_row(recording).and_then(|r| r.preferred_candidate_id);
            self.core.send(UiCommand::PlayRecording {
                recording_id: recording,
                candidate_id: candidate,
                enqueue_mode: EnqueueMode::PlayNow,
            });
        }
    }

    /// Очередь = список: треки до `start` не нужны, `start` играет, остальные следом.
    fn play_from(&self, ids: Vec<RecordingId>, start: usize, shuffle: bool) {
        if ids.is_empty() {
            return;
        }
        let start = start.min(ids.len() - 1);
        self.core.send(UiCommand::ClearQueue { keep_active: false });
        self.core.send(UiCommand::PlayRecording {
            recording_id: ids[start],
            candidate_id: None,
            enqueue_mode: EnqueueMode::PlayNow,
        });
        // Остальной список — одной командой: по команде на трек ядро сотни раз пересобирало бы
        // очередь, а событие плеера «играет» ждало бы за ними (висело «Подготовка…»).
        let rest: Vec<RecordingId> = ids.iter().skip(start + 1).chain(ids.iter().take(start)).copied().collect();
        if !rest.is_empty() {
            self.core.send(UiCommand::EnqueueRecordings { recording_ids: rest, mode: EnqueueMode::AppendEnd });
        }
        self.core.send(UiCommand::SetShuffle { enabled: shuffle });
    }

    pub fn toggle_favorite(&mut self, recording_id: i64) {
        // Текущее состояние: трек фонотеки, список избранного (там и сетевые записи) или строка поиска.
        let current = match self.track_index.get(&recording_id) {
            Some(&i) => self.tracks[i].is_favorite,
            None => self.remote_is_favorite(recording_id),
        };
        let fav = !current;
        if let Some(&i) = self.track_index.get(&recording_id) {
            self.tracks[i].is_favorite = fav;
        } else {
            // сетевой трек: запоминаем до ответа ядра, чтобы повторный щелчок отменял, а не повторял
            self.remote_favorites.insert(recording_id, fav);
        }
        for (_, rows) in &mut self.search_buckets {
            for r in rows.iter_mut().filter(|r| r.recording_id.0 == recording_id) {
                r.is_favorite = fav;
            }
        }
        if Some(RecordingId(recording_id)) == self.active_recording
            && let Some(ui) = self.ui()
        {
            ui.set_now_favorite(fav);
            crate::refresh_taskbar(&ui);
        }
        for t in self.artist_tracks.iter_mut().filter(|t| t.recording_id.0 == recording_id) {
            t.is_favorite = fav;
        }
        self.core.send(UiCommand::Library(LibraryCommand::SetFavorite { recording_id: RecordingId(recording_id), favorite: fav }));
        // tracks_model совпадает с self.tracks по порядку — правим только одну строку.
        if let Some(&i) = self.track_index.get(&recording_id)
            && let Some(mut d) = self.tracks_model.row_data(i)
            && d.favorite != fav
        {
            d.favorite = fav;
            self.tracks_model.set_row_data(i, d);
        }
        self.mixes.set_favorite(recording_id, fav);
        let [home_liked, home_recent] = self.home.song_models();
        let online_top = self.online_artist.top_model();
        let mix_tracks = self.mixes.track_model();
        for m in [&self.album_tracks_model, &self.favorites_model, &self.artist_tracks_model, home_liked, home_recent, online_top, mix_tracks] {
            for r in 0..m.row_count() {
                let mut d = m.row_data(r).unwrap();
                if d.recording_id as i64 == recording_id {
                    d.favorite = fav;
                    m.set_row_data(r, d);
                }
            }
        }
        for r in 0..self.search_items_model.row_count() {
            let mut d = self.search_items_model.row_data(r).unwrap();
            if d.kind == 0 && d.recording_id as i64 == recording_id {
                d.favorite = fav;
                self.search_items_model.set_row_data(r, d);
            }
        }
        self.history_view.set_favorite(recording_id, fav);
        for r in 0..self.history_model.row_count() {
            let mut d = self.history_model.row_data(r).unwrap();
            if d.recording_id as i64 == recording_id {
                d.favorite = fav;
                self.history_model.set_row_data(r, d);
            }
        }
    }

    /// Избранное сетевого трека: сначала то, что переключили сами (до ответа ядра), потом список избранного и выдача.
    fn remote_is_favorite(&self, recording_id: i64) -> bool {
        remote_favorite_state(
            self.remote_favorites.get(&recording_id).copied(),
            self.favorites.iter().any(|f| f.recording_id.0 == recording_id),
            self.search_row(RecordingId(recording_id)).is_some_and(|r| r.is_favorite),
        )
    }

    pub fn toggle_favorite_current(&mut self) {
        if let Some(r) = self.active_recording {
            self.toggle_favorite(r.0);
        }
    }

    pub fn toggle_play(&self) {
        let playing = self.playback.as_ref().is_some_and(|p| {
            p.status == PlaybackStatus::Playing || (p.status == PlaybackStatus::PreparingPending && !p.pending_paused)
        });
        self.core.send(if playing { UiCommand::Pause } else { UiCommand::Resume });
    }

    pub fn cycle_repeat(&self) {
        let next = match self.playback.as_ref().map(|p| p.repeat_mode) {
            Some(RepeatMode::Off) | None => RepeatMode::All,
            Some(RepeatMode::All) => RepeatMode::One,
            Some(RepeatMode::One) => RepeatMode::Off,
        };
        self.core.send(UiCommand::SetRepeatMode { mode: next });
    }

    pub fn toggle_shuffle(&self) {
        let on = self.playback.as_ref().is_some_and(|p| p.shuffle);
        self.core.send(UiCommand::SetShuffle { enabled: !on });
    }

    pub fn toggle_mute(&self) {
        let m = self.playback.as_ref().is_some_and(|p| p.muted);
        self.core.send(UiCommand::SetMuted { muted: !m });
    }
}

// ================================================================= вспомогательные функции поиска и загрузок

/// Обновляет флаг `playing` только у строк с прежней или текущей записью (без клонирования остальных).
fn update_track_playing(
    m: &VecModel<TrackRowData>,
    prev: Option<i64>,
    curr: Option<i64>,
    rec_at: impl Fn(usize) -> Option<i64>,
) {
    if prev == curr {
        return;
    }
    for i in 0..m.row_count() {
        let Some(id) = rec_at(i) else { continue };
        let playing = if Some(id) == curr {
            true
        } else if Some(id) == prev {
            false
        } else {
            continue;
        };
        if let Some(mut d) = m.row_data(i)
            && d.playing != playing
        {
            d.playing = playing;
            m.set_row_data(i, d);
        }
    }
}

/// Строка модели очереди без обложки (обложку подставляет загрузчик).
fn queue_row_data(r: &QueueRow, active: Option<QueueEntryId>) -> QueueRowData {
    QueueRowData {
        entry_id: r.entry_id.0 as i32,
        title: r.title.clone().into(),
        artist: artist_label(&r.artist).into(),
        duration: format_duration(r.duration_ms.map(u64::from)).into(),
        cover: Image::default(),
        has_cover: false,
        current: Some(r.entry_id) == active,
        source: r.provider_badge.clone().into(),
        offline: matches!(r.badge, AvailabilityBadge::PinnedOffline | AvailabilityBadge::CachedReady),
    }
}

/// Порог прыжка позиции (мс), выше которого `PlaybackUpdated` считается перемоткой и шлётся в SMTC/Discord.
const MEDIA_SEEK_JUMP_MS: u64 = 2000;

/// Ключ состояния воспроизведения для отсечения лишних `sync_media()` на `PlaybackUpdated`.
#[derive(Clone, Copy, PartialEq, Debug)]
struct MediaSyncKey {
    active_entry_id: Option<QueueEntryId>,
    active_recording_id: Option<RecordingId>,
    status: PlaybackStatus,
    speed: f32,
    duration_ms: Option<u64>,
}

impl MediaSyncKey {
    fn from_playback(p: &PlaybackSnapshot) -> Self {
        Self {
            active_entry_id: p.active_entry_id,
            active_recording_id: p.active_recording_id,
            status: p.status,
            speed: p.speed,
            duration_ms: p.duration_ms,
        }
    }
}

/// Нужна ли синхронизация SMTC/Discord при `PlaybackUpdated`:
/// ключ изменился или позиция прыгнула относительно ожидаемой более чем на 2000 мс.
fn should_sync_media_playback(
    prev: Option<(MediaSyncKey, u64)>,
    elapsed: Duration,
    next: MediaSyncKey,
    next_pos_ms: u64,
) -> bool {
    let Some((prev_key, prev_pos_ms)) = prev else {
        return true;
    };
    if prev_key != next {
        return true;
    }
    let expected = if prev_key.status == PlaybackStatus::Playing {
        let adv = (elapsed.as_millis() as f64 * f64::from(prev_key.speed)).max(0.0) as u64;
        prev_pos_ms.saturating_add(adv)
    } else {
        prev_pos_ms
    };
    next_pos_ms.abs_diff(expected) > MEDIA_SEEK_JUMP_MS
}

/// Меняет ли событие текущий трек, состояние воспроизведения или метаданные/обложку для SMTC/Discord.
/// Для `PlaybackUpdated` проверка вынесена в `should_sync_media_playback`.
fn affects_media(event: &CoreEvent, active_recording: Option<RecordingId>) -> bool {
    match event {
        CoreEvent::Library(LibraryEvent::CoverUpdated { recording_id, .. }) => {
            active_recording == Some(*recording_id)
        }
        _ => matches!(
            event,
            CoreEvent::FullSnapshot { .. }
                | CoreEvent::Devices(_)
                | CoreEvent::Room(_)
                | CoreEvent::QueueDelta { .. }
                | CoreEvent::RecordingPromoted { .. }
                | CoreEvent::Library(LibraryEvent::Tracks { .. })
        ),
    }
}

/// Подпись источника в бейдже и заголовке копий.
fn provider_label(p: &ProviderId) -> String {
    match p {
        ProviderId::LocalLibrary => tr("Локально"),
        ProviderId::OpenSubsonic { .. } => "Navidrome".into(),
        ProviderId::Jamendo => "Jamendo".into(),
        ProviderId::InternetArchive => "Internet Archive".into(),
        ProviderId::Audius => "Audius".into(),
        ProviderId::ExternalAdapter { .. } => service_label(p),
        ProviderId::ImportedPlaylist { .. } => tr("Импорт"),
    }
}

/// Название сервиса адаптера по его id: «YouTube», «SoundCloud», «Deezer», иначе id с заглавной буквы.
fn service_label(p: &ProviderId) -> String {
    let Some((_, service)) = split_adapter_provider(p) else { return tr("Адаптер") };
    match service {
        "youtube" => "YouTube".into(),
        "soundcloud" => "SoundCloud".into(),
        "deezer" => "Deezer".into(),
        "ytmusic" => "YouTube Music".into(),
        other => {
            let mut c = other.chars();
            c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
        }
    }
}

fn push_search_header(items: &mut Vec<SearchItemData>, meta: &mut Vec<SearchMeta>, covers: &mut Vec<Option<CoverKey>>, title: &str) {
    items.push(SearchItemData { kind: 2, title: title.into(), ..Default::default() });
    meta.push(SearchMeta::Header);
    covers.push(None);
}

/// Строка копии записи: провайдер, формат, лицензия, статус и действия по allowed_actions.
fn search_copy_item(c: &CandidateDetails, rec: RecordingId) -> SearchItemData {
    let a = c.allowed_actions;
    SearchItemData {
        kind: 1,
        recording_id: rec.0 as i32,
        candidate_id: c.candidate_id.0 as i32,
        title: c.provider_display_name.clone().into(),
        detail: copy_detail(c).into(),
        license: c.license_label.clone().unwrap_or_default().into(),
        status: copy_status(c).into(),
        can_play: a.can_play_now || a.can_download_and_play || a.can_stream_and_play,
        // копию «только слушать» тоже можно скачать: ядро найдёт ту же запись в другом источнике
        can_download: a.can_download_and_play || a.can_stream_and_play,
        can_pin: a.can_pin_offline || (a.can_stream_and_play && !a.can_unpin_offline),
        can_unpin: a.can_unpin_offline,
        can_open: a.can_open_external_url && c.external_url.is_some(),
        ..Default::default()
    }
}

/// Подпись формата/битрейта для экрана «Сейчас играет» («FLAC · 44,1 кГц», «MP3 · 320 кбит/с»).
fn now_format_label(c: &CandidateDetails) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(codec) = c.codec.as_deref().filter(|s| !s.is_empty()) {
        parts.push(codec.to_uppercase());
    }
    if let Some(kbps) = c.bitrate_kbps.filter(|&b| b > 0) {
        parts.push(trf("{} кбит/с", &[&kbps]));
    }
    if let Some(hz) = c.sample_rate_hz.filter(|&h| h > 0) {
        if hz.is_multiple_of(1000) {
            parts.push(trf("{} кГц", &[&(hz / 1000)]));
        } else {
            let khz = format!("{:.1}", f64::from(hz) / 1000.0).replace('.', ",");
            parts.push(trf("{} кГц", &[&khz]));
        }
    }
    parts.join(" · ")
}

fn copy_detail(c: &CandidateDetails) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(codec) = &c.codec {
        parts.push(codec.to_uppercase());
    }
    if let Some(kbps) = c.bitrate_kbps {
        parts.push(trf("{} кбит/с", &[&kbps]));
    }
    if let Some(hz) = c.sample_rate_hz {
        parts.push(trf("{} кГц", &[&format!("{:.1}", f64::from(hz) / 1000.0)]));
    }
    parts.join(" · ")
}

fn copy_status(c: &CandidateDetails) -> String {
    match &c.local_copy {
        LocalCopyState::LocalLibrary { .. } => tr("Локально"),
        LocalCopyState::PinnedOffline { .. } => tr("Офлайн"),
        LocalCopyState::CachedEphemeral { .. } => tr("В кеше"),
        LocalCopyState::TransferActive { phase, received_bytes, total_bytes, .. } => {
            transfer_phase_label(*phase, *received_bytes, *total_bytes)
        }
        LocalCopyState::CorruptedOrMissing => tr("Файл недоступен"),
        LocalCopyState::NotCached => match &c.source_availability {
            SourceAvailability::LocalDirect => tr("Локально"),
            SourceAvailability::Downloadable { .. } => tr("Можно скачать"),
            SourceAvailability::StreamOnly { .. } => tr("Только слушать"),
            SourceAvailability::Unavailable { reason, .. } => {
                let text = reason_label(*reason);
                if text.is_empty() { tr("Недоступно") } else { text }
            }
        },
    }
}

/// Фаза загрузки для подписи: «В очереди», «Загрузка 40%», «Проверяем файл», «Готово», «Ошибка».
fn transfer_phase_label(phase: TransferPhase, received: u64, total: Option<u64>) -> String {
    match phase {
        TransferPhase::Queued => tr("В очереди"),
        TransferPhase::Downloading => match total {
            Some(t) if t > 0 => trf("Загрузка {}%", &[&(received.saturating_mul(100) / t).min(100)]),
            _ => trf("Загрузка {} МБ", &[&(received / 1_048_576)]),
        },
        TransferPhase::Verifying => tr("Проверяем файл"),
        TransferPhase::Ready => tr("Готово"),
        TransferPhase::Cancelled => tr("Отменено"),
        TransferPhase::Failed => tr("Ошибка"),
    }
}

/// Причина для пользователя (пустая строка — причины нет).
fn reason_label(reason: ReasonCode) -> String {
    match reason {
        ReasonCode::Ok => String::new(),
        ReasonCode::MetadataOnlyNoAudio => tr("Нет аудиофайла"),
        ReasonCode::MissingLocalFile => tr("Файл не найден"),
        ReasonCode::OfflineModeNoNetwork => tr("Нет сети"),
        ReasonCode::AuthRequired => tr("Нужен вход на сервер"),
        ReasonCode::SourceForbidsDownload => tr("Источник запрещает скачивание"),
        ReasonCode::DrmProtected => tr("Защищено DRM"),
        ReasonCode::GeoBlocked => tr("Недоступно в вашем регионе"),
        ReasonCode::AdapterDisabled => tr("Адаптер выключен"),
        ReasonCode::AdapterCrashed => tr("Адаптер недоступен"),
        ReasonCode::CacheLimitExceeded => tr("Нет места в кеше"),
        ReasonCode::LocalStorageError => tr("Ошибка записи файла в кеш"),
        ReasonCode::NetworkTimeout => tr("Таймаут сети"),
        ReasonCode::NetworkError => tr("Ошибка сети"),
        ReasonCode::CorruptedAudio => tr("Файл повреждён"),
        ReasonCode::UnsupportedFormat => tr("Формат не поддерживается"),
    }
}

/// Статус источника для настроек: (текст, вид 0–4).
fn source_status_text(s: &SourceState) -> (String, i32) {
    match &s.status {
        SourceStatus::NotConfigured => (tr("Не настроен"), 0),
        SourceStatus::Disabled => (tr("Выключен"), 1),
        SourceStatus::Ok if s.enabled => (tr("Работает"), 2),
        SourceStatus::Ok => (tr("Выключен"), 1),
        SourceStatus::Testing => (tr("Проверка…"), 3),
        SourceStatus::Error(e) => (trf("Ошибка: {}", &[&e]), 4),
    }
}

/// Байты → МБ для полей настроек (i32 в Slint).
fn to_mb(bytes: u64) -> i32 {
    (bytes / 1_048_576).min(i32::MAX as u64) as i32
}

fn set_cache(ui: &AppWindow, ephemeral_bytes: u64, pinned_bytes: u64, limit_bytes: u64) {
    ui.set_cache_used_mb(to_mb(ephemeral_bytes));
    ui.set_cache_pinned_mb(to_mb(pinned_bytes));
    ui.set_cache_limit_mb(to_mb(limit_bytes));
}

/// Открыть ссылку в браузере. Только http(s); без ошибок в интерфейсе (адрес в лог не пишем).
pub fn open_external(url: &str) {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        log::warn!("ссылка не открыта: допустимы только http(s)");
        return;
    }
    if let Err(e) = webbrowser::open(url) {
        log::warn!("не удалось открыть браузер: {e}");
    }
}

/// Индекс темы в `AppWindow.theme-mode`: 0 как в системе, 1 светлая, 2 тёмная.
fn theme_from_index(index: i32) -> ThemeMode {
    match index {
        1 => ThemeMode::Light,
        2 => ThemeMode::Dark,
        _ => ThemeMode::System,
    }
}

fn theme_to_index(theme: ThemeMode) -> i32 {
    match theme {
        ThemeMode::System => 0,
        ThemeMode::Light => 1,
        ThemeMode::Dark => 2,
    }
}

/// Индекс режима в `AppWindow.replay-gain-mode`: 0 выкл, 1 по треку, 2 по альбому.
fn replay_gain_from_index(index: i32) -> ReplayGainMode {
    match index {
        0 => ReplayGainMode::Off,
        2 => ReplayGainMode::Album,
        _ => ReplayGainMode::Track,
    }
}

fn replay_gain_to_index(mode: ReplayGainMode) -> i32 {
    match mode {
        ReplayGainMode::Off => 0,
        ReplayGainMode::Track => 1,
        ReplayGainMode::Album => 2,
    }
}

/// Подпись преампа: «+3 дБ», «−6,5 дБ», «0 дБ». Шаг 0,5 дБ.
pub fn format_preamp_db(db: f32) -> String {
    let rounded = (db * 2.0).round() / 2.0;
    let sign = if rounded > 0.0 {
        "+"
    } else if rounded < 0.0 {
        "−"
    } else {
        ""
    };
    trf("{}{} дБ", &[&sign, &rounded.abs()]).replace('.', ",")
}

fn is_dark(ui: &AppWindow) -> bool {
    match ui.get_theme_mode() {
        1 => false,
        2 => true,
        _ => {
            use slint::winit_030::{WinitWindowAccessor, winit::window::Theme};
            ui.window().with_winit_window(|w| w.theme()).flatten() == Some(Theme::Dark)
        }
    }
}

fn mix(a: u32, b: u32, k: f32) -> Color {
    let ch = |s: u32| -> u8 {
        let x = ((a >> s) & 0xFF) as f32;
        let y = ((b >> s) & 0xFF) as f32;
        (x * (1.0 - k) + y * k).round() as u8
    };
    Color::from_rgb_u8(ch(16), ch(8), ch(0))
}

/// Название месяца в родительном падеже («декабря»), индекс 0 — январь.
fn month_genitive(m0: usize) -> String {
    match m0 {
        0 => tr("января"),
        1 => tr("февраля"),
        2 => tr("марта"),
        3 => tr("апреля"),
        4 => tr("мая"),
        5 => tr("июня"),
        6 => tr("июля"),
        7 => tr("августа"),
        8 => tr("сентября"),
        9 => tr("октября"),
        10 => tr("ноября"),
        _ => tr("декабря"),
    }
}

/// Подпись времени прослушивания: «сегодня 14:05», «вчера 21:40», «3 дек 18:12»; для прошлых лет — с годом.
/// Заголовок дня истории: «Сегодня», «Вчера», «3 декабря», «3 декабря 2025».
pub fn history_day(played_at_ms: i64, now: DateTime<Local>) -> String {
    let Some(utc) = DateTime::from_timestamp_millis(played_at_ms) else { return String::new() };
    let day = utc.with_timezone(&Local).date_naive();
    let today = now.date_naive();
    if day == today {
        tr("Сегодня")
    } else if Some(day) == today.pred_opt() {
        tr("Вчера")
    } else if day.year() == today.year() {
        format!("{} {}", day.day(), month_genitive(day.month0() as usize))
    } else {
        format!("{} {} {}", day.day(), month_genitive(day.month0() as usize), day.year())
    }
}

/// Колонка «Когда»: время; у недослушанного — сколько прослушано из длительности.
pub fn history_when(h: &HistoryEntry, _now: DateTime<Local>) -> String {
    let Some(utc) = DateTime::from_timestamp_millis(h.played_at_ms) else { return String::new() };
    let time = utc.with_timezone(&Local).format("%H:%M").to_string();
    let mut out = match h.track.duration_ms {
        Some(d) if !h.completed && h.listened_ms > 0 && h.listened_ms < u64::from(d) => {
            trf("{} · {} из {}", &[&time, &format_duration(Some(h.listened_ms)), &format_duration(Some(u64::from(d)))])
        }
        _ => time,
    };
    // сетевая запись: откуда играла («YouTube Music», «Jamendo»…)
    if let Some(src) = h.track.source.as_deref().filter(|s| !s.is_empty()) {
        out.push_str(" · ");
        out.push_str(src);
    }
    out
}

pub fn format_duration(ms: Option<u64>) -> String {
    match ms {
        None => "—".into(),
        Some(ms) => {
            let s = ms / 1000;
            if s >= 3600 {
                format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
            } else {
                format!("{}:{:02}", s / 60, s % 60)
            }
        }
    }
}

fn tracks_word(n: usize) -> String {
    trn(n as i64, "{n} трек", "{n} трека", "{n} треков")
}

fn albums_word(n: usize) -> String {
    trn(n as i64, "{n} альбом", "{n} альбома", "{n} альбомов")
}

/// Строка экрана «Исполнители»: исполнитель фонотеки или только из сетевой истории (`heard`).
#[derive(Clone, Debug, PartialEq)]
pub struct ScreenArtist {
pub row: ArtistRow,
pub heard: bool,
}

fn artist_key(name: &str) -> String {
name.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// Список экрана «Исполнители»: строки фонотеки (как есть) и исполнители из истории, которых в фонотеке
/// нет. Правила те же, что у ряда «Исполнители» на главной: имя без регистра и лишних пробелов,
/// хвост «feat.» отбрасывается, «Неизвестный исполнитель» пропускается, повторы убираются.
/// Сетевые исполнители получают нулевые счётчики и пометку «Из сети».
pub fn screen_artists<'a>(
library: &[ArtistRow],
heard: impl IntoIterator<Item = (&'a str, Option<CoverKey>)>,
) -> Vec<ScreenArtist> {
const UNKNOWN: &str = "Неизвестный исполнитель";
let unknown = artist_key(UNKNOWN);
let mut known: HashSet<String> = library.iter().map(|a| artist_key(&a.name)).collect();
let mut out: Vec<ScreenArtist> = library.iter().cloned().map(|row| ScreenArtist { row, heard: false }).collect();
for (full, cover) in heard {
    let full = full.trim();
    let name = home::primary_artist(full);
    let key = artist_key(name);
    if key.is_empty() || key == unknown || known.contains(&artist_key(full)) || known.contains(&key) {
        continue;
    }
    known.insert(key);
    out.push(ScreenArtist {
        row: ArtistRow {
            name: name.split_whitespace().collect::<Vec<_>>().join(" "),
            track_count: 0,
            album_count: 0,
            cover_key: cover,
        },
        heard: true,
    });
}
// Порядок как в фонотеке: «Неизвестный» последним, остальные по названию без учёта регистра.
out.sort_by_cached_key(|a| (a.row.name == UNKNOWN, a.row.name.to_lowercase(), a.row.name.clone()));
out
}

/// Подпись счётчиков исполнителя: «2 альбома · 14 треков».
pub fn artist_counts(albums: usize, tracks: usize) -> String {
    format!("{} · {}", albums_word(albums), tracks_word(tracks))
}

/// Альбом без названия (пустой тег) показывается как «Без альбома».
fn album_title_or_placeholder(title: &str) -> String {
    if title.is_empty() { tr("Без альбома") } else { title.to_string() }
}

/// Подложка: доминантный цвет обложки, смешанный с фоном (k = 0,80 светлая, 0,70 тёмная).
fn band_color(rgb: Option<u32>, dark: bool) -> Color {
    let canvas: u32 = if dark { 0x1D1D1F } else { 0xF5F5F7 };
    let k = if dark { 0.70 } else { 0.80 };
    mix(rgb.unwrap_or(0xB5523B), canvas, k)
}

fn pseudo_random(n: usize) -> usize {
    if n == 0 {
        return 0;
    }
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    t as usize % n
}

/// Обложка шапки альбома и размытый фон шапки из неё.
pub(crate) fn set_album_header(ui: &AppWindow, img: Image, has: bool) {
    // номер запроса: ответ для уже сменившегося альбома отбрасывается
    static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let generation = GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    let Some(pixels) = has.then(|| img.to_rgba8()).flatten() else {
        ui.set_album_has_backdrop(false);
        ui.set_album_backdrop(Image::default());
        ui.set_album_cover(img);
        ui.set_album_has_cover(has);
        return;
    };
    ui.set_album_has_backdrop(false);
    ui.set_album_cover(img);
    ui.set_album_has_cover(true);
    let weak = ui.as_weak();
    let _ = std::thread::Builder::new().name("album-header".into()).spawn(move || {
        let img = Image::from_rgba8(pixels);
        let backdrop = crate::backdrop::blurred(&img).and_then(|b| b.to_rgb8());
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if GENERATION.load(std::sync::atomic::Ordering::Relaxed) != generation {
                return;
            }
            ui.set_album_has_backdrop(backdrop.is_some());
            ui.set_album_backdrop(backdrop.map(Image::from_rgb8).unwrap_or_default());
        });
    });
}

/// Обложка шапки исполнителя и размытый фон шапки из неё.
pub(crate) fn set_artist_header(ui: &AppWindow, img: Image, has: bool) {
    // номер запроса: ответ для уже сменившегося исполнителя отбрасывается
    static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let generation = GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    let Some(pixels) = has.then(|| img.to_rgba8()).flatten() else {
        ui.set_artist_has_backdrop(false);
        ui.set_artist_backdrop(Image::default());
        ui.set_artist_cover(img);
        ui.set_artist_has_cover(has);
        return;
    };
    ui.set_artist_has_backdrop(false);
    ui.set_artist_has_cover(false);
    let weak = ui.as_weak();
    let _ = std::thread::Builder::new().name("artist-header".into()).spawn(move || {
        let img = Image::from_rgba8(pixels);
        let backdrop = crate::backdrop::blurred(&img).and_then(|b| b.to_rgb8());
        let Some(cover) = crate::artwork::rounded(&img, 0.5).to_rgba8() else { return };
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if GENERATION.load(std::sync::atomic::Ordering::Relaxed) != generation {
                return;
            }
            ui.set_artist_has_backdrop(backdrop.is_some());
            ui.set_artist_backdrop(backdrop.map(Image::from_rgb8).unwrap_or_default());
            // круглый аватар: углы прозрачные в самих пикселях (шапка — полупрозрачное стекло, маска цветом видна)
            ui.set_artist_cover(Image::from_rgba8(cover));
            ui.set_artist_has_cover(true);
        });
    });
}

/// Фон центра и панелей: размытая обложка с вшитой вуалью текущей плотности и цвета (`Ambient`).
/// Вызывается при смене обложки и при смене вуали (тема, ползунки «Размытия»).
pub(crate) fn bake_ambient(ui: &AppWindow) {
    let ambient = ui.global::<crate::Ambient>();
    let baked = ui
        .get_now_has_backdrop()
        .then(|| crate::backdrop::veiled(&ui.get_now_backdrop(), ambient.get_veil_color(), ambient.get_veil()))
        .flatten();
    ui.set_ambient_backdrop(baked.unwrap_or_default());
}

/// Состояние сердечка сетевого трека: переключение до ответа ядра важнее списка и строки выдачи.
fn remote_favorite_state(pending: Option<bool>, in_favorites: bool, in_search: bool) -> bool {
    pending.unwrap_or(in_favorites || in_search)
}

/// Большая обложка «Сейчас играет» и размытый фон из неё.
fn set_now_big(ui: &AppWindow, img: Image, has: bool) {
    // номер запроса: ответ для уже сменившегося трека отбрасывается
    static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let generation = GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    let Some(pixels) = has.then(|| img.to_rgba8()).flatten() else {
        ui.set_now_has_backdrop(false);
        ui.set_now_backdrop(Image::default());
        bake_ambient(ui);
        ui.set_now_cover_big(img);
        ui.set_now_big_has_cover(has);
        return;
    };
    // Размытие и скругление — в фоне: в потоке окна они давали пропуск кадров как раз на смене трека.
    let weak = ui.as_weak();
    let _ = std::thread::Builder::new().name("now-cover".into()).spawn(move || {
        let img = Image::from_rgba8(pixels);
        let backdrop = crate::backdrop::blurred(&img).and_then(|b| b.to_rgb8());
        let Some(cover) = crate::artwork::rounded(&img, NOW_BIG_ROUND).to_rgba8() else { return };
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if GENERATION.load(std::sync::atomic::Ordering::Relaxed) != generation {
                return;
            }
            ui.set_now_has_backdrop(backdrop.is_some());
            ui.set_now_backdrop(backdrop.map(Image::from_rgb8).unwrap_or_default());
            bake_ambient(&ui);
            ui.set_now_cover_big(Image::from_rgba8(cover));
            ui.set_now_big_has_cover(true);
        });
    });
}

/// Сливает порцию изменившихся загрузок с известными: запись с тем же id заменяется, новая
/// добавляется, готовые и отменённые уходят (ошибки остаются в списке с причиной).
fn merge_transfers(mut known: Vec<TransferProgressItem>, changed: &[TransferProgressItem]) -> Vec<TransferProgressItem> {
    for t in changed {
        match known.iter_mut().find(|k| k.transfer_id == t.transfer_id) {
            Some(k) => *k = t.clone(),
            None => known.push(t.clone()),
        }
    }
    known.retain(|t| !matches!(t.phase, TransferPhase::Ready | TransferPhase::Cancelled));
    known
}

#[cfg(test)]
mod tests {

    #[test]
    fn media_sync_skips_steady_playback_and_triggers_on_change_or_seek() {
        let key = MediaSyncKey {
            active_entry_id: Some(QueueEntryId(1)),
            active_recording_id: Some(RecordingId(10)),
            status: PlaybackStatus::Playing,
            speed: 1.0,
            duration_ms: Some(180_000),
        };
        // первая синхронизация всегда нужна
        assert!(should_sync_media_playback(None, Duration::ZERO, key, 0));
        // обычное воспроизведение (небольшое отклонение от ожидаемой позиции)
        assert!(!should_sync_media_playback(Some((key, 10_000)), Duration::from_millis(250), key, 10_260));
        // учёт скорости воспроизведения
        let fast = MediaSyncKey { speed: 1.5, ..key };
        assert!(!should_sync_media_playback(Some((fast, 10_000)), Duration::from_secs(1), fast, 11_500));
        // перемотка вперёд и назад (> 2000 мс)
        assert!(should_sync_media_playback(Some((key, 10_000)), Duration::from_millis(250), key, 13_000));
        assert!(should_sync_media_playback(Some((key, 10_000)), Duration::from_millis(250), key, 7_000));
        // смена трека / записи / статуса / скорости / длительности
        assert!(should_sync_media_playback(
            Some((key, 10_000)),
            Duration::from_millis(250),
            MediaSyncKey { active_entry_id: Some(QueueEntryId(2)), ..key },
            10_250
        ));
        assert!(should_sync_media_playback(
            Some((key, 10_000)),
            Duration::from_millis(250),
            MediaSyncKey { active_recording_id: Some(RecordingId(11)), ..key },
            10_250
        ));
        let paused = MediaSyncKey { status: PlaybackStatus::Paused, ..key };
        assert!(should_sync_media_playback(Some((key, 10_000)), Duration::from_millis(250), paused, 10_250));
        assert!(should_sync_media_playback(Some((key, 10_000)), Duration::from_millis(250), fast, 10_250));
        assert!(should_sync_media_playback(
            Some((key, 10_000)),
            Duration::from_millis(250),
            MediaSyncKey { duration_ms: Some(200_000), ..key },
            10_250
        ));
        // на паузе ожидаемая позиция не растёт
        assert!(!should_sync_media_playback(Some((paused, 10_000)), Duration::from_secs(5), paused, 10_000));
        assert!(should_sync_media_playback(Some((paused, 10_000)), Duration::from_secs(5), paused, 12_500));
    }

    #[test]
    fn remote_heart_follows_last_toggle_before_core_answers() {
        // ответа ядра ещё нет: список и выдача говорят «не в избранном», переключили на «да»
        assert!(remote_favorite_state(Some(true), false, false));
        // двойной щелчок: второе нажатие читает отложенное «да» и отменяет его, а не повторяет
        assert!(!remote_favorite_state(Some(false), true, true));
        // без переключения решают список и выдача
        assert!(remote_favorite_state(None, true, false));
        assert!(remote_favorite_state(None, false, true));
        assert!(!remote_favorite_state(None, false, false));
    }

    fn transfer(id: u64, phase: TransferPhase) -> TransferProgressItem {
        TransferProgressItem {
            transfer_id: TransferId(id),
            candidate_id: CandidateId(id as i64),
            recording_id: RecordingId(id as i64),
            phase,
            received_bytes: 0,
            total_bytes: None,
            reason_code: ReasonCode::Ok,
            next_action: NextAction::None,
        }
    }

    #[test]
    fn transfer_batches_are_merged_not_replaced() {
        // две загрузки идут; следующая порция — только про первую (готова): вторая всё ещё качается
        let known = merge_transfers(Vec::new(), &[transfer(1, TransferPhase::Downloading), transfer(2, TransferPhase::Queued)]);
        let known = merge_transfers(known, &[transfer(1, TransferPhase::Ready)]);
        let ids: Vec<u64> = known.iter().map(|t| t.transfer_id.0).collect();
        assert_eq!(ids, [2]);
        // вторая доехала — активных не осталось, ложной «загрузки» нет
        let known = merge_transfers(known, &[transfer(2, TransferPhase::Ready)]);
        assert!(known.is_empty());
        // ошибка остаётся в списке (с причиной), но не считается активной
        let known = merge_transfers(known, &[transfer(3, TransferPhase::Failed)]);
        assert_eq!(known.len(), 1);
    }

    use super::*;
    use chrono::TimeZone;

    #[test]
    fn screen_artists_adds_network_artists_without_duplicates() {
        let lib = |name: &str, tracks: u32| ArtistRow { name: name.into(), track_count: tracks, album_count: 1, cover_key: None };
        let library = [lib("Alpha", 3), lib("Неизвестный исполнитель", 1)];
        let heard = [
            ("alpha", None),
            ("Net  Band, Guest", Some(CoverKey("k".into()))),
            ("net band", None),
            ("Radiohead feat. X", None),
            ("   ", None),
            ("Неизвестный исполнитель", None),
        ];
        let out = screen_artists(&library, heard.into_iter().map(|(n, c)| (n, c)));
        let names: Vec<(&str, bool)> = out.iter().map(|s| (s.row.name.as_str(), s.heard)).collect();
        assert_eq!(
            names,
            [("Alpha", false), ("Net Band", true), ("Radiohead", true), ("Неизвестный исполнитель", false)]
        );
        let net = &out[1];
        assert_eq!((net.row.track_count, net.row.album_count), (0, 0));
        assert_eq!(net.row.cover_key, Some(CoverKey("k".into())));
        assert_eq!(out[0].row.track_count, 3, "строка фонотеки не меняется");
    }

    #[test]
    fn durations_and_plurals() {
        assert_eq!(format_duration(Some(222_000)), "3:42");
        assert_eq!(format_duration(Some(3_725_000)), "1:02:05");
        assert_eq!(tracks_word(1), "1 трек");
        assert_eq!(tracks_word(3), "3 трека");
        assert_eq!(tracks_word(11), "11 треков");
    }

    #[test]
    fn played_at_labels() {
        let now = Local.with_ymd_and_hms(2026, 12, 6, 15, 0, 0).unwrap();
        let at = |y, mo, d, h, mi| Local.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap().timestamp_millis();
        assert_eq!(history_day(at(2026, 12, 6, 14, 5), now), "Сегодня");
        assert_eq!(history_day(at(2026, 12, 5, 21, 40), now), "Вчера");
        assert_eq!(history_day(at(2026, 12, 3, 18, 12), now), "3 декабря");
        assert_eq!(history_day(at(2025, 1, 9, 8, 0), now), "9 января 2025");
    }

    #[test]
    fn preamp_labels_and_setting_indices() {
        assert_eq!(format_preamp_db(3.0), "+3 дБ");
        assert_eq!(format_preamp_db(-6.5), "−6,5 дБ");
        assert_eq!(format_preamp_db(0.0), "0 дБ");
        assert_eq!(format_preamp_db(-0.2), "0 дБ");
        assert_eq!(format_preamp_db(12.0), "+12 дБ");
        assert_eq!(replay_gain_from_index(replay_gain_to_index(ReplayGainMode::Album)), ReplayGainMode::Album);
        assert_eq!(replay_gain_from_index(9), ReplayGainMode::Track);
        assert_eq!(theme_from_index(theme_to_index(ThemeMode::Dark)), ThemeMode::Dark);
        assert_eq!(theme_from_index(7), ThemeMode::System);
        assert_eq!(tracks_word(22), "22 трека");
    }

    #[test]
    fn album_plurals_and_artist_counts() {
        assert_eq!(albums_word(1), "1 альбом");
        assert_eq!(albums_word(2), "2 альбома");
        assert_eq!(albums_word(5), "5 альбомов");
        assert_eq!(albums_word(11), "11 альбомов");
        assert_eq!(albums_word(12), "12 альбомов");
        assert_eq!(albums_word(14), "14 альбомов");
        assert_eq!(albums_word(21), "21 альбом");
        assert_eq!(albums_word(22), "22 альбома");
        assert_eq!(albums_word(25), "25 альбомов");
        assert_eq!(albums_word(101), "101 альбом");
        assert_eq!(albums_word(111), "111 альбомов");
        assert_eq!(albums_word(0), "0 альбомов");
        assert_eq!(artist_counts(2, 14), "2 альбома · 14 треков");
        assert_eq!(artist_counts(1, 1), "1 альбом · 1 трек");
        assert_eq!(album_title_or_placeholder(""), "Без альбома");
        assert_eq!(album_title_or_placeholder("Kind of Blue"), "Kind of Blue");
    }
}

/// Имя исполнителя для показа: заглушка «Неизвестный исполнитель» хранится в базе по-русски
/// (по ней группируют), переводим её только на экране.
pub(crate) fn artist_label(name: &str) -> String {
    if name == "Неизвестный исполнитель" { tr("Неизвестный исполнитель") } else { name.to_string() }
}
