//! Версия 1.3: скорость, таймер сна (транспорт), кроссфейд и устройство вывода (настройки).

use std::rc::Rc;
use std::time::Instant;

use core_model::i18n::tr;
use core_model::*;
use slint::{ModelRc, SharedString, VecModel};

use super::Presenter;
use crate::AppWindow;

/// Варианты скорости в меню транспорта (порядок как в `speed-items` в app.slint).
pub(super) const SPEEDS: [f32; 7] = [0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0];
/// Минуты таймера сна для первых пунктов меню; дальше «После этого трека» и «Выключить».
const SLEEP_MINUTES: [u32; 5] = [15, 30, 45, 60, 90];

#[derive(Default)]
pub(super) struct PlaybackExtras {
    /// Устройства вывода (без пункта «по умолчанию») и выбранное.
    devices: Vec<String>,
    selected_device: Option<String>,
    /// Таймер сна из последнего снимка и момент, когда снимок пришёл.
    sleep: Option<(SleepTimer, Instant)>,
    /// Когда пришёл последний снимок воспроизведения (для текущей позиции между снимками).
    playback_at: Option<Instant>,
    /// Последняя показанная в UI скорость воспроизведения.
    last_speed: Option<f32>,
}

/// «1×», «1,25×», «0,5×».
pub(super) fn speed_label(speed: f32) -> String {
    let rounded = (speed * 100.0).round() / 100.0;
    let text = format!("{rounded}").replace('.', ",");
    format!("{text}×")
}

fn speed_index(speed: f32) -> i32 {
    SPEEDS.iter().position(|s| (s - speed).abs() < 0.01).map_or(-1, |i| i as i32)
}

/// «23:14» или «1:05:00».
fn countdown(ms: u64) -> String {
    let s = ms.div_ceil(1000);
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

impl Presenter {
    /// Скорость и таймер сна из снимка воспроизведения.
    pub(super) fn show_playback_extras(&mut self, ui: &AppWindow, p: &PlaybackSnapshot) {
        if self.extras.last_speed != Some(p.speed) {
            self.extras.last_speed = Some(p.speed);
            ui.set_speed(p.speed);
            ui.set_speed_label(speed_label(p.speed).into());
            ui.set_speed_index(speed_index(p.speed));
        }
        self.extras.sleep = p.sleep_timer.map(|t| (t, Instant::now()));
        self.extras.playback_at = Some(Instant::now());
        self.show_sleep_text(ui);
    }

    fn show_sleep_text(&self, ui: &AppWindow) {
        let active = self.extras.sleep.is_some();
        let text: SharedString = match self.extras.sleep {
            Some((SleepTimer::At { remaining_ms }, at)) => {
                countdown(remaining_ms.saturating_sub(at.elapsed().as_millis() as u64)).into()
            }
            Some((SleepTimer::EndOfTrack, _)) => tr("после трека").into(),
            None => SharedString::new(),
        };
        if ui.get_sleep_active() != active {
            ui.set_sleep_active(active);
        }
        if ui.get_sleep_text() != text {
            ui.set_sleep_text(text);
        }
    }

    /// Раз в секунду: обратный отсчёт таймера сна и позиция в системном окне Windows.
    pub fn second_tick(&mut self) {
        if let Some(ui) = self.ui()
            && self.extras.sleep.is_some()
        {
            self.show_sleep_text(&ui);
        }
        self.sync_media();
    }

    /// Текущая позиция: из снимка плюс время с его прихода (с учётом скорости).
    pub(super) fn live_position_ms(&self) -> u64 {
        let Some(p) = self.playback.as_ref() else { return 0 };
        let elapsed = match (p.status, self.extras.playback_at) {
            (PlaybackStatus::Playing, Some(at)) => (at.elapsed().as_millis() as f64 * f64::from(p.speed)) as u64,
            _ => 0,
        };
        let pos = p.position_ms + elapsed;
        p.duration_ms.map_or(pos, |d| pos.min(d))
    }

    /// Перемотка на `delta_ms` от текущей позиции (кнопки перемотки системного окна).
    pub fn seek_relative(&self, delta_ms: i64) {
        let target = self.live_position_ms().saturating_add_signed(delta_ms);
        self.core.send(UiCommand::Seek { position_ms: target });
    }

    pub fn pick_speed(&self, index: i32) {
        if let Some(&speed) = usize::try_from(index).ok().and_then(|i| SPEEDS.get(i)) {
            self.core.send(UiCommand::SetSpeed { speed });
        }
    }

    pub fn pick_sleep(&self, index: i32) {
        let timer = match usize::try_from(index) {
            Ok(i) if i < SLEEP_MINUTES.len() => Some(SleepTimerRequest::Minutes(SLEEP_MINUTES[i])),
            Ok(i) if i == SLEEP_MINUTES.len() => Some(SleepTimerRequest::EndOfTrack),
            _ => None,
        };
        self.core.send(UiCommand::SetSleepTimer { timer });
    }

    pub fn resume_playback_changed(&self, enabled: bool) {
        self.core.send(UiCommand::SetResumePlayback { enabled });
    }

    pub fn crossfade_changed(&self, seconds: i32) {
        self.core.send(UiCommand::SetCrossfade { ms: seconds.clamp(0, 12) as u32 * 1000 });
    }

    /// Сохранённые кроссфейд и устройство (первый снимок).
    pub(super) fn show_audio_settings(&mut self, ui: &AppWindow, crossfade_ms: u32, device: Option<String>) {
        ui.set_crossfade_s((crossfade_ms / 1000) as i32);
        self.extras.selected_device = device.clone();
        if let Some(d) = device
            && !self.extras.devices.contains(&d)
        {
            self.extras.devices.push(d);
        }
        self.show_devices(ui);
        self.core.send(UiCommand::ListOutputDevices);
    }

    pub(super) fn set_output_devices(&mut self, ui: &AppWindow, devices: Vec<String>, selected: Option<String>) {
        self.extras.devices = devices;
        // Сохранённое устройство сейчас отключено: оставляем его в списке, чтобы было видно выбор.
        if let Some(d) = &selected
            && !self.extras.devices.contains(d)
        {
            self.extras.devices.push(d.clone());
        }
        self.extras.selected_device = selected;
        self.show_devices(ui);
    }

    fn show_devices(&self, ui: &AppWindow) {
        let names: Vec<SharedString> = std::iter::once(tr("Системное по умолчанию"))
            .chain(self.extras.devices.iter().cloned())
            .map(SharedString::from)
            .collect();
        let index = self
            .extras
            .selected_device
            .as_ref()
            .and_then(|d| self.extras.devices.iter().position(|x| x == d))
            .map_or(0, |i| i as i32 + 1);
        ui.set_output_devices(ModelRc::from(Rc::new(VecModel::from(names))));
        ui.set_output_device_index(index);
    }

    pub fn output_device_picked(&self, index: i32) {
        let device = usize::try_from(index - 1).ok().and_then(|i| self.extras.devices.get(i)).cloned();
        self.core.send(UiCommand::SetOutputDevice { device });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        assert_eq!(speed_label(1.0), "1×");
        assert_eq!(speed_label(1.25), "1,25×");
        assert_eq!(speed_label(0.5), "0,5×");
        assert_eq!(speed_index(1.0), 2);
        assert_eq!(speed_index(1.1), -1);
        assert_eq!(countdown(65_000), "1:05");
        assert_eq!(countdown(3_600_000), "1:00:00");
        assert_eq!(countdown(400), "0:01");
    }
}
