//! ZeroDB — точка входа: окно Slint, аудиодвижок, ядро и презентер.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod artwork;
mod atomic_file;
mod backdrop;
mod discord;
mod frame_rate;
#[cfg(windows)]
mod background;
mod hotkeys;
mod lyrics;
mod lyrics_blur;
mod media_controls;
mod memory;
mod presenter;
mod renderer;
mod select_motion;
mod i18n;
mod live_glass;
mod shell;
#[cfg(windows)]
mod taskbar;
#[cfg(windows)]
mod tray;
mod updater;
mod window_chrome;

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use audio::{AudioEngine, AudioEvent, AudioState, EngineConfig, PauseReason};
use core_model::i18n::{tr, trf};
use core_model::*;
use phono_core::{CoreConfig, PlayerEvent, PlayerPort};
use providers::covers::CoverStore;
use slint::ComponentHandle;
use slint::winit_030::winit::keyboard::ModifiersState;
use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};

use presenter::Presenter;

slint::include_modules!();

/// Пауза в наборе, после которой запускается поиск.
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(300);
/// Размер окна мини-плеера, логические пиксели.
const MINI_SIZE: (f32, f32) = (360.0, 160.0);

thread_local! {
    static PRESENTER: RefCell<Option<Presenter>> = const { RefCell::new(None) };
}

/// Выполнить действие с презентером в UI-потоке. Если он уже занят (повторный вход из
/// колбэка Slint), действие откладывается на следующий оборот цикла событий.
/// Ответ для чистого колбэка Slint: `false`, если презентер занят (как в `rating_of`).
fn pin_query(f: impl FnOnce(&Presenter) -> bool) -> bool {
    PRESENTER.with(|cell| cell.try_borrow().ok().and_then(|p| (*p).as_ref().map(f))).unwrap_or(false)
}

fn with_presenter(f: impl FnOnce(&mut Presenter) + 'static) {
    PRESENTER.with(|cell| match cell.try_borrow_mut() {
        Ok(mut p) => {
            if let Some(p) = p.as_mut() {
                f(p);
            }
        }
        Err(_) => slint::Timer::single_shot(Duration::ZERO, move || with_presenter(f)),
    });
}

/// Адаптер аудиодвижка к порту плеера ядра.
struct EnginePort(Arc<AudioEngine>);

impl PlayerPort for EnginePort {
    fn open(&mut self, path: &Path) -> anyhow::Result<u64> {
        self.0.open(path).map(|info| info.seq)
    }
    fn play(&mut self) -> anyhow::Result<()> {
        self.0.play()
    }
    fn pause(&mut self) -> anyhow::Result<()> {
        self.0.pause()
    }
    fn stop(&mut self) -> anyhow::Result<()> {
        self.0.stop()
    }
    fn seek(&mut self, position_ms: u64) -> anyhow::Result<()> {
        self.0.seek(position_ms)
    }
    fn set_volume(&mut self, volume: f32) {
        self.0.set_volume(volume)
    }
    fn set_muted(&mut self, muted: bool) {
        self.0.set_muted(muted)
    }
    fn set_track_gain(&mut self, gain: f32) {
        self.0.set_track_gain(gain)
    }
    fn set_equalizer(&mut self, eq: &Equalizer) {
        self.0.set_equalizer(audio::EqSettings { enabled: eq.enabled, preamp_db: eq.preamp_db, bands_db: eq.bands_db })
    }
    fn preload(&mut self, path: &Path, gain: f32, crossfade_ms: u32) -> anyhow::Result<u64> {
        self.0.preload(path, gain, crossfade_ms)
    }
    fn set_speed(&mut self, speed: f32) {
        self.0.set_speed(speed)
    }
    fn output_devices(&mut self) -> anyhow::Result<Vec<String>> {
        self.0.output_devices()
    }
    fn set_output_device(&mut self, name: Option<String>) -> anyhow::Result<()> {
        self.0.set_output_device(name)
    }
    fn supports_live(&self) -> bool {
        true
    }
    fn open_live(&mut self, path: &Path, feed: Arc<core_model::live::LiveFile>) -> anyhow::Result<u64> {
        self.0.open_live(path, feed).map(|info| info.seq)
    }
    fn clear_preload(&mut self) -> anyhow::Result<()> {
        self.0.clear_preload()
    }
}

fn data_dir() -> PathBuf {
    // Переопределение для замеров на синтетической библиотеке (не трогает реальные данные).
    if let Some(dir) = std::env::var_os("PHONOTHEQUE_DATA_DIR") {
        return PathBuf::from(dir);
    }
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Phonotheque")
}

/// Журнал: в отладочной сборке — в консоль; в установленной (без консоли) — в файл
/// `zerodb.log` в папке данных, заново при каждом запуске. Кроме предупреждений пишет
/// подключение к Discord и проверку обновлений — чтобы было видно, почему что-то не сработало.
fn init_log(dir: &Path) {
    let mut b = env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn,phonotheque::discord=info,phonotheque::presenter::services=info"),
    );
    if !cfg!(debug_assertions) {
        let _ = std::fs::create_dir_all(dir);
        if let Ok(file) = std::fs::File::create(dir.join("zerodb.log")) {
            b.target(env_logger::Target::Pipe(Box::new(file)));
        }
    }
    b.init();
}

fn main() -> anyhow::Result<()> {
    let dir = data_dir();
    let instance_key = instance_key(&dir);
    // Файлы и папки из командной строки (Проводник → «Открыть с помощью ZeroDB»).
    // Ключ `--size=1536x864` (размер окна, для ярлыка) идёт вместе с ними: его поймёт и уже работающая копия.
    let args: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| window_chrome::size_arg(a).is_some() || presenter::room::is_room_link(a) || Path::new(a).exists())
        .collect();
    // Уже работает (например, свёрнута в трей) — показываем её окно (и отдаём ей файлы) вместо второй копии.
    #[cfg(windows)]
    if tray::signal_running_instance(&instance_key, &args) {
        return Ok(());
    }
    let (open_args, window_size) = window_chrome::split_size(args);
    // после проверки: вторая копия не должна обнулять журнал работающей
    init_log(&dir);
    // процессор или видеокарта (render.txt); незавершённый прошлый запуск на видеокарте — откат
    let render = renderer::startup(&dir);
    let gpu = render.renderer == renderer::Renderer::Gpu;
    let selected = slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name(render.renderer.slint_name().into())
        .with_winit_window_attributes_hook(|attrs| {
            // Плеер у значка в трее — окно со скрытым владельцем: без кнопки на панели задач.
            // Заголовок окна в этот момент ещё не задан, поэтому окно узнаём по владельцу,
            // который ставится перед его созданием.
            #[cfg(windows)]
            if let Some(owner) = background::take_tray_window_owner() {
                use slint::winit_030::winit::platform::windows::WindowAttributesExtWindows;
                return attrs.with_owner_window(owner).with_skip_taskbar(true);
            }
            attrs
        })
        .select();
    if let Err(e) = selected {
        if gpu {
            render.gpu_failed(&e);
            renderer::restart_if_requested();
            return Ok(());
        }
        return Err(e.into());
    }

    // Язык нужен до запуска ядра (его сообщения тоже переводятся) и до первых надписей.
    let language_file = dir.join("language.txt");
    let language_setting = std::fs::read_to_string(&language_file).unwrap_or_default().trim().to_string();
    core_model::i18n::set_current(i18n::language_from_setting(&language_setting));

    let covers_dir = dir.join("cache").join("covers");
    let ui = match AppWindow::new() {
        Ok(ui) => ui,
        Err(e) if gpu => {
            render.gpu_failed(&e);
            renderer::restart_if_requested();
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    render.install(&ui);
    live_glass::install(&ui, render.renderer);
    // первый кадр снимает метку незавершённого запуска; дальше — замер плавности, если включён в журнале
    let render_first = render.clone();
    frame_rate::observe(move || render_first.frame_drawn());
    i18n::set_language(i18n::language_from_setting(&language_setting));
    ui.set_language_index(match language_setting.as_str() {
        "ru" => 1,
        "en" => 2,
        _ => 0,
    });
    window_chrome::install(&ui);
    // предел частоты кадров анимаций (fps.txt)
    let monitor_rate = frame_rate::install(&ui, dir.join("fps.txt"));
    // частота основного монитора — после создания окна; дальше — при каждом получении фокуса
    let rate_at_start = std::rc::Rc::clone(&monitor_rate);
    slint::Timer::single_shot(Duration::from_millis(200), move || rate_at_start.update());
    let ui_weak_lang = ui.as_weak();
    ui.on_language_changed(move |index| {
        let value = match index {
            1 => "ru",
            2 => "en",
            _ => "auto",
        };
        if let Err(e) = crate::atomic_file::write(&language_file, value) {
            log::warn!("язык не сохранён: {e}");
        }
        i18n::set_language(i18n::language_from_setting(value));
        // Надписи, которые сейчас не перерисовываются, иначе остались бы на старом языке
        // до первой перерисовки их области; строки из Rust собираются заново презентером.
        force_full_repaint(&ui_weak_lang);
        with_presenter(|p| p.language_changed());
    });
    ui.set_cache_path(dir.join("cache").join("audio").to_string_lossy().into_owned().into());

    // ---------- аудио
    let engine = Arc::new(AudioEngine::new(EngineConfig::default())?);
    let audio_events = engine.take_events().expect("first take_events");

    // ---------- ядро
    let config = CoreConfig { db_path: dir.join("library.db"), covers_dir: covers_dir.clone() };
    let sink = Box::new(|e: CoreEvent| {
        let _ = slint::invoke_from_event_loop(move || with_presenter(move |p| p.apply(e)));
    });
    let (core, core_thread) = phono_core::spawn(config, Box::new(EnginePort(engine.clone())), sink)?;

    let player_sink = core.player_sink();
    std::thread::Builder::new().name("audio-events".into()).spawn(move || {
        for e in audio_events {
            let mapped = match e {
                AudioEvent::StateChanged { seq, state: AudioState::Playing, position_ms, duration_ms } => {
                    Some(PlayerEvent::Playing { seq, position_ms, duration_ms })
                }
                AudioEvent::StateChanged { seq, state: AudioState::Paused(PauseReason::User), position_ms, .. } => {
                    Some(PlayerEvent::Paused { seq, position_ms, no_device: false })
                }
                AudioEvent::StateChanged { seq, state: AudioState::Paused(PauseReason::NoDevice), position_ms, .. } => {
                    Some(PlayerEvent::Paused { seq, position_ms, no_device: true })
                }
                AudioEvent::Position { seq, position_ms, duration_ms } => {
                    Some(PlayerEvent::Position { seq, position_ms, duration_ms })
                }
                AudioEvent::EndOfTrack { seq } => Some(PlayerEvent::EndOfTrack { seq }),
                AudioEvent::TrackChanged { seq, duration_ms } => Some(PlayerEvent::TrackChanged { seq, duration_ms }),
                AudioEvent::Error { seq, message } => Some(PlayerEvent::Error { seq, message }),
                _ => None,
            };
            if let Some(m) = mapped {
                player_sink(m);
            }
        }
    })?;

    // ---------- презентер
    let deliver: Arc<dyn Fn(artwork::Decoded) + Send + Sync> = Arc::new(|d| {
        let _ = slint::invoke_from_event_loop(move || with_presenter(move |p| p.on_cover_decoded(d)));
    });
    let mut presenter = Presenter::new(&ui, core.clone(), CoverStore::new(&covers_dir)?, artwork::Artwork::new(deliver));
    presenter.load_pins(dir.join("sidebar.json"));
    presenter.load_search_history(dir.join("search_history.json"));
    // размытая обложка на фоне (blur.json, только на этом устройстве)
    presenter.load_blur_zones(dir.join("blur.json"));
    // первоначальная настройка: открывается один раз (флаг в onboarding.json)
    presenter.start_onboarding(dir.join("onboarding.json"));
    PRESENTER.with(|c| *c.borrow_mut() = Some(presenter));
    wire_callbacks(&ui);

    core.send(UiCommand::Library(LibraryCommand::ListTracks { offset: 0, limit: 20_000 }));
    core.send(UiCommand::Library(LibraryCommand::ListFavorites));
    core.send(UiCommand::Library(LibraryCommand::ListHistory { limit: 500 }));
    core.send(UiCommand::Library(LibraryCommand::ListArtists));
    core.send(UiCommand::Playlist(PlaylistCommand::List));
    core.send(UiCommand::Smart(SmartCommand::List));
    // «Главная» стартовая: её `init` срабатывает при создании окна, раньше презентера и
    // обработчиков, и запрос итогов/релизов терялся — запрашиваем явно.
    with_presenter(|p| p.home_opened());
    if !open_args.is_empty() {
        with_presenter(move |p| p.open_external(open_args));
    }
    #[cfg(windows)]
    {
        thread_local!(static UI: RefCell<slint::Weak<AppWindow>> = RefCell::default());
        UI.set(ui.as_weak());
        tray::set_open_handler(|args| {
            let (paths, size) = window_chrome::split_size(args);
            if let Some(size) = size {
                let weak = UI.with_borrow(Clone::clone);
                // следом придёт просьба показать окно (могло быть в трее) — размер ставим показанному
                slint::Timer::single_shot(Duration::from_millis(150), move || {
                    if let Some(ui) = weak.upgrade() {
                        window_chrome::resize(&ui, size);
                    }
                });
            }
            if !paths.is_empty() {
                with_presenter(move |p| p.open_external(paths));
            }
        });
    }

    // ---------- свёрнутое окно: ядро молчит, обложки освобождаются
    let minimized = Cell::new(false);
    let ui_weak = ui.as_weak();
    let core_for_window = core.clone();
    let modifiers = Cell::new(ModifiersState::empty());
    let render_failed = render.clone();
    ui.window().on_winit_window_event(move |window, event| {
        if matches!(event, WindowEvent::Focused(true)) {
            let rate = std::rc::Rc::clone(&monitor_rate);
            slint::Timer::single_shot(Duration::ZERO, move || rate.update());
        }
        // Ctrl+C/V/X/A/Z/… в любой раскладке: в русской Windows присылает «с», «м»… и Slint
        // не узнаёт сочетание. Подменяем букву на латинскую той же клавиши.
        if let WindowEvent::ModifiersChanged(m) = event {
            modifiers.set(m.state());
        }
        if let WindowEvent::KeyboardInput { event: key, .. } = event
            && let Some(text) = hotkeys::latin_shortcut(&key.physical_key, &key.logical_key, modifiers.get())
        {
            let text: slint::SharedString = text.into();
            let _ = window.dispatch_event_with_result(if key.state.is_pressed() {
                slint::platform::WindowEvent::KeyPressed { text }
            } else {
                slint::platform::WindowEvent::KeyReleased { text }
            });
            return EventResult::PreventDefault;
        }
        // Окно вернулось из фона: Windows мог выбросить содержимое окна, а softbuffer
        // сообщает «старый кадр цел», и рендерер рисует только изменения — то есть ничего.
        // Делаем всё окно «грязным», чтобы следующий кадр был полным.
        if let WindowEvent::DroppedFile(path) = event {
            let path = path.to_string_lossy().into_owned();
            with_presenter(move |p| p.file_dropped(path));
            return EventResult::Propagate;
        }
        // (только программная отрисовка: видеокарта рисует каждый кадр целиком)
        if !gpu && matches!(event, WindowEvent::Focused(true) | WindowEvent::Occluded(false)) {
            force_full_repaint(&ui_weak);
        }
        // развёрнуто ли окно (для кнопки в верхней панели «Liquid Glass»)
        if matches!(event, WindowEvent::Resized(_))
            && let Some(ui) = ui_weak.upgrade()
        {
            window_chrome::sync_maximized(&ui);
        }
        if matches!(event, WindowEvent::Resized(_) | WindowEvent::Occluded(_) | WindowEvent::Focused(_)) {
            let now = window.with_winit_window(|w| w.is_minimized()).flatten().unwrap_or(minimized.get());
            if minimized.replace(now) != now {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_window_minimized(now);
                }
                if now {
                    core_for_window.send(UiCommand::SetWindowState { visible: true, minimized: true });
                    with_presenter(|p| p.release_artwork());
                    let weak = ui_weak.clone();
                    memory::trim_later(move || weak.upgrade().is_some_and(|ui| ui.window().is_minimized()));
                } else {
                    if !gpu {
                        force_full_repaint(&ui_weak);
                    }
                    core_for_window.send(UiCommand::RequestFreshSnapshot);
                    with_presenter(|p| p.restore_artwork());
                }
            }
        }
        EventResult::Propagate
    });

    // Значок в трее: крестик прячет окно, музыка играет дальше; «Выйти» — в плеере у значка.
    #[cfg(windows)]
    let background = background::Background::install(&ui, core.clone(), &instance_key);
    #[cfg(not(windows))]
    let background: Option<()> = None;
    let _ = &instance_key;

    // Раз в секунду: обратный отсчёт таймера сна и позиция в системном окне Windows.
    let ticker = slint::Timer::default();
    ticker.start(slint::TimerMode::Repeated, Duration::from_secs(1), || with_presenter(|p| p.second_tick()));

    if let Some((w, h)) = window_size {
        ui.window().set_size(slint::LogicalSize::new(w, h));
    }
    if let Err(e) = ui.show() {
        if !gpu {
            return Err(e.into());
        }
        core.send(UiCommand::Shutdown);
        let _ = core_thread.join();
        render_failed.gpu_failed(&e);
        renderer::restart_if_requested();
        return Ok(());
    }
    attach_media(ui.as_weak(), 40);
    if background.is_some() {
        slint::run_event_loop_until_quit()?;
    } else {
        slint::run_event_loop()?;
    }
    ui.hide()?;
    drop(background);

    // строки, убранные из плейлиста в окне «Отменить», — отправить до остановки ядра
    with_presenter(|p| p.commit_playlist_removal());
    core.send(UiCommand::Shutdown);
    let _ = core_thread.join();
    PRESENTER.with(|c| c.borrow_mut().take());
    if let Ok(mut engine) = Arc::try_unwrap(engine) {
        engine.shutdown();
    }
    // «Обновить»: установщик скачан — запускаем его, когда плеер уже всё сохранил.
    updater::launch_pending();
    // «Перезапустить» после смены отрисовки
    renderer::restart_if_requested();
    Ok(())
}

/// Ключ копии программы: копии с одной папкой данных — одна программа (второй запуск
/// показывает окно первой). FNV-1a, чтобы ключ не зависел от версии компилятора.
fn instance_key(dir: &Path) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in dir.to_string_lossy().to_lowercase().bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// Переключает невидимый слой `repaint-tick` на весь экран — следующий кадр рисуется целиком.
fn force_full_repaint(ui_weak: &slint::Weak<AppWindow>) {
    let ui_weak = ui_weak.clone();
    slint::Timer::single_shot(Duration::ZERO, move || {
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_repaint_tick(!ui.get_repaint_tick());
            ui.window().request_redraw();
        }
    });
}

fn send(cmd: UiCommand) {
    with_presenter(move |p| p.core().send(cmd));
}

fn taskbar_state(ui: &AppWindow) -> taskbar::State {
    taskbar::State { has_track: ui.get_has_track(), playing: ui.get_is_playing(), favorite: ui.get_now_favorite(), can_favorite: ui.get_can_favorite() }
}

/// Обновляет кнопки на миниатюре. Зовёт презентер, а не `changed` в Slint: тот ждёт следующего пробуждения
/// цикла событий, а свёрнутое окно на паузе спит, и значок оставался бы старым.
fn refresh_taskbar(ui: &AppWindow) {
    taskbar::update(taskbar_state(ui));
}

/// Кнопка на миниатюре в панели задач — то же, что эта кнопка в нижней панели.
fn taskbar_click(ui: &AppWindow, button: taskbar::Button) {
    match button {
        taskbar::Button::Favorite => ui.invoke_toggle_favorite_current(),
        taskbar::Button::Previous => ui.invoke_previous(),
        taskbar::Button::PlayPause => ui.invoke_toggle_play(),
        taskbar::Button::Next => ui.invoke_next(),
    }
}

/// Подключает системные медиа-элементы управления и значки окна из ресурсов exe, когда у окна появится HWND
/// (сразу после `show()` нативное окно может быть ещё не создано).
fn attach_media(ui: slint::Weak<AppWindow>, retries_left: u8) {
    let Some(window_ui) = ui.upgrade() else { return };
    if let Some(hwnd) = media_controls::hwnd(window_ui.window()) {
        tray::set_window_icons(hwnd);
        // скруглённые углы и тень у окна без рамки (Windows 11)
        tray::round_corners(hwnd);
        let weak = ui.clone();
        taskbar::attach(hwnd, taskbar_state(&window_ui), move |button| {
            if let Some(ui) = weak.upgrade() {
                taskbar_click(&ui, button);
            }
        });
        with_presenter(move |p| p.attach_media(window_ui.window()));
    } else if retries_left > 0 {
        slint::Timer::single_shot(Duration::from_millis(20), move || attach_media(ui, retries_left - 1));
    } else {
        log::warn!("SMTC недоступен: у окна нет HWND");
    }
}

fn wire_callbacks(ui: &AppWindow) {
    ui.on_play_track(|i| with_presenter(move |p| p.play_track(i as usize)));
    ui.on_play_album_track(|i| with_presenter(move |p| p.play_album_track(i as usize)));
    ui.on_play_search_result(|i| with_presenter(move |p| p.play_search_result(i as usize)));
    ui.on_play_all(|shuffle| with_presenter(move |p| p.play_all(shuffle)));
    ui.on_play_album(|shuffle| with_presenter(move |p| p.play_album(shuffle)));
    // меню альбома (плитка «Альбомы», страница исполнителя): индекс в списке альбомов фонотеки
    ui.on_album_play_at(|i, shuffle| with_presenter(move |p| p.play_album_at(i as usize, shuffle)));
    ui.on_album_queue_at(|i, next| with_presenter(move |p| p.queue_album_at(i as usize, next)));
    ui.on_enqueue_track(|id| {
        send(UiCommand::EnqueueRecording { recording_id: RecordingId(id as i64), candidate_id: None, mode: EnqueueMode::AppendEnd })
    });
    ui.on_play_next_track(|id| {
        send(UiCommand::EnqueueRecording { recording_id: RecordingId(id as i64), candidate_id: None, mode: EnqueueMode::PlayNext })
    });
    ui.on_toggle_favorite(|id| with_presenter(move |p| p.toggle_favorite(id as i64)));
    ui.on_toggle_favorite_current(|| with_presenter(|p| p.toggle_favorite_current()));
    // «Сейчас играет»: полноэкранный режим окна; состояние возвращаем в Slint (кнопка и Esc)
    let fullscreen_ui = ui.as_weak();
    ui.on_set_fullscreen(move |on| {
        if let Some(ui) = fullscreen_ui.upgrade() {
            window_chrome::allow_full_monitor(ui.window(), on);
            ui.window().set_fullscreen(on);
            ui.set_window_fullscreen(on);
        }
    });
    ui.on_open_album(|i| with_presenter(move |p| p.open_album(i as usize)));
    ui.on_request_track_cover(|i| with_presenter(move |p| p.request_track_cover(i as usize)));
    ui.on_request_album_cover(|i| with_presenter(move |p| p.request_album_cover(i as usize)));
    ui.on_play_favorite(|i| with_presenter(move |p| p.play_favorite(i as usize)));
    ui.on_move_favorite(|from, to| with_presenter(move |p| p.move_favorite(from, to)));
    // Адаптеры и аккаунты
    ui.on_adapter_install_requested(|| {
        let picked = rfd::FileDialog::new()
            .set_title(tr("Файл адаптера"))
            .add_filter(tr("Адаптеры"), &["exe", "py", "cmd", "bat", "ps1"])
            .add_filter(tr("Все файлы"), &["*"])
            .pick_file();
        if let Some(path) = picked {
            let path = path.to_string_lossy().into_owned();
            with_presenter(move |p| p.adapter_install(path));
        }
    });
    ui.on_adapter_remove(|id| with_presenter(move |p| p.adapter_remove(id.to_string())));
    ui.on_adapter_refresh(|id| with_presenter(move |p| p.adapter_refresh(id.to_string())));
    ui.on_account_connect(|a, s| with_presenter(move |p| p.account_connect(a.to_string(), s.to_string())));
    ui.on_account_connect_profile(|a, s, prof| {
        with_presenter(move |p| p.account_connect_profile(a.to_string(), s.to_string(), prof.to_string()))
    });
    ui.on_account_cancel(|a, s| with_presenter(move |p| p.account_cancel(a.to_string(), s.to_string())));
    ui.on_account_disconnect(|a, s| with_presenter(move |p| p.account_disconnect(a.to_string(), s.to_string())));
    // «Главная»
    ui.on_home_toggle_liked(|| with_presenter(|p| p.home_toggle_liked()));
    ui.on_home_toggle_recent(|| with_presenter(|p| p.home_toggle_recent()));
    ui.on_home_more_liked(|| with_presenter(|p| p.home_more_liked()));
    ui.on_home_more_recent(|| with_presenter(|p| p.home_more_recent()));
    ui.on_home_play_liked(|i| with_presenter(move |p| p.home_play_liked(i as usize)));
    ui.on_home_play_recent(|i| with_presenter(move |p| p.home_play_recent(i as usize)));
    ui.on_home_play_playlist(|id| with_presenter(move |p| p.home_play_playlist(id)));
    ui.on_home_opened(|| with_presenter(|p| p.home_opened()));
    ui.on_home_play_forgotten(|i| with_presenter(move |p| p.home_play_forgotten(i as usize)));
    ui.on_home_play_forgotten_all(|| with_presenter(|p| p.home_play_forgotten_all()));
    ui.on_home_open_release(|i| with_presenter(move |p| p.home_open_release(i as usize)));
    ui.on_request_home_cover(|kind, i| with_presenter(move |p| p.request_home_cover(kind, i as usize)));
    ui.on_play_favorites(|shuffle| with_presenter(move |p| p.play_favorites(shuffle)));
    ui.on_request_queue_cover(|i| with_presenter(move |p| p.request_queue_cover(i as usize)));
    ui.on_transfers_shown(|| with_presenter(|p| p.refresh_transfer_rows()));
    ui.on_request_favorite_cover(|i| with_presenter(move |p| p.request_favorite_cover(i as usize)));
    ui.on_play_history_entry(|i| with_presenter(move |p| p.play_history_row(i as usize)));
    ui.on_request_history_cover(|i| with_presenter(move |p| p.request_history_cover(i as usize)));
    ui.on_clear_history(|| with_presenter(|p| p.clear_history()));
    ui.on_remove_history_entry(|i| with_presenter(move |p| p.remove_history_entry(i)));
    let history = ui.global::<HistoryFilter>();
    history.on_opened(|| with_presenter(|p| p.history_opened()));
    history.on_pick(|kind, i| with_presenter(move |p| p.history_pick(kind, i)));
    history.on_text_edited(|| with_presenter(|p| p.history_text_edited()));
    history.on_reset(|| with_presenter(|p| p.history_reset()));
    history.on_shift_month(|by| with_presenter(move |p| p.history_shift_month(by)));
    history.on_pick_day(|cell| with_presenter(move |p| p.history_pick_day(cell)));
    let profile = ui.global::<ProfileInfo>();
    profile.on_opened(|| with_presenter(|p| p.profile_opened()));
    profile.on_play(|i| with_presenter(move |p| p.profile_play(i as usize)));
    profile.on_request_cover(|kind, i| with_presenter(move |p| p.request_profile_cover(kind, i as usize)));
    ui.on_open_artist(|name| {
        let name = name.to_string();
        with_presenter(move |p| p.open_artist(name))
    });
    ui.on_open_artist_album(|i| with_presenter(move |p| p.open_artist_album(i as usize)));
    ui.on_request_artist_cover(|i| with_presenter(move |p| p.request_artist_cover(i as usize)));
    ui.on_request_artist_album_cover(|i| with_presenter(move |p| p.request_artist_album_cover(i as usize)));
    ui.on_request_artist_track_cover(|i| with_presenter(move |p| p.request_artist_track_cover(i as usize)));
    // радио от исполнителя (страница исполнителя) и от трека (меню «⋯»)
    ui.on_start_radio_artist(|name| send(UiCommand::StartRadio { seed: RadioSeed::Artist { name: name.to_string() } }));
    ui.on_play_artist(|shuffle| with_presenter(move |p| p.play_artist(shuffle)));
    ui.on_play_artist_track(|i| with_presenter(move |p| p.play_artist_track(i as usize)));
    ui.on_play_online_top(|i| with_presenter(move |p| p.play_online_top(i as usize)));
    ui.on_request_online_top_cover(|i| with_presenter(move |p| p.request_online_top_cover(i as usize)));
    ui.on_request_online_release_cover(|k, i| with_presenter(move |p| p.request_online_release_cover(k, i as usize)));
    ui.on_open_online_release(|k, i| with_presenter(move |p| p.open_online_release(k, i as usize)));
    ui.on_open_search_album(|i| with_presenter(move |p| p.open_search_album(i as usize)));
    ui.on_open_search_playlist(|i| with_presenter(move |p| p.open_search_playlist(i as usize)));
    ui.on_toggle_album_saved(|| with_presenter(|p| p.toggle_album_saved()));
    ui.on_open_saved_album(|i| with_presenter(move |p| p.open_saved_album(i as usize)));
    ui.on_request_saved_album_cover(|i| with_presenter(move |p| p.request_saved_album_cover(i as usize)));
    // Поиск после паузы в наборе: иначе каждая буква шлёт запросы во все источники, а устаревшие
    // запросы (Internet Archive — до 11 HTTP-запросов при лимите 3/с) задерживают нужный.
    let search_timer = std::rc::Rc::new(slint::Timer::default());
    ui.on_search_edited(move |q| {
        let q = q.to_string();
        if q.trim().chars().count() < presenter::MIN_SEARCH_CHARS {
            search_timer.stop();
            with_presenter(move |p| p.search(&q));
            return;
        }
        search_timer.start(slint::TimerMode::SingleShot, SEARCH_DEBOUNCE, move || {
            let q = q.clone();
            with_presenter(move |p| p.search(&q));
        });
    });

    // Мини-плеер: окно 360×160 поверх остальных; при возврате — прежний размер.
    {
        let restore: Rc<Cell<Option<(slint::LogicalSize, bool)>>> = Rc::new(Cell::new(None));
        let weak = ui.as_weak();
        let saved = restore.clone();
        ui.on_enter_mini(move || {
            let Some(ui) = weak.upgrade() else { return };
            let w = ui.window();
            saved.set(Some((w.size().to_logical(w.scale_factor()), w.is_maximized())));
            w.set_maximized(false);
            ui.set_mini_mode(true);
            // Размер — после того, как окно получит новую минимальную высоту.
            let weak = ui.as_weak();
            slint::Timer::single_shot(Duration::ZERO, move || {
                if let Some(ui) = weak.upgrade() {
                    ui.window().set_size(slint::LogicalSize::new(MINI_SIZE.0, MINI_SIZE.1));
                }
            });
        });
        let weak = ui.as_weak();
        ui.on_exit_mini(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_mini_mode(false);
            let (size, maximized) =
                restore.take().unwrap_or((slint::LogicalSize::new(1280.0, 800.0), false));
            let weak = ui.as_weak();
            slint::Timer::single_shot(Duration::ZERO, move || {
                if let Some(ui) = weak.upgrade() {
                    ui.window().set_size(size);
                    if maximized {
                        ui.window().set_maximized(true);
                    }
                }
            });
        });
    }

    ui.on_toggle_play(|| with_presenter(|p| p.toggle_play()));
    ui.on_next(|| send(UiCommand::NextTrack));
    ui.on_previous(|| send(UiCommand::PreviousTrack));
    ui.on_seek(|ms| send(UiCommand::Seek { position_ms: ms.max(0) as u64 }));
    ui.on_set_volume(|v| send(UiCommand::SetVolume { volume: v }));
    ui.on_toggle_mute(|| with_presenter(|p| p.toggle_mute()));
    ui.on_toggle_shuffle(|| with_presenter(|p| p.toggle_shuffle()));
    ui.on_cycle_repeat(|| with_presenter(|p| p.cycle_repeat()));

    ui.on_queue_play(|id| send(UiCommand::PlayQueueEntry { entry_id: QueueEntryId(id as u64), candidate_override: None }));
    ui.on_queue_remove(|id| send(UiCommand::RemoveQueueEntry { entry_id: QueueEntryId(id as u64) }));
    ui.on_queue_clear(|| send(UiCommand::ClearQueue { keep_active: true }));

    ui.on_add_folder(|| {
        if let Some(dir) = rfd::FileDialog::new().set_title(tr("Папка с музыкой")).pick_folder() {
            send(UiCommand::Library(LibraryCommand::AddRoot { path: dir.to_string_lossy().into_owned() }));
        }
    });
    ui.on_remove_folder(|path| send(UiCommand::Library(LibraryCommand::RemoveRoot { path: path.to_string() })));
    ui.on_rescan(|| send(UiCommand::Library(LibraryCommand::Rescan)));
    ui.on_onboarding_finished(|| with_presenter(|p| p.finish_onboarding()));
    // ---------- фонотека 1.4
    ui.on_track_sort_picked(|i| with_presenter(move |p| p.track_sort_picked(i.max(0) as usize)));
    ui.on_watch_folders_changed(|on| send(UiCommand::Library(LibraryCommand::SetWatchFolders { enabled: on })));
    ui.on_problems_refresh(|| with_presenter(|p| p.problems_refresh()));
    ui.on_stats_opened(|| with_presenter(|p| p.stats_opened()));
    ui.on_stats_period_picked(|i| with_presenter(move |p| p.stats_period_picked(i)));
    ui.on_stats_play_track(|id| with_presenter(move |p| p.stats_play(id)));
    ui.on_problem_reveal(|path| with_presenter(move |p| p.problem_reveal(path.to_string())));
    ui.on_problem_trash(|path| with_presenter(move |p| p.problem_trash(path.to_string())));
    ui.on_tag_save(|| with_presenter(|p| p.tag_save()));
    ui.on_edit_album_tags(|| with_presenter(|p| p.edit_album_tags()));
    ui.on_drop_action(|a| with_presenter(move |p| p.drop_action(a)));
    ui.on_fav_offer_answer(|yes| with_presenter(move |p| p.fav_offer_answer(yes)));
    ui.on_tag_choose_cover(|| {
        let picked = rfd::FileDialog::new()
            .set_title(tr("Картинка для обложки"))
            .add_filter(tr("Картинки"), &["jpg", "jpeg", "png", "webp", "gif", "bmp"])
            .pick_file();
        if let Some(path) = picked {
            let path = path.to_string_lossy().into_owned();
            with_presenter(move |p| p.tag_cover_chosen(path));
        }
    });
    ui.on_backup_export(|| {
        let name = trf("ZeroDB-копия-{}.json", &[&chrono::Local::now().format("%Y-%m-%d")]);
        let picked = rfd::FileDialog::new()
            .set_title(tr("Сохранить резервную копию"))
            .set_file_name(name)
            .add_filter(tr("Резервная копия ZeroDB"), &["json"])
            .save_file();
        if let Some(path) = picked {
            let path = path.to_string_lossy().into_owned();
            with_presenter(move |p| p.backup_export(path));
        }
    });
    ui.on_backup_import(|| {
        let picked = rfd::FileDialog::new()
            .set_title(tr("Восстановить из резервной копии"))
            .add_filter(tr("Резервная копия ZeroDB"), &["json"])
            .pick_file();
        if let Some(path) = picked {
            let path = path.to_string_lossy().into_owned();
            with_presenter(move |p| p.backup_import(path));
        }
    });
    let actions = ui.global::<LibraryActions>();
    actions.on_rate(|id, n| with_presenter(move |p| p.rate(i64::from(id), n)));
    actions.on_edit_tags(|id| with_presenter(move |p| p.edit_tags(i64::from(id))));
    actions.on_start_radio(|id| send(UiCommand::StartRadio { seed: RadioSeed::Track { recording_id: RecordingId(i64::from(id)) } }));
    actions.on_rating_of(|id| {
        PRESENTER
            .with(|cell| cell.try_borrow().ok().and_then(|p| (*p).as_ref().map(|p| p.rating_of(i64::from(id)))))
            .unwrap_or(-1)
    });
    // Закреплённые плейлисты: запросы из Slint — чистые, отвечают по текущему состоянию presenter.
    let pin = ui.global::<PinActions>();
    pin.on_playlist_pinned(|id, _revision| pin_query(|p| p.is_playlist_pinned(i64::from(id))));
    pin.on_toggle_playlist(|id| with_presenter(move |p| p.toggle_pin_playlist(i64::from(id))));
    // Текст песни: смещение, меню «⋯», «Свой текст» (состояние и подписи — в Rust)
    let lyrics = ui.global::<LyricsActions>();
    lyrics.on_offset_step(|ms| with_presenter(move |p| p.lyrics_offset_step(ms)));
    lyrics.on_offset_reset(|| with_presenter(|p| p.lyrics_offset_reset()));
    lyrics.on_menu_open(|| with_presenter(|p| p.lyrics_menu_open()));
    lyrics.on_menu_picked(|i| with_presenter(move |p| p.lyrics_menu_pick(i)));
    lyrics.on_paste_save(|text| with_presenter(move |p| p.lyrics_paste_save(text.to_string())));
    ui.on_online_metadata_changed(|on| with_presenter(move |p| p.online_metadata_changed(on)));
    ui.on_refresh_metadata(|id| with_presenter(move |p| p.refresh_metadata(id)));
    // Позиция из таймера окна: подсвечивает строку текста песни (меняется только при смене строки).
    ui.global::<LyricsActions>().on_width_changed(|w| with_presenter(move |p| p.lyrics_width_changed(w)));
    ui.global::<LyricsActions>().on_tick(|| with_presenter(|p| p.lyrics_tick()));
    ui.global::<LyricsActions>().on_seek_line(|i| with_presenter(move |p| p.lyrics_seek(i)));
    // Шаг интерполяции позиции: настоящее время с прошлого тика таймера окна (250 мс по плану).
    // Первый тик после паузы или свёрнутого окна (разрыв больше секунды) считаем обычным шагом.
    let last_tick = std::cell::Cell::new(None::<std::time::Instant>);
    ui.on_position_elapsed(move || {
        let now = std::time::Instant::now();
        let step = match last_tick.replace(Some(now)) {
            Some(prev) => now.duration_since(prev).as_millis() as i32,
            None => 250,
        };
        if step > 1000 { 250 } else { step }
    });
    ui.on_theme_changed(|_| with_presenter(|p| p.theme_changed()));
    ui.on_reduce_motion_changed(|_| with_presenter(|p| p.reduce_motion_changed()));
    ui.on_quick_menus_changed(|_| with_presenter(|p| p.quick_menus_changed()));
    ui.on_quick_select_changed(|_| with_presenter(|p| p.quick_menus_changed()));
    ui.on_quick_sheet_changed(|_| with_presenter(|p| p.quick_menus_changed()));
    ui.on_quick_dots_changed(|_| with_presenter(|p| p.quick_menus_changed()));
    let select = ui.global::<SelectMotion>();
    let geometry = |w, h, panel_h, items: i32| select_motion::Geometry {
        w,
        h,
        panel_h,
        items: items.max(0) as usize,
        gap: select_motion::GAP,
        radius: select_motion::PANEL_RADIUS,
    };
    select.on_length(move |w, h, panel_h, items| select_motion::length(&geometry(w, h, panel_h, items)) * 1000.0);
    select.on_rest(move |w, h, panel_h, items| select_motion::rest(&geometry(w, h, panel_h, items)) * 1000.0);
    select.on_frame(move |ms, w, h, panel_h, items, up| {
        let f = select_motion::frame(&geometry(w, h, panel_h, items), ms / 1000.0, up);
        SelectFrame {
            outline: f.outline.into(),
            sag: f.sag,
            near: f.panel_near,
            far: f.panel_far,
            width: f.panel_w,
            radius: f.panel_r,
            card: f.card,
            open: f.open,
            reveal: f.reveal,
        }
    });
    // Окно «Настройки» в Liquid Glass вытекает из верхнего края окна тем же движением (поле — над краем)
    let sheet = ui.global::<SheetMotion>();
    let sheet_geometry =
        |w, h, panel_h, gap| select_motion::Geometry { w, h, panel_h, items: 0, gap, radius: select_motion::SHEET_RADIUS };
    sheet.on_length(move |w, h, panel_h, gap| select_motion::length(&sheet_geometry(w, h, panel_h, gap)) * 1000.0);
    sheet.on_rest(move |w, h, panel_h, gap| select_motion::rest(&sheet_geometry(w, h, panel_h, gap)) * 1000.0);
    sheet.on_frame(move |ms, w, h, panel_h, gap| {
        let f = select_motion::frame(&sheet_geometry(w, h, panel_h, gap), ms / 1000.0, false);
        SelectFrame {
            outline: f.outline.into(),
            sag: f.sag,
            near: f.panel_near,
            far: f.panel_far,
            width: f.panel_w,
            radius: f.panel_r,
            card: f.card,
            open: f.open,
            reveal: f.reveal,
        }
    });
    ui.global::<Ambient>().on_zones_changed(|| with_presenter(|p| p.blur_zones_changed()));
    ui.on_discord_presence_changed(|on| with_presenter(move |p| p.discord_presence_changed(on)));
    ui.on_playlist_add_top_changed(|on| with_presenter(move |p| p.playlist_add_top_changed(on)));
    ui.on_check_updates_changed(|on| with_presenter(move |p| p.check_updates_changed(on)));
    // ListenBrainz (1.5): токен уходит ядру, в интерфейсе не хранится
    ui.on_lb_connect(|token| {
        let token = token.to_string();
        with_presenter(move |p| p.scrobble_connect(token))
    });
    ui.on_lb_enabled_changed(|on| with_presenter(move |p| p.scrobble_enabled_changed(on)));
    ui.on_lb_disconnect(|| with_presenter(|p| p.scrobble_disconnect()));
    // Аккаунт ZeroDB: пароль уходит ядру, в интерфейсе не хранится
    ui.on_acc_sign_in(|email, password| {
        let (email, password) = (email.to_string(), password.to_string());
        with_presenter(move |p| p.account_sign_in(email, password))
    });
    ui.on_acc_sign_up(|email, password| {
        let (email, password) = (email.to_string(), password.to_string());
        with_presenter(move |p| p.account_sign_up(email, password))
    });
    ui.on_acc_reset(|email| {
        let email = email.to_string();
        with_presenter(move |p| p.account_reset(email))
    });
    ui.on_acc_sign_out(|| with_presenter(|p| p.account_sign_out()));
    let rooms = ui.global::<Rooms>();
    rooms.on_create(|| send(UiCommand::Room(RoomCommand::Create)));
    rooms.on_join(|code| send(UiCommand::Room(RoomCommand::Join { code: code.to_string() })));
    rooms.on_leave(|| send(UiCommand::Room(RoomCommand::Leave)));
    rooms.on_set_everyone(|on| send(UiCommand::Room(RoomCommand::SetEveryone { on })));
    ui.on_devices_move(|id| send(UiCommand::MoveMusic { device: id.to_string() }));
    ui.on_acc_sync_now(|| with_presenter(|p| p.account_sync_now()));
    ui.on_acc_sign_in_with(|provider| with_presenter(move |p| p.account_sign_in_with(provider)));
    ui.on_acc_cancel_sign_in(|| with_presenter(|p| p.account_cancel_sign_in()));
    ui.on_acc_remove_avatar(|| with_presenter(|p| p.account_remove_avatar()));
    ui.on_acc_set_name(|name| {
        let name = name.to_string();
        with_presenter(move |p| p.account_set_name(name))
    });
    ui.on_acc_pick_avatar(|| {
        let picked = rfd::FileDialog::new()
            .set_title(tr("Выберите картинку для аватарки"))
            .add_filter(tr("Картинки"), &["png", "jpg", "jpeg", "webp"])
            .pick_file();
        if let Some(path) = picked {
            with_presenter(move |p| p.account_set_avatar(path));
        }
    });
    ui.on_update_check(|| with_presenter(|p| p.check_updates_now(true)));
    ui.on_update_install(|| with_presenter(|p| p.install_update()));
    ui.on_update_notes(|| with_presenter(|p| p.open_update_notes()));
    ui.on_update_dismiss(|| with_presenter(|p| p.dismiss_update_banner()));
    ui.on_replay_gain_changed(|mode, preamp_db| with_presenter(move |p| p.replay_gain_changed(mode, preamp_db)));
    ui.on_eq_enabled_changed(|on| with_presenter(move |p| p.eq_enabled_changed(on)));
    ui.on_eq_preset_selected(|i| with_presenter(move |p| p.eq_preset_selected(i)));
    ui.on_eq_band_changed(|band, db| with_presenter(move |p| p.eq_band_changed(band, db)));
    ui.on_eq_reset(|| with_presenter(|p| p.eq_reset()));
    ui.on_pick_speed(|i| with_presenter(move |p| p.pick_speed(i)));
    ui.on_pick_sleep(|i| with_presenter(move |p| p.pick_sleep(i)));
    ui.on_crossfade_changed(|s| with_presenter(move |p| p.crossfade_changed(s)));
    let ui_weak_veil = ui.as_weak();
    ui.on_ambient_veil_changed(move || {
        if let Some(ui) = ui_weak_veil.upgrade() {
            presenter::bake_ambient(&ui);
        }
    });
    ui.on_resume_playback_changed(|on| with_presenter(move |p| p.resume_playback_changed(on)));
    ui.on_output_devices_requested(|| send(UiCommand::ListOutputDevices));
    ui.on_output_device_picked(|i| with_presenter(move |p| p.output_device_picked(i)));
    ui.on_svc_import_opened(|| with_presenter(|p| p.svc_import_opened()));
    ui.on_svc_import_select(|i| with_presenter(move |p| p.svc_import_select(i)));
    ui.on_svc_import_collection(|id| with_presenter(move |p| p.svc_import_start(id.to_string())));
    ui.on_svc_import_from_link(|l| with_presenter(move |p| p.svc_import_start(l.to_string())));
    // ---------- поиск, загрузки, ожидание
    ui.on_search_filter_changed(|f| with_presenter(move |p| p.search_filter_changed(f)));
    ui.global::<SearchHistory>().on_remove(|q| with_presenter(move |p| p.search_history_remove(&q)));
    ui.global::<SearchHistory>().on_clear(|| with_presenter(|p| p.search_history_clear()));
    ui.on_search_toggle_copies(|i| with_presenter(move |p| p.search_toggle_copies(i as usize)));
    ui.on_search_copy_action(|i, a| with_presenter(move |p| p.search_copy_action(i as usize, a)));
    ui.on_search_retry(|| with_presenter(|p| p.search_retry()));
    ui.on_search_tab_changed(|t| with_presenter(move |p| p.search_tab_changed(t)));
    ui.on_search_artist_pick(|n| with_presenter(move |p| p.search_artist_pick(&n)));
    ui.on_search_artist_library_name(|n| {
        PRESENTER.with(|cell| {
            cell.try_borrow().ok().and_then(|p| (*p).as_ref().map(|p| p.search_artist_library_name(&n)))
        })
        .unwrap_or_default()
    });
    ui.on_cancel_transfer(|id| with_presenter(move |p| p.cancel_transfer(id)));
    ui.on_wait_tick(|| with_presenter(|p| p.wait_tick()));
    ui.on_cancel_wait(|| with_presenter(|p| p.cancel_wait()));
    ui.on_take_other_copy(|| with_presenter(|p| p.take_other_copy()));
    // ---------- источники и кеш (пароль передаётся ядру один раз и не сохраняется здесь)
    ui.on_sub_save(|name, address, login, password| {
        let (name, address, login, password) = (name.to_string(), address.to_string(), login.to_string(), password.to_string());
        with_presenter(move |p| p.sub_save(name, address, login, password))
    });
    ui.on_sub_test(|address, login, password| {
        let (address, login, password) = (address.to_string(), login.to_string(), password.to_string());
        with_presenter(move |p| p.sub_test(address, login, password))
    });
    ui.on_sub_remove(|| with_presenter(|p| p.sub_remove()));
    ui.on_sub_enabled_changed(|v| with_presenter(move |p| p.sub_enabled_changed(v)));
    ui.on_jam_save(|key| {
        let key = key.to_string();
        with_presenter(move |p| p.jam_save(key))
    });
    ui.on_jam_enabled_changed(|v| with_presenter(move |p| p.jam_enabled_changed(v)));
    ui.on_ia_enabled_changed(|v| with_presenter(move |p| p.ia_enabled_changed(v)));
    ui.on_au_enabled_changed(|v| with_presenter(move |p| p.au_enabled_changed(v)));
    ui.on_open_url(|url| presenter::open_external(&url));
    ui.on_cache_limit_changed(|gb| with_presenter(move |p| p.cache_limit_changed(gb)));
    ui.on_clear_ephemeral_cache(|| with_presenter(|p| p.clear_ephemeral_cache()));
    // ---------- плейлисты, импорт, отчёт сопоставления
    ui.on_open_playlist(|id| with_presenter(move |p| p.open_playlist(id)));
    ui.on_undo_playlist_remove(|| with_presenter(|p| p.undo_playlist_removal()));
    ui.on_export_playlist(|id, name| {
        let stem: String = name.chars().map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c }).collect();
        let stem = stem.trim().trim_end_matches('.');
        let picked = rfd::FileDialog::new()
            .set_title(tr("Экспорт плейлиста"))
            .set_file_name(format!("{}.m3u8", if stem.is_empty() { tr("Плейлист") } else { stem.to_string() }))
            .add_filter(tr("Плейлист M3U8"), &["m3u8", "m3u"])
            .save_file();
        if let Some(path) = picked {
            let path = path.to_string_lossy().into_owned();
            with_presenter(move |p| p.export_playlist(id, path));
        }
    });
    ui.on_create_playlist(|name| {
        let name = name.to_string();
        with_presenter(move |p| p.create_playlist(name))
    });
    ui.on_rename_playlist(|id, name| {
        let name = name.to_string();
        with_presenter(move |p| p.rename_playlist(id, name))
    });
    ui.on_delete_playlist(|id| with_presenter(move |p| p.delete_playlist(id)));
    ui.on_play_playlist(|shuffle| with_presenter(move |p| p.play_playlist(shuffle)));
    ui.on_play_playlist_id(|id, s| with_presenter(move |p| p.play_playlist_id(id, s)));
    ui.on_play_playlist_item(|i| with_presenter(move |p| p.play_playlist_item(i)));
    ui.on_remove_playlist_item(|i| with_presenter(move |p| p.remove_playlist_item(i)));
    ui.on_move_playlist_item(|from, to| with_presenter(move |p| p.move_playlist_item(from, to)));
    ui.on_playlist_find(|i| with_presenter(move |p| p.playlist_find(i)));
    ui.on_request_playlist_cover(|i| with_presenter(move |p| p.request_playlist_cover(i)));
    ui.on_request_playlist_track_cover(|i| with_presenter(move |p| p.request_playlist_track_cover(i)));
    ui.on_refresh_playlist(|| with_presenter(|p| p.refresh_playlist()));
    ui.on_playlist_download_all(|id| with_presenter(move |p| p.download_all_playlist(id)));
    ui.on_playlist_scrolled(|y| with_presenter(move |p| p.playlist_scrolled(y)));
    ui.on_add_to_playlist(|rec, pid| with_presenter(move |p| p.add_to_playlist(rec, pid)));
    ui.on_add_search_to_playlist(|i, pid| with_presenter(move |p| p.add_search_to_playlist(i, pid)));
    ui.on_import_choose_file(|| {
        let picked = rfd::FileDialog::new()
            .set_title(tr("Файл плейлиста"))
            .add_filter(tr("Плейлисты"), &["m3u", "m3u8", "xspf", "csv", "txt"])
            .add_filter(tr("Все файлы"), &["*"])
            .pick_file();
        if let Some(path) = picked {
            let path = path.to_string_lossy().into_owned();
            with_presenter(move |p| p.import_file_chosen(path));
        }
    });
    ui.on_import_start(|| with_presenter(|p| p.import_start()));
    ui.on_import_cancel(|| with_presenter(|p| p.import_cancel()));
    ui.on_open_import_report(|id| with_presenter(move |p| p.open_import_report(id)));
    ui.on_keep_preview_playlist(|| with_presenter(|p| p.keep_preview_playlist()));
    ui.on_page_changed(|page| with_presenter(move |p| p.page_changed(page)));
    ui.on_report_tab_changed(|t| with_presenter(move |p| p.report_tab_changed(t)));
    ui.on_report_confirm(|id| with_presenter(move |p| p.report_confirm(id)));
    ui.on_report_reject(|id| with_presenter(move |p| p.report_reject(id)));
    ui.on_report_find(|id| with_presenter(move |p| p.report_find(id)));
    ui.on_report_choose(|id, i| with_presenter(move |p| p.report_choose(id, i)));
    ui.on_report_play_option(|i| with_presenter(move |p| p.report_play_option(i)));
    ui.on_report_close_panel(|| with_presenter(|p| p.report_close_panel()));

    let weak = ui.as_weak();
    ui.on_dismiss_error(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_error_text("".into());
        }
    });
}
