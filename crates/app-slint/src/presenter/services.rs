//! Версия 1.5: проверка обновлений (GitHub Releases) и статус в Discord.

use core_model::i18n::{tr, trf};
use core_model::*;

use super::Presenter;
use crate::discord::{NowPlaying, Party, Presence};
use crate::media_controls::TrackMeta;
use crate::updater::{self, Release};
use crate::{AppWindow, with_presenter};

#[derive(Default)]
pub(super) struct ServicesState {
    /// Поток Rich Presence (`None` — выключено или нет ID приложения).
    discord: Option<Presence>,
    /// Найденная новая версия.
    release: Option<Release>,
    /// Идёт проверка или загрузка.
    busy: bool,
    /// Автоматическая проверка при запуске уже была.
    auto_checked: bool,
}

/// Выполнить в UI-потоке с презентером (из фонового потока).
fn in_ui(f: impl FnOnce(&mut Presenter, &AppWindow) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        with_presenter(move |p| {
            if let Some(ui) = p.ui() {
                f(p, &ui);
            }
        });
    });
}

impl Presenter {
    /// Применить сохранённые настройки сервисов (из `FullSnapshot`).
    pub(super) fn apply_service_prefs(&mut self, ui: &AppWindow, prefs: UiPrefs) {
        ui.set_app_version(updater::display_version(updater::CURRENT).into());
        ui.set_discord_available(crate::discord::available());
        ui.set_discord_presence(prefs.discord_presence);
        ui.set_check_updates(prefs.check_updates);
        ui.set_playlist_add_top(prefs.playlist_add_top);
        self.set_discord(prefs.discord_presence);
        if prefs.check_updates && !self.services.auto_checked {
            self.services.auto_checked = true;
            self.check_updates_now(false);
        }
    }

    fn set_discord(&mut self, on: bool) {
        if on && self.services.discord.is_none() {
            self.services.discord = Presence::start(|code| in_ui(move |p, _| p.join_room(code)));
            if self.services.discord.is_some() {
                let meta = self.media_track();
                self.sync_discord(&meta);
            }
        } else if !on {
            self.services.discord = None; // Drop убирает статус и закрывает соединение
        }
    }

    pub(super) fn discord_active(&self) -> bool {
        self.services.discord.is_some()
    }

    pub fn discord_presence_changed(&mut self, on: bool) {
        self.set_discord(on);
        self.send_ui_prefs();
    }

    pub fn check_updates_changed(&mut self, _on: bool) {
        self.send_ui_prefs();
    }

    pub fn playlist_add_top_changed(&mut self, _on: bool) {
        self.send_ui_prefs();
    }

    /// Передать Discord текущий трек (вызывается вместе с обновлением SMTC).
    pub(super) fn sync_discord(&mut self, meta: &Option<TrackMeta>) {
        if self.services.discord.is_none() {
            return;
        }
        let cover_lookup = self.ui().is_some_and(|ui| ui.get_online_metadata());
        // страница сетевой копии (YouTube, SoundCloud…): по ней тоже ищется обложка
        let page_url = self.active_candidate_id().and_then(|cand| {
            self.active_recording
                .and_then(|r| self.details.get(&r.0))
                .and_then(|cs| cs.iter().find(|c| c.candidate_id == cand))
                .or_else(|| self.details.values().flatten().find(|c| c.candidate_id == cand))
                .and_then(|c| c.external_url.clone())
                .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
        });
        // Статус — о том, что играет здесь: музыка другого устройства в него не попадает.
        let now = self.playback.as_ref().filter(|_| self.other.is_none()).and_then(|p| {
            match p.status {
                PlaybackStatus::Playing => {}
                // подготовка следующего трека: прежний статус не трогаем
                PlaybackStatus::PreparingPending => return Some(None),
                // на паузе статус убираем: без полосы времени Discord сам считал бы, сколько «слушают»
                PlaybackStatus::Paused | PlaybackStatus::Stopped | PlaybackStatus::Error => return None,
            }
            let meta = meta.as_ref()?;
            Some(Some(NowPlaying {
                title: meta.title.clone(),
                artist: meta.artist.clone(),
                album: meta.album.clone(),
                position_ms: self.live_position_ms(),
                duration_ms: meta.duration.map(|d| d.as_millis() as u64),
                speed: p.speed,
                cover_lookup,
                page_url: page_url.clone(),
                // друзья в Discord увидят «Присоединиться»
                party: (!self.room.code.is_empty() && self.room.online)
                    .then(|| Party { code: self.room.code.clone(), size: self.room.members.len().max(1) }),
            }))
        });
        let now = match now {
            Some(None) => return,
            Some(Some(n)) => Some(n),
            None => None,
        };
        if let Some(d) = self.services.discord.as_mut() {
            d.update(now);
        }
    }

    /// «Проверить обновления». `manual` — нажали сами: показываем и «у вас последняя версия».
    pub fn check_updates_now(&mut self, manual: bool) {
        if self.services.busy {
            return;
        }
        self.services.busy = true;
        if let Some(ui) = self.ui() {
            ui.set_update_busy(true);
            ui.set_update_status(tr("Проверяем обновления…").into());
        }
        std::thread::spawn(move || {
            let result = updater::check();
            in_ui(move |p, ui| p.update_checked(ui, result, manual));
        });
    }

    pub(super) fn update_checked(&mut self, ui: &AppWindow, result: Result<Option<Release>, String>, manual: bool) {
        self.services.busy = false;
        ui.set_update_busy(false);
        self.lang.update = Some((result.clone(), manual));
        match result {
            Ok(Some(r)) => {
                ui.set_update_version(r.version.clone().into());
                ui.set_update_status(trf("Вышла версия {}", &[&r.version]).into());
                ui.set_update_banner(true);
                self.services.release = Some(r);
            }
            Ok(None) => {
                ui.set_update_version("".into());
                ui.set_update_status(if manual { tr("У вас последняя версия").into() } else { "".into() });
            }
            Err(e) => {
                log::info!("проверка обновлений: {e}");
                ui.set_update_status(if manual { trf("Не удалось проверить: {}", &[&e]).into() } else { "".into() });
            }
        }
    }

    /// «Что нового» — страница выпуска.
    pub fn open_update_notes(&self) {
        let url = self.services.release.as_ref().map_or(updater::RELEASES_PAGE, |r| r.page_url.as_str());
        let _ = webbrowser::open(url);
    }

    pub fn dismiss_update_banner(&self) {
        if let Some(ui) = self.ui() {
            ui.set_update_banner(false);
        }
    }

    /// «Обновить»: скачать установщик, закрыть плеер и запустить установку.
    /// Если плеер не из установщика (сборка из исходников) или в выпуске нет установщика —
    /// открываем страницу выпуска.
    pub fn install_update(&mut self) {
        if self.services.busy {
            return;
        }
        let Some(release) = self.services.release.clone() else { return };
        let (Some(asset), Some(dir)) = (release.installer.clone(), updater::install_dir()) else {
            self.open_update_notes();
            return;
        };
        self.services.busy = true;
        if let Some(ui) = self.ui() {
            ui.set_update_busy(true);
            ui.set_update_progress(0.0);
            ui.set_update_status(trf("Загрузка версии {}…", &[&release.version]).into());
        }
        std::thread::spawn(move || {
            let progress = |f: f32| {
                in_ui(move |_, ui| ui.set_update_progress(f));
            };
            // не чаще ~раза в процент
            let last = std::cell::Cell::new(-1i32);
            let result = updater::download(&asset, &|f| {
                let pct = (f * 100.0) as i32;
                if pct != last.get() {
                    last.set(pct);
                    progress(f);
                }
            });
            in_ui(move |p, ui| p.update_downloaded(ui, result, dir));
        });
    }

    fn update_downloaded(&mut self, ui: &AppWindow, result: Result<std::path::PathBuf, String>, dir: std::path::PathBuf) {
        self.services.busy = false;
        ui.set_update_busy(false);
        ui.set_update_progress(-1.0);
        match result {
            Ok(installer) => {
                ui.set_update_status(tr("Устанавливаем…").into());
                updater::set_pending(installer, dir);
                // Плеер закрывается как обычно (состояние сохраняется), установщик запускается в
                // конце `main` и потом снова открывает ZeroDB.
                let _ = slint::quit_event_loop();
            }
            Err(e) => {
                ui.set_update_status(trf("Не удалось скачать обновление: {}", &[&e]).into());
            }
        }
    }
}
