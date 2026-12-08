//! Системные медиа-элементы управления (Windows SMTC через souvlaki): кнопки на экране
//! блокировки, в оверлее громкости и аппаратные медиаклавиши. Живёт в UI-потоке.

use std::ffi::c_void;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};
use core_model::{PlaybackStatus, UiCommand};
use phono_core::CoreHandle;
use slint::winit_030::{WinitWindowAccessor, winit::raw_window_handle::{HasWindowHandle, RawWindowHandle}};
use souvlaki::{MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig};

const APP_NAME: &str = "ZeroDB";

/// Состояние воспроизведения, которое показываем системе.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Playback {
    Playing,
    Paused,
    Stopped,
}

impl Playback {
    /// `None`: переходное состояние (подготовка трека), системное состояние не меняем.
    pub fn from_status(status: PlaybackStatus) -> Option<Self> {
        match status {
            PlaybackStatus::Playing => Some(Self::Playing),
            PlaybackStatus::Paused => Some(Self::Paused),
            PlaybackStatus::Stopped | PlaybackStatus::Error => Some(Self::Stopped),
            PlaybackStatus::PreparingPending => None,
        }
    }
}

/// Метаданные текущего трека для системы.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackMeta {
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Путь к миниатюре обложки на диске (уже существующий файл).
    pub cover_path: Option<PathBuf>,
    pub duration: Option<Duration>,
}

/// Как часто во время игры обновлять позицию в системном окне, даже без перемотки.
const POSITION_REFRESH: Duration = Duration::from_secs(5);
/// Расхождение с ожидаемой позицией, после которого она обновляется сразу (перемотка).
const POSITION_JUMP_MS: i64 = 1_500;

pub struct MediaSmtc {
    controls: MediaControls,
    track: Option<TrackMeta>,
    playback: Option<Playback>,
    /// Последняя отданная системе позиция, когда и с какой скоростью.
    sent: Option<(u64, Instant, f32)>,
}

/// HWND окна Slint. Доступен только после того, как окно создано (после `show()`).
pub fn hwnd(window: &slint::Window) -> Option<*mut c_void> {
    window
        .with_winit_window(|w| match w.window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get() as *mut c_void),
            _ => None,
        })
        .flatten()
}

impl MediaSmtc {
    /// Создаёт SMTC для окна и подключает обработчик кнопок. Ошибку вызывающий код логирует
    /// и продолжает работу без системных элементов управления.
    pub fn new(window: &slint::Window, core: CoreHandle) -> anyhow::Result<Self> {
        let hwnd = hwnd(window).ok_or_else(|| anyhow!("окно ещё не создано, HWND недоступен"))?;
        let mut controls = MediaControls::new(PlatformConfig {
            display_name: APP_NAME,
            dbus_name: "phonotheque",
            hwnd: Some(hwnd),
        })
        .context("создание системных медиа-элементов управления")?;
        // Обработчик вызывается из системного потока: только отправка команд в ядро
        // (и переход в UI-поток для переключения play/pause, которому нужно знать состояние).
        controls
            .attach(move |event| on_event(event, &core))
            .context("подключение обработчика медиаклавиш")?;
        Ok(Self { controls, track: None, playback: None, sent: None })
    }

    /// Обновляет метаданные, только если трек (или обложка/длительность) реально изменился.
    pub fn set_track(&mut self, track: Option<TrackMeta>) {
        if self.track == track {
            return;
        }
        let result = match &track {
            Some(t) => {
                let cover = t.cover_path.as_ref().map(|p| format!("file://{}", p.display()));
                self.controls.set_metadata(MediaMetadata {
                    title: Some(&t.title),
                    artist: Some(&t.artist),
                    album: Some(&t.album),
                    cover_url: cover.as_deref(),
                    duration: t.duration,
                })
            }
            None => self.controls.set_metadata(MediaMetadata::default()),
        };
        if let Err(e) = result {
            log::warn!("SMTC: не удалось обновить метаданные: {e}");
        }
        self.track = track;
    }

    /// Обновляет состояние и позицию: при смене состояния, после перемотки (позиция ушла от
    /// ожидаемой) и раз в `POSITION_REFRESH` во время игры.
    pub fn set_playback(&mut self, state: Playback, progress_ms: u64, speed: f32) {
        if self.playback == Some(state) {
            let Some((pos, at, sent_speed)) = self.sent else { return };
            let expected = if state == Playback::Playing {
                pos + (at.elapsed().as_millis() as f64 * f64::from(sent_speed)) as u64
            } else {
                pos
            };
            let jumped = (progress_ms as i64 - expected as i64).abs() > POSITION_JUMP_MS;
            let stale = state == Playback::Playing && at.elapsed() >= POSITION_REFRESH;
            if !jumped && !stale && (sent_speed - speed).abs() < 1e-3 {
                return;
            }
        }
        let progress = Some(MediaPosition(Duration::from_millis(progress_ms)));
        let media = match state {
            Playback::Playing => MediaPlayback::Playing { progress },
            Playback::Paused => MediaPlayback::Paused { progress },
            Playback::Stopped => MediaPlayback::Stopped,
        };
        if let Err(e) = self.controls.set_playback(media) {
            log::warn!("SMTC: не удалось обновить состояние воспроизведения: {e}");
        }
        self.playback = Some(state);
        self.sent = Some((progress_ms, Instant::now(), speed));
    }
}

/// Обработчик событий SMTC. Вызывается из системного потока.
fn on_event(event: MediaControlEvent, core: &CoreHandle) {
    match event {
        MediaControlEvent::Play => core.send(UiCommand::Resume),
        MediaControlEvent::Pause => core.send(UiCommand::Pause),
        MediaControlEvent::Stop => core.send(UiCommand::Stop),
        MediaControlEvent::Next => core.send(UiCommand::NextTrack),
        MediaControlEvent::Previous => core.send(UiCommand::PreviousTrack),
        // Ползунок в системном окне Windows.
        MediaControlEvent::SetPosition(MediaPosition(pos)) => {
            core.send(UiCommand::Seek { position_ms: pos.as_millis() as u64 })
        }
        MediaControlEvent::Seek(direction) | MediaControlEvent::SeekBy(direction, _) => {
            let delta: i64 = if matches!(direction, souvlaki::SeekDirection::Forward) { 10_000 } else { -10_000 };
            let _ = slint::invoke_from_event_loop(move || crate::with_presenter(move |p| p.seek_relative(delta)));
        }
        // Переключение зависит от текущего состояния, которое известно только презентеру.
        MediaControlEvent::Toggle => {
            let _ = slint::invoke_from_event_loop(|| crate::with_presenter(|p| p.toggle_play()));
        }
        _ => {}
    }
}
