//! Синхронизация коллекции в ядре: запуск циклов, применение ответов, обновление экранов.
//! Логика обмена и применения строк — `crate::sync`.

use std::thread;
use std::time::{Duration, Instant};

use core_model::*;

use super::{Core, Msg};
use crate::substitute::{Substitute, find_substitute};
use crate::sync::SyncMsg;

/// Пауза между поисками копий (поиск идёт по всем сетевым источникам).
const COPY_PAUSE: Duration = Duration::from_secs(3);
/// Когда искать нечего или источников нет — проверять реже.
const COPY_IDLE: Duration = Duration::from_secs(120);
/// Не найденную копию ищем снова не раньше чем через неделю.
const COPY_RETRY_MS: i64 = 7 * 24 * 3600 * 1000;

/// Состояние поиска копий.
#[derive(Default)]
pub(super) struct CopySearch {
    busy: bool,
    next_at: Option<Instant>,
}

/// Ответ рабочего потока поиска копии.
pub(super) struct CopyMsg {
    recording: RecordingId,
    found: Option<Substitute>,
}

impl Core {
    /// Состояние аккаунта вместе с синхронизацией — в настройки.
    pub(super) fn emit_account_state(&self) {
        let mut status = self.account.status();
        status.sync = self.sync.status();
        self.emit(CoreEvent::Account(status));
    }

    /// Запустить цикл синхронизации, если пора (вызывается при каждом событии и по тишине).
    pub(super) fn sync_tick(&mut self) {
        let token = self.account.access_token().map(str::to_owned);
        let user = self.account.user_id().map(str::to_owned);
        if self.sync.tick(&self.db, token.as_deref(), user.as_deref(), self.devices.is_live()) {
            self.emit_account_state();
        }
    }

    /// Ответ рабочего потока синхронизации.
    pub(super) fn finish_sync(&mut self, msg: SyncMsg) {
        let after = self.sync.on_msg(&mut self.db, msg);
        if after.pushed {
            self.devices.announce_change();
        }
        if after.refresh_token {
            self.account.force_refresh();
        }
        if after.settings_changed {
            self.reload_synced_settings();
        }
        self.shared_changed(&after);
        if !after.saved.is_empty() {
            self.apply_synced_releases(after.saved);
        }
        if after.changed {
            // Пришло с других устройств: плейлисты, избранное, история.
            self.lists_dirty = true;
            // Среди пришедшего могут быть записи без копии: искать сразу, а не через паузу простоя.
            self.copy_search.next_at = None;
            self.flush_library_lists(true);
            match self.playlists.open {
                Some(id) => self.playlist_changed(id),
                None => self.send_playlists(),
            }
        }
        self.emit_account_state();
    }

    /// Пришли настройки с другого устройства: применить их так же, как будто их поменяли здесь
    /// (те же обработчики, тот же формат значений — поэтому они не уходят обратно), и обновить экран.
    fn reload_synced_settings(&mut self) {
        let setting = |db: &storage::Db, key: &str| db.get_setting(key).ok().flatten();
        if let Some(eq) = setting(&self.db, "playback.eq").and_then(|v| Equalizer::from_setting(&v))
            && eq != self.equalizer
        {
            self.handle_ui(UiCommand::SetEqualizer { eq });
        }
        let mode = setting(&self.db, "playback.rg_mode").and_then(|v| ReplayGainMode::from_setting(&v));
        let preamp = setting(&self.db, "playback.rg_preamp_db").and_then(|v| super::parse_preamp_db(&v));
        let (mode, preamp_db) = (mode.unwrap_or(self.replay_gain_mode), preamp.unwrap_or(self.replay_gain_preamp_db));
        if mode != self.replay_gain_mode || preamp_db != self.replay_gain_preamp_db {
            self.handle_ui(UiCommand::SetReplayGain { mode, preamp_db });
        }
        if let Some(speed) = setting(&self.db, "playback.speed").and_then(|v| v.parse::<f32>().ok())
            && super::sanitize_speed(speed) != self.speed
        {
            self.handle_ui(UiCommand::SetSpeed { speed });
        }
        if let Some(ms) = setting(&self.db, "playback.crossfade_ms").and_then(|v| v.parse::<u32>().ok())
            && ms.min(super::CROSSFADE_MAX_MS) != self.crossfade_ms
        {
            self.handle_ui(UiCommand::SetCrossfade { ms });
        }
        if let Some(on) = setting(&self.db, "metadata.online").and_then(|v| super::parse_flag(&v))
            && on != self.online_metadata
        {
            self.set_online_metadata(on);
        }
        let flag = |db: &storage::Db, key: &str, default: bool| setting(db, key).and_then(|v| super::parse_flag(&v)).unwrap_or(default);
        self.ui_prefs = UiPrefs {
            theme: setting(&self.db, "ui.theme").and_then(|v| ThemeMode::from_setting(&v)).unwrap_or(self.ui_prefs.theme),
            reduce_motion: flag(&self.db, "ui.reduce_motion", self.ui_prefs.reduce_motion),
            quick_menus: flag(&self.db, "ui.quick_menus", self.ui_prefs.quick_menus),
            quick_select: flag(&self.db, "ui.quick_select", self.ui_prefs.quick_select),
            quick_sheet: flag(&self.db, "ui.quick_sheet", self.ui_prefs.quick_sheet),
            quick_dots: flag(&self.db, "ui.quick_dots", self.ui_prefs.quick_dots),
            discord_presence: flag(&self.db, "ui.discord", self.ui_prefs.discord_presence),
            check_updates: flag(&self.db, "ui.check_updates", self.ui_prefs.check_updates),
            playlist_add_top: flag(&self.db, "ui.playlist_add_top", self.ui_prefs.playlist_add_top),
        };
        // Эквалайзер, тема, кроссфейд, ReplayGain, тексты песен — в интерфейс одним снимком.
        self.send_full_snapshot();
    }

    /// Ищет копию для следующей записи «только метаданные», пришедшей с другого устройства: так она
    /// появляется в «Избранном» и «Истории» и играет. По одной записи, с паузой.
    pub(super) fn copy_tick(&mut self) {
        let now = Instant::now();
        if self.copy_search.busy || self.copy_search.next_at.is_some_and(|t| now < t) {
            return;
        }
        self.copy_search.next_at = Some(now + COPY_IDLE);
        let sources = self.remote.substitute_sources("");
        if sources.is_empty() {
            return;
        }
        // Настоящее время (а не `self.now_ms()`, которое считает от запуска программы).
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_millis()).ok())
            .unwrap_or(0);
        let Some(recording) =
            self.db.sync_recordings_needing_copy(now_ms, COPY_RETRY_MS, 1).ok().and_then(|v| v.into_iter().next())
        else {
            return;
        };
        if let Err(e) = self.db.sync_mark_copy_tried(recording, now_ms) {
            log::warn!("поиск копии: попытка не отмечена: {e}");
            return;
        }
        let Some(meta) = self.db.recording_meta(recording).ok().flatten() else { return };
        let tx = self.self_tx.clone();
        let spawned = thread::Builder::new().name("sync-copy".into()).spawn(move || {
            let found = find_substitute(&sources, &meta.title, &meta.artist, meta.duration_ms);
            let _ = tx.send(Msg::CopyFound(CopyMsg { recording, found }));
        });
        match spawned {
            Ok(_) => {
                self.copy_search.busy = true;
                self.copy_search.next_at = Some(now + COPY_PAUSE);
            }
            Err(e) => log::warn!("поиск копии не запущен: {e}"),
        }
    }

    pub(super) fn finish_copy(&mut self, msg: CopyMsg) {
        self.copy_search.busy = false;
        let Some(sub) = msg.found else {
            log::info!("поиск копии: для {:?} ничего не нашлось", msg.recording);
            return;
        };
        let provider = sub.provider_name.clone();
        match self.remote.attach_remote(&mut self.db, msg.recording, sub.track, sub.provider_id, sub.provider_name) {
            Ok(candidate) => {
                log::info!("поиск копии: {:?} — копия {candidate:?} из {provider}", msg.recording);
                // Тот же трек уже сохранён под другой записью: копия осталась у неё, строки переводим туда.
                if let Ok(Some(owner)) = self.db.recording_for_candidate(candidate)
                    && owner != msg.recording
                    && let Err(e) = self.db.relink_playlist_items(msg.recording, owner, candidate)
                {
                    log::warn!("поиск копии: строки плейлистов не переведены: {e}");
                }
                self.lists_dirty = true;
                self.flush_library_lists(true);
                if let Some(id) = self.playlists.open {
                    self.playlist_changed(id);
                }
            }
            Err(e) => log::warn!("поиск копии: копия не сохранена: {e}"),
        }
    }
}
