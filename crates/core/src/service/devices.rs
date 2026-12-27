//! Устройства в сети: связка соединения (`crate::devices`) с аккаунтом, синхронизацией, плеером и экраном.

use std::time::Instant;

use cloud::{RemoteAction, SharedStatus, SharedTrack};
use core_model::i18n::tr;
use core_model::{ActiveDevice, CoreEvent, CoverKey, DeviceAction, PlaybackStatus, RecordingId, UiCommand};

use super::{Core, Msg};
use crate::devices::{DevicesMsg, Share};
use crate::queue::QueueEntry;

/// Громкость другого устройства после «включить звук», если прежняя неизвестна.
const UNMUTE_VOLUME: f32 = 0.5;

/// Трек активного чужого устройства и что о нём нашлось у себя. Считается один раз на трек.
#[derive(Default)]
pub(super) struct RemoteView {
    /// На каком устройстве музыка — как показано на экране.
    shown: Option<String>,
    track: Option<SharedTrack>,
    recording: Option<RecordingId>,
    cover_key: Option<CoverKey>,
    /// Громкость до «выключить звук».
    volume: Option<f32>,
}

pub(super) struct Here {
    pub entry: Option<QueueEntry>,
    pub status: SharedStatus,
    pub position: u64,
    /// Трек ещё готовится.
    pub preparing: bool,
}

impl Core {
    pub(super) fn emit_devices(&mut self) {
        let active = self.devices.active().map(str::to_owned);
        let other = self.devices.active_other().map(str::to_owned);
        self.find_remote_track(other.as_deref());
        let mut status = self.devices.status().clone();
        for d in &mut status.devices {
            d.active = active.as_ref() == Some(&d.id);
        }
        status.moving = self.moving_to();
        status.active = status.devices.iter().find(|d| other.as_ref() == Some(&d.id)).and_then(|d| {
            Some(ActiveDevice {
                id: d.id.clone(),
                name: d.name.clone(),
                playing: d.playing.clone()?,
                recording: self.elsewhere.recording,
                cover_key: self.elsewhere.cover_key.clone(),
            })
        });
        self.elsewhere.shown = active;
        self.emit(CoreEvent::Devices(status));
    }

    /// Найти у себя трек, который играет на `device`: ради избранного, обложки и текста песни.
    fn find_remote_track(&mut self, device: Option<&str>) {
        let track = device.and_then(|id| self.devices.track_on(id)).cloned();
        if track == self.elsewhere.track {
            return;
        }
        let was_elsewhere = self.elsewhere.track.is_some();
        self.elsewhere.track = track.clone();
        self.elsewhere.recording = None;
        self.elsewhere.cover_key = None;
        let Some(t) = track else {
            // Снова своё: текст песни — для своего трека.
            if was_elsewhere && let Some(own) = self.queue.active().map(|e| e.recording_id) {
                self.on_track_started(own);
            }
            return;
        };
        let copy = t.provider.as_deref().zip(t.external_id.as_deref());
        match self.db.find_shared_recording(t.uid.as_deref(), copy, t.isrc.as_deref()) {
            Ok(found) => self.elsewhere.recording = found,
            Err(e) => log::warn!("устройства: трек не найден у себя: {e}"),
        }
        if let Some(rec) = self.elsewhere.recording {
            self.elsewhere.cover_key = self.db.recording_meta(rec).ok().flatten().and_then(|m| m.cover_key).map(CoverKey);
            self.on_track_started(rec);
        }
        if self.elsewhere.cover_key.is_none()
            && let Some(url) = t.cover_url.filter(|u| u.starts_with("https://"))
            && let Some(store) = self.cover_store.clone()
        {
            let (http, tx) = (self.online_http.clone(), self.self_tx.clone());
            let spawned = std::thread::Builder::new().name("remote-cover".into()).spawn(move || {
                let key = crate::remote_search::fetch_cover(&http, &store, &url);
                let _ = tx.send(Msg::RemoteCover { url, key });
            });
            if let Err(e) = spawned {
                log::warn!("устройства: обложка не загружается: {e}");
            }
        }
    }

    pub(super) fn finish_remote_cover(&mut self, url: String, key: Option<CoverKey>) {
        let current = self.elsewhere.track.as_ref().and_then(|t| t.cover_url.as_ref()) == Some(&url);
        if current && key.is_some() && self.elsewhere.cover_key.is_none() {
            self.elsewhere.cover_key = key;
            self.emit_devices();
        }
    }

    /// Команда плеера, которую нужно выполнить не здесь, а на устройстве, где сейчас музыка.
    pub(super) fn remote_action(&mut self, cmd: &UiCommand) -> Option<(String, DeviceAction)> {
        let id = self.devices.active_other()?.to_owned();
        let action = match *cmd {
            UiCommand::Resume => DeviceAction::Play,
            UiCommand::Pause => DeviceAction::Pause,
            UiCommand::NextTrack => DeviceAction::Next,
            UiCommand::PreviousTrack => DeviceAction::Previous,
            UiCommand::Seek { position_ms } => DeviceAction::Seek { position_ms },
            UiCommand::SetVolume { volume } => DeviceAction::SetVolume { volume },
            UiCommand::SetMuted { muted: true } => {
                let row = self.devices.status().devices.iter().find(|d| d.id == id);
                self.elsewhere.volume = row.and_then(|d| d.playing.as_ref()).and_then(|p| p.volume).filter(|v| *v > 0.0);
                DeviceAction::SetVolume { volume: 0.0 }
            }
            UiCommand::SetMuted { muted: false } => {
                DeviceAction::SetVolume { volume: self.elsewhere.volume.take().unwrap_or(UNMUTE_VOLUME) }
            }
            _ => return None,
        };
        Some((id, action))
    }

    /// Открыть, обновить или закрыть соединение по состоянию входа.
    pub(super) fn devices_tick(&mut self) {
        if self.devices.tick(self.account.access_token(), self.account.user_id()) {
            self.emit_devices();
        }
    }

    pub(super) fn finish_devices(&mut self, msg: DevicesMsg) {
        let before = self.devices.active_other().map(str::to_owned);
        let after = self.devices.on_msg(msg);
        // Музыка ушла на другое устройство. Волна, сохранённая с прошлого запуска и ещё не звучавшая, остаётся.
        let elsewhere = self.devices.active_other().filter(|id| before.as_deref() != Some(id)).is_some();
        if after.refresh_token {
            self.account.force_refresh();
        }
        if self.devices.must_yield() {
            // Музыку включили на другом устройстве: на аккаунте играет что-то одно.
            if self.room_guest().is_some() {
                self.leave_room(Some(tr("Музыка играет на другом устройстве: вы вышли из комнаты")));
            }
            self.handle_ui(UiCommand::Pause);
        }
        if elsewhere && self.wave_touched() {
            self.wave_stop();
        }
        if after.changed {
            self.emit_devices();
        }
        if after.sync {
            self.sync.remote_changed();
            self.sync_tick();
        }
        if let Some((from, id)) = after.queue_ask {
            self.give_queue(&from, id);
        }
        if let Some((from, queue)) = after.queue {
            self.take_queue(&from, queue);
        }
        if let Some(action) = after.command {
            self.run_remote(action);
        }
    }

    /// Пульт этого окна: команда другому устройству.
    pub(super) fn send_remote(&mut self, id: &str, action: DeviceAction) {
        if self.devices.command(id, action, Instant::now()) {
            self.emit_devices();
        }
    }

    /// Команда с другого устройства: то же, что нажать кнопку здесь.
    fn run_remote(&mut self, action: RemoteAction) {
        log::info!("устройства: команда {action:?}");
        let command = match action {
            RemoteAction::Take => return self.pull_music(),
            RemoteAction::Play => UiCommand::Resume,
            // Пауза на паузе и без трека ничего не делает, а плеер счёл бы её ошибкой.
            RemoteAction::Pause if !matches!(self.status, PlaybackStatus::Playing | PlaybackStatus::PreparingPending) => return,
            RemoteAction::Pause => UiCommand::Pause,
            RemoteAction::Next => UiCommand::NextTrack,
            RemoteAction::Previous => UiCommand::PreviousTrack,
            RemoteAction::Seek { .. } if self.queue.active().is_none() => return,
            RemoteAction::Seek { position_ms } => {
                let position = u64::try_from(position_ms).unwrap_or(0);
                UiCommand::Seek { position_ms: self.duration_ms.map_or(position, |d| position.min(d)) }
            }
            RemoteAction::Volume { volume } if volume.is_finite() => UiCommand::SetVolume { volume: volume.clamp(0.0, 1.0) as f32 },
            RemoteAction::Volume { .. } => return,
        };
        if !self.room_takes(&command) {
            self.handle_ui(command);
        }
    }

    /// Что играет или готовится здесь.
    pub(super) fn playing_here(&self) -> Here {
        let loading = self.status == PlaybackStatus::PreparingPending;
        let preparing = self.pending.map(|p| p.entry_id).or(self.resolving.map(|r| r.entry_id)).filter(|_| loading);
        let entry = preparing.and_then(|id| self.queue.get(id)).or_else(|| self.queue.active()).cloned();
        let status = match self.status {
            _ if entry.is_none() => SharedStatus::Stopped,
            PlaybackStatus::Playing => SharedStatus::Playing,
            // Музыку переносим сюда, но она ещё не зазвучала: прежнее устройство не должно замолчать раньше времени.
            PlaybackStatus::PreparingPending if self.handoff_entry().is_some() => SharedStatus::Paused,
            PlaybackStatus::PreparingPending if !self.pending_paused => SharedStatus::Loading,
            // Восстановленный после запуска трек и ошибка: трек есть, но не играет.
            _ => SharedStatus::Paused,
        };
        let position = if preparing.is_some() || entry.is_none() { 0 } else { self.current_position() };
        Here { entry, status, position, preparing: preparing.is_some() }
    }

    /// Рассказать другим устройствам, что играет здесь, если с прошлого раза что-то изменилось.
    /// Вызывается после каждого сообщения ядра: без изменений — только сравнение чисел.
    pub(super) fn share_playback(&mut self) {
        self.handoff_tick();
        let Here { entry, status, position, preparing } = self.playing_here();
        let now = Instant::now();
        let running = matches!(status, SharedStatus::Playing | SharedStatus::Loading);
        let started = self.devices.note_local(entry.is_some(), running, now);
        if self.devices.active() != self.elsewhere.shown.as_deref() {
            self.emit_devices();
        }
        if self.handoff_entry().is_some() && !running {
            // Готовимся продолжить чужую музыку: лишнее `state` сейчас отложило бы сообщение о первом звуке, и оба
            // устройства звучали бы вместе дольше.
            return;
        }
        let share = Share {
            entry: entry.as_ref().map(|e| e.entry_id),
            status,
            speed: self.speed,
            volume: if self.muted { 0.0 } else { self.volume },
            started,
        };
        if self.devices.commands_tick(now) {
            self.emit_devices();
        }
        if !self.devices.share_due(&share, position, now) {
            return;
        }
        let duration = if preparing { None } else { self.duration_ms };
        let track = entry.and_then(|e| self.shared_track(e.recording_id, duration));
        self.devices.share(share, position, track, now);
    }

    pub(super) fn shared_track(&self, recording: RecordingId, duration_ms: Option<u64>) -> Option<SharedTrack> {
        let row = match self.db.sync_recording(recording) {
            Ok(row) => row?,
            Err(e) => {
                log::warn!("устройства: трек не описан: {e}");
                return None;
            }
        };
        let t = row.track;
        Some(SharedTrack {
            uid: Some(row.uid),
            provider: t.provider,
            external_id: t.external_id,
            isrc: t.isrc,
            title: t.title,
            artist: t.artist,
            album: Some(t.album).filter(|a| !a.is_empty()),
            duration_ms: duration_ms.or(t.duration_ms.map(u64::from)),
            // Адрес обложки ПК не хранит.
            cover_url: None,
        })
    }
}
