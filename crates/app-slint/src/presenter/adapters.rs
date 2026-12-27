//! Внешние адаптеры и аккаунты: списки настроек, чипы поиска сервисов.

use std::rc::Rc;

use core_model::i18n::{tr, trf, trn};
use core_model::*;
use slint::{Model, ModelRc, VecModel};

use super::Presenter;
use crate::{AccountData, AdapterData, AppWindow, CollectionData, ImportServiceData, ServiceChipData};

/// Первый номер фильтра поиска для чипов сервисов адаптеров.
pub(super) const SERVICE_FILTER_BASE: i32 = 100;

pub(super) struct AdaptersState {
    adapters: Rc<VecModel<AdapterData>>,
    accounts: Rc<VecModel<AccountData>>,
    chips: Rc<VecModel<ServiceChipData>>,
    /// Источник поиска для каждого чипа (порядок модели `chips`).
    chip_providers: Vec<ProviderId>,
    /// Импорт из сервисов: сервисы с плейлистами и лайки/плейлисты выбранного.
    import_services: Rc<VecModel<ImportServiceData>>,
    collections: Rc<VecModel<CollectionData>>,
    /// Идёт импорт лайков (выбрана строка «Лайки»/«Понравившиеся»): после него предложить «Избранное».
    pending_likes: bool,
}

impl AdaptersState {
    pub(super) fn new(ui: &AppWindow) -> Self {
        let s = Self {
            adapters: Rc::new(VecModel::default()),
            accounts: Rc::new(VecModel::default()),
            chips: Rc::new(VecModel::default()),
            chip_providers: Vec::new(),
            import_services: Rc::new(VecModel::default()),
            collections: Rc::new(VecModel::default()),
            pending_likes: false,
        };
        ui.set_svc_import_services(ModelRc::from(s.import_services.clone()));
        ui.set_svc_import_collections(ModelRc::from(s.collections.clone()));
        ui.set_adapters(ModelRc::from(s.adapters.clone()));
        ui.set_accounts(ModelRc::from(s.accounts.clone()));
        ui.set_service_chips(ModelRc::from(s.chips.clone()));
        s
    }

    /// Источник поиска для фильтра `filter` (чип сервиса), если это чип сервиса.
    pub(super) fn provider_for_filter(&self, filter: i32) -> Option<ProviderId> {
        let i = usize::try_from(filter - SERVICE_FILTER_BASE).ok()?;
        self.chip_providers.get(i).cloned()
    }
}

impl Presenter {
    pub(super) fn set_adapters(&mut self, ui: &AppWindow, rows: Vec<AdapterRow>) {
        let adapters: Vec<AdapterData> = rows
            .iter()
            .map(|a| {
                let (status, kind) = match (&a.error, a.checking) {
                    (_, true) => (tr("Проверка…"), 3),
                    (Some(e), _) => (trf("Ошибка: {}", &[&e]), 4),
                    (None, _) if a.services.is_empty() => (tr("Нет сервисов"), 0),
                    _ => (tr("Работает"), 2),
                };
                AdapterData {
                    id: a.adapter_id.clone().into(),
                    name: if a.version.is_empty() { a.name.clone() } else { format!("{} {}", a.name, a.version) }.into(),
                    path: a.path.clone().into(),
                    status: status.into(),
                    status_kind: kind,
                    services: a.services.iter().map(|s| s.title.as_str()).collect::<Vec<_>>().join(", ").into(),
                }
            })
            .collect();
        let accounts: Vec<AccountData> = rows
            .iter()
            .flat_map(|a| a.services.iter().filter(|s| s.has_account).map(move |s| (a, s)))
            .map(|(a, s)| {
                let (state, status, error) = match &s.account {
                    AccountState::Unknown => (0, tr("Проверка…"), String::new()),
                    AccountState::NotConnected => (1, tr("Не подключён"), String::new()),
                    AccountState::Connecting => (2, tr("Вход…"), String::new()),
                    AccountState::Connected => (3, tr("Подключён"), String::new()),
                    AccountState::Expired => (4, tr("Сессия истекла"), String::new()),
                    AccountState::Error(e) => (5, tr("Ошибка"), e.clone()),
                };
                AccountData {
                    adapter_id: a.adapter_id.clone().into(),
                    service: s.service.clone().into(),
                    title: s.title.clone().into(),
                    via: trf("через адаптер «{}»", &[&a.name]).into(),
                    state,
                    status: status.into(),
                    display_name: s.display_name.clone().unwrap_or_default().into(),
                    error: error.into(),
                }
            })
            .collect();
        // Чипы поиска — все сервисы адаптеров (они же ищутся и в «Все»).
        let services: Vec<(ProviderId, String)> = rows
            .iter()
            .filter(|a| a.error.is_none())
            .flat_map(|a| a.services.iter().map(|s| (s.provider_id.clone(), s.title.clone())))
            .collect();
        let providers: Vec<ProviderId> = services.iter().map(|(p, _)| p.clone()).collect();
        if providers != self.adapters.chip_providers {
            // Выбранный чип сервиса, который исчез, — назад на «Все».
            if self.search_filter >= SERVICE_FILTER_BASE {
                let current = self.adapters.provider_for_filter(self.search_filter);
                let new_index = current.and_then(|c| providers.iter().position(|p| *p == c));
                self.search_filter = new_index.map_or(0, |i| SERVICE_FILTER_BASE + i as i32);
                ui.set_search_filter(self.search_filter);
            }
            self.adapters.chips.set_vec(
                services
                    .iter()
                    .enumerate()
                    .map(|(i, (_, t))| ServiceChipData { title: t.clone().into(), filter: SERVICE_FILTER_BASE + i as i32 })
                    .collect::<Vec<_>>(),
            );
            self.adapters.chip_providers = providers;
        }
        self.adapters.adapters.set_vec(adapters);
        self.adapters.accounts.set_vec(accounts);
        // Сервисы для импорта плейлистов (протокол 1.2).
        let import: Vec<ImportServiceData> = rows
            .iter()
            .filter(|a| a.error.is_none())
            .flat_map(|a| {
                a.services.iter().filter(|s| s.playlists).map(move |s| ImportServiceData {
                    adapter_id: a.adapter_id.clone().into(),
                    service: s.service.clone().into(),
                    title: s.title.clone().into(),
                    collections: s.collections,
                    connected: s.account == AccountState::Connected,
                })
            })
            .collect();
        self.adapters.import_services.set_vec(import);
    }

    fn import_service(&self, ui: &AppWindow) -> Option<ImportServiceData> {
        let i = usize::try_from(ui.get_svc_import_selected()).ok()?;
        self.adapters.import_services.row_data(i)
    }

    /// Окно импорта открыто или выбран другой сервис: запросить лайки и плейлисты аккаунта.
    pub fn svc_import_select(&mut self, index: i32) {
        let Some(ui) = self.ui() else { return };
        if index >= 0 {
            ui.set_svc_import_selected(index);
        }
        ui.set_svc_import_error("".into());
        if !ui.get_svc_import_busy() {
            ui.set_svc_import_status("".into());
        }
        self.adapters.collections.set_vec(Vec::new());
        let Some(s) = self.import_service(&ui) else { return };
        if s.collections && s.connected {
            ui.set_svc_import_loading(true);
            self.send_adapters(AdapterCommand::Collections {
                adapter_id: s.adapter_id.to_string(),
                service: s.service.to_string(),
            });
        } else {
            ui.set_svc_import_loading(false);
        }
    }

    pub fn svc_import_opened(&mut self) {
        if let Some(ui) = self.ui() {
            let n = self.adapters.import_services.row_count() as i32;
            if ui.get_svc_import_selected() >= n {
                ui.set_svc_import_selected(0);
            }
        }
        self.svc_import_select(-1);
    }

    pub fn svc_import_start(&mut self, id_or_url: String) {
        let Some(ui) = self.ui() else { return };
        let Some(s) = self.import_service(&ui) else { return };
        if id_or_url.trim().is_empty() {
            return;
        }
        ui.set_svc_import_error("".into());
        self.adapters.pending_likes = self.adapters.collections.iter().any(|c| c.likes && c.id.as_str() == id_or_url);
        self.send_adapters(AdapterCommand::ImportPlaylist {
            adapter_id: s.adapter_id.to_string(),
            service: s.service.to_string(),
            id_or_url,
            title: String::new(),
        });
    }

    pub(super) fn svc_import_collections(
        &mut self,
        ui: &AppWindow,
        adapter_id: &str,
        service: &str,
        result: Result<Vec<CollectionRow>, String>,
    ) {
        let Some(s) = self.import_service(ui) else { return };
        if s.adapter_id != adapter_id || s.service != service {
            return; // ответ для другого сервиса
        }
        ui.set_svc_import_loading(false);
        match result {
            Ok(list) => {
                let rows: Vec<CollectionData> = list
                    .into_iter()
                    .map(|c| CollectionData {
                        id: c.id.into(),
                        title: match c.title.as_str() {
                            "Лайки" => tr("Лайки"),
                            "Понравившиеся" => tr("Понравившиеся"),
                            _ => c.title,
                        }
                        .into(),
                        likes: c.likes,
                        count_text: c.count.map(|n| trn(n as i64, "{n} трек", "{n} трека", "{n} треков")).unwrap_or_default().into(),
                    })
                    .collect();
                if rows.is_empty() {
                    ui.set_svc_import_status(tr("В аккаунте нет плейлистов.").into());
                }
                self.adapters.collections.set_vec(rows);
            }
            Err(e) => ui.set_svc_import_error(e.into()),
        }
    }

    pub(super) fn svc_import_state(&mut self, ui: &AppWindow, state: AdapterImportState) {
        match state {
            AdapterImportState::Started => {
                ui.set_svc_import_busy(true);
                ui.set_svc_import_error("".into());
                ui.set_svc_import_status(tr("Загружаю плейлист… большие плейлисты — до двух минут.").into());
            }
            AdapterImportState::Done { playlist_id, title, count } => {
                ui.set_svc_import_busy(false);
                ui.set_svc_import_status("".into());
                ui.set_svc_import_link("".into());
                ui.set_svc_import_open(false);
                // просмотр уже открыт (`PreviewOpened`): треки пришли
                self.preview_loaded(ui, playlist_id, None);
                let likes = std::mem::take(&mut self.adapters.pending_likes) || super::playlists::looks_like_likes(&title);
                if likes && count > 0 {
                    self.offer_favorites(ui, playlist_id, count);
                }
            }
            AdapterImportState::Failed { message } => {
                self.adapters.pending_likes = false;
                ui.set_svc_import_busy(false);
                ui.set_svc_import_status("".into());
                ui.set_svc_import_error(trf("Не получилось: {}", &[&message]).into());
                if let Some(id) = self.loading_preview(ui) {
                    self.preview_loaded(ui, id, Some(trf("Не получилось: {}", &[&message])));
                }
            }
        }
    }

    fn send_adapters(&self, cmd: AdapterCommand) {
        self.core.send(UiCommand::Adapters(cmd));
    }

    pub fn adapter_install(&self, path: String) {
        self.send_adapters(AdapterCommand::Install { path });
    }

    pub fn adapter_remove(&self, adapter_id: String) {
        self.send_adapters(AdapterCommand::Remove { adapter_id });
    }

    pub fn adapter_refresh(&self, adapter_id: String) {
        self.send_adapters(AdapterCommand::Refresh { adapter_id });
    }

    pub fn account_connect(&self, adapter_id: String, service: String) {
        self.send_adapters(AdapterCommand::Connect { adapter_id, service, profile: None });
    }

    /// Вход в SoundCloud: профиль (ссылка или имя) из диалога в Настройках (протокол 1.3).
    pub fn account_connect_profile(&self, adapter_id: String, service: String, profile: String) {
        let profile = profile.trim().to_owned();
        self.send_adapters(AdapterCommand::Connect { adapter_id, service, profile: Some(profile) });
    }

    pub fn account_cancel(&self, adapter_id: String, service: String) {
        self.send_adapters(AdapterCommand::CancelConnect { adapter_id, service });
    }

    pub fn account_disconnect(&self, adapter_id: String, service: String) {
        self.send_adapters(AdapterCommand::Disconnect { adapter_id, service });
    }
}
