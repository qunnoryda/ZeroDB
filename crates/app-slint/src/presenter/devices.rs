//! Устройства аккаунта: панель «Устройства» и плеер, когда музыка на другом устройстве.
//!
//! На аккаунте играет что-то одно (ADR 0004). Если музыка не здесь, ядро присылает активное устройство, и всё, что
//! показывает плеер (нижняя панель, «Сейчас играет», мини-плеер, системные кнопки), берётся из него: здесь из него
//! собирается такой же снимок воспроизведения, как свой. Команды ядро само отправляет туда же.

use std::rc::Rc;
use std::time::Instant;

use core_model::i18n::trf;
use core_model::{
    ActiveDevice, DevicePlatform, DevicePlayStatus, DeviceRow, DevicesLink, DevicesStatus, PlaybackSnapshot, PlaybackStatus,
};
use slint::{ComponentHandle, ModelRc, VecModel};

use super::{Presenter, artist_label};
use crate::{AppWindow, DeviceData, OtherDevice};

impl Presenter {
    pub(super) fn set_devices(&mut self, ui: &AppWindow, s: DevicesStatus) {
        ui.set_devices_link(match s.link {
            DevicesLink::SignedOut => 0,
            DevicesLink::Connecting => 1,
            DevicesLink::Online => 2,
            DevicesLink::NotSetUp => 3,
        });
        ui.set_devices(ModelRc::from(Rc::new(VecModel::from(rows(&s)))));
        self.set_other_device(ui, s.active);
    }

    fn set_other_device(&mut self, ui: &AppWindow, other: Option<ActiveDevice>) {
        if self.other == other {
            return;
        }
        let same_track = match (&self.other, &other) {
            (Some(a), Some(b)) => now_key(a) == now_key(b),
            _ => false,
        };
        let global = ui.global::<OtherDevice>();
        global.set_active(other.is_some());
        if let Some(o) = &other {
            global.set_name(o.name.as_str().into());
            global.set_known(o.recording.is_some());
        }
        let snapshot = match (&other, &self.local_playback) {
            (Some(o), Some(local)) => Some(snapshot_of(o, local, Instant::now())),
            (None, local) => local.clone(),
            (Some(_), None) => None,
        };
        self.other = other;
        if let Some(snapshot) = snapshot {
            self.show_playback(ui, snapshot);
        }
        // Запись может остаться прежней (или её нет у обоих), а название — смениться.
        if !same_track {
            self.refresh_now(ui);
        }
    }

    /// Название, исполнитель и обложка трека, который играет на другом устройстве.
    pub(super) fn refresh_now_elsewhere(&mut self, ui: &AppWindow, o: &ActiveDevice) {
        ui.set_has_track(true);
        ui.set_now_recording_id(o.recording.map_or(-1, |r| r.0 as i32));
        ui.set_now_source("".into());
        ui.set_now_title(o.playing.title.as_str().into());
        let artist = if o.playing.silent { trf("{} не отвечает", &[&o.name]) } else { artist_label(&o.playing.artist) };
        ui.set_now_artist(artist.into());
        ui.set_now_favorite(o.recording.is_some_and(|r| self.shared_is_favorite(r.0)));
        self.show_now_cover(ui, o.cover_key.clone());
        self.refresh_now_format(ui);
    }
}

impl Presenter {
    fn shared_is_favorite(&self, recording_id: i64) -> bool {
        match self.track_index.get(&recording_id) {
            Some(&i) => self.tracks[i].is_favorite,
            None => self.remote_is_favorite(recording_id),
        }
    }
}

/// От чего зависят название, обложка и сердечко.
fn now_key(o: &ActiveDevice) -> impl PartialEq + '_ {
    (&o.id, &o.playing.title, &o.playing.artist, o.playing.silent, o.recording, &o.cover_key)
}

/// Снимок воспроизведения другого устройства. Повтор и перемешивание — свои: чужих мы не знаем.
fn snapshot_of(o: &ActiveDevice, local: &PlaybackSnapshot, now: Instant) -> PlaybackSnapshot {
    let volume = o.playing.volume.unwrap_or(local.volume);
    PlaybackSnapshot {
        status: match o.playing.status {
            DevicePlayStatus::Playing => PlaybackStatus::Playing,
            DevicePlayStatus::Paused => PlaybackStatus::Paused,
            DevicePlayStatus::Loading => PlaybackStatus::PreparingPending,
        },
        active_entry_id: None,
        active_recording_id: o.recording,
        active_candidate_id: None,
        pending_entry_id: None,
        pending_candidate_id: None,
        pending_transfer_id: None,
        pending_paused: false,
        position_ms: o.playing.position_at(now),
        duration_ms: o.playing.duration_ms,
        volume,
        muted: volume == 0.0,
        error_reason: None,
        speed: o.playing.speed as f32,
        sleep_timer: None,
        ..local.clone()
    }
}

/// Строки списка. Переносить есть что, только когда музыка на каком-то устройстве.
fn rows(s: &DevicesStatus) -> Vec<DeviceData> {
    let music = s.devices.iter().any(|d| d.active);
    s.devices.iter().map(|d| row_data(d, music, s.moving.as_ref() == Some(&d.id))).collect()
}

fn row_data(d: &DeviceRow, music: bool, moving: bool) -> DeviceData {
    DeviceData {
        id: d.id.as_str().into(),
        can_move: music && !d.active && !moving,
        moving,
        name: d.name.as_str().into(),
        platform: match d.platform {
            DevicePlatform::Windows => 0,
            DevicePlatform::Android => 1,
            DevicePlatform::Other => 2,
        },
        this: d.this,
        active: d.active,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use core_model::{DevicePlaying, RepeatMode, Revision};

    use super::*;

    fn local() -> PlaybackSnapshot {
        PlaybackSnapshot {
            revision: Revision(1),
            status: PlaybackStatus::Stopped,
            active_entry_id: Some(core_model::QueueEntryId(7)),
            active_recording_id: Some(core_model::RecordingId(7)),
            active_candidate_id: None,
            pending_entry_id: None,
            pending_candidate_id: None,
            pending_transfer_id: None,
            pending_paused: false,
            position_ms: 1,
            duration_ms: Some(2),
            position_updated_monotonic_ms: 0,
            volume: 0.9,
            muted: false,
            repeat_mode: RepeatMode::All,
            shuffle: true,
            error_reason: None,
            speed: 1.0,
            sleep_timer: None,
        }
    }

    #[test]
    fn rows_offer_moving_only_where_it_makes_sense() {
        let row = |id: &str, this: bool, active: bool| DeviceRow {
            id: id.into(),
            name: id.into(),
            platform: DevicePlatform::Android,
            this,
            active,
            playing: None,
        };
        let mut s = DevicesStatus {
            link: DevicesLink::Online,
            devices: vec![row("pc", true, false), row("phone", false, true), row("tablet", false, false)],
            active: None,
            moving: None,
        };
        let can = |s: &DevicesStatus| rows(s).iter().map(|r| (r.can_move, r.moving)).collect::<Vec<_>>();
        assert_eq!(can(&s), [(true, false), (false, false), (true, false)]);
        s.moving = Some("pc".into());
        assert_eq!(can(&s), [(false, true), (false, false), (true, false)]);
        s.moving = None;
        s.devices[1].active = false;
        assert_eq!(can(&s), [(false, false); 3], "музыки нет нигде");
    }

    #[test]
    fn bar_shows_the_other_device_not_the_local_track() {
        let at = Instant::now();
        let mut o = ActiveDevice {
            id: "phone".into(),
            name: "Pixel".into(),
            playing: DevicePlaying {
                title: "Песня".into(),
                artist: "Автор".into(),
                status: DevicePlayStatus::Playing,
                position_ms: 60_000,
                duration_ms: Some(200_000),
                speed: 2.0,
                volume: Some(0.0),
                silent: false,
                at,
            },
            recording: None,
            cover_key: None,
        };
        let s = snapshot_of(&o, &local(), at + Duration::from_secs(3));
        assert_eq!((s.status, s.position_ms, s.duration_ms, s.speed), (PlaybackStatus::Playing, 66_000, Some(200_000), 2.0));
        assert_eq!((s.active_entry_id, s.active_recording_id), (None, None), "в своей очереди ничего не подсвечено");
        assert!(s.muted && s.volume == 0.0);
        assert!(s.shuffle && s.repeat_mode == RepeatMode::All);
        let before = o.clone();
        o.playing.position_ms = 5;
        assert!(now_key(&before) == now_key(&o), "перемотка не перерисовывает обложку");
        o.playing.silent = true;
        assert!(now_key(&before) != now_key(&o));
    }
}
