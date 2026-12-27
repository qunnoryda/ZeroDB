//! Внешние адаптеры (`docs/adapters.md`) и аккаунты в них.
//!
//! Список установленных адаптеров хранится в `kv_settings` (`adapters.list`: id и путь к файлу).
//! Вызовы адаптеров — в отдельных потоках (процесс на вызов, `adapter-host`), ответы приходят в
//! поток ядра как [`AdapterMsg`]. Каждый сервис адаптера с поиском — источник [`ActiveSource`]
//! с `ProviderId::ExternalAdapter { adapter_id: "<адаптер>/<сервис>" }`.

use core_model::i18n::{tr, trf};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use adapter_host::{AccountStatus, Adapter, AdapterError, AdapterTrack, Capabilities, CollectionKind, PlaylistDump};
use core_model::stream::StreamLayout;
use core_model::*;
use serde::{Deserialize, Serialize};
use sources::{Actions, DownloadSpec, License, ProviderKind, RemoteTrack, Source, SourceError};
use storage::Db;

use crate::sources_cfg::ActiveSource;

const KV_ADAPTERS: &str = "adapters.list";
/// Пользователь удалил адаптер из установщика: время изменения его файла (пока файл тот же —
/// заново не добавляем; после переустановки с галочкой — добавляем).
const KV_BUNDLED_DISMISSED: &str = "adapters.bundled_dismissed";

/// Адаптер YouTube/SoundCloud, который кладёт установщик: `<папка exe>\adapters\ytdlp\zerodb-ytdlp.exe`.
pub fn bundled_adapter_path() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let p = exe.parent()?.join("adapters").join("ytdlp").join("zerodb-ytdlp.exe");
    p.is_file().then_some(p)
}

fn mtime_key(path: &Path) -> String {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or_else(String::new, |d| d.as_secs().to_string())
}

/// Добавляет адаптер из установщика в список (или подменяет им личный скрипт `zerodb_ytdlp.py`,
/// сохраняя id — тогда чипы и записи поиска не меняются). Возвращает, изменился ли список.
fn merge_bundled(stored: &mut Vec<Stored>, bundled: &Path, dismissed: Option<&str>) -> bool {
    let path = bundled.display().to_string();
    // Тот же адаптер из другой папки (переустановка, пробная сборка). Файла там уже нет — запись мёртвая:
    // первая переезжает на нынешний файл, сохраняя id, остальные убираются. Файл есть — второй не нужен.
    let same_program = |s: &Stored| Path::new(&s.path).file_name().is_some_and(|n| bundled.file_name() == Some(n));
    let mut kept = stored.iter().any(|s| same_program(s) && Path::new(&s.path).is_file());
    let mut changed = false;
    stored.retain_mut(|s| {
        if !same_program(s) || Path::new(&s.path).is_file() {
            return true;
        }
        changed = true;
        if kept {
            return false;
        }
        kept = true;
        s.path.clone_from(&path);
        true
    });
    if kept {
        return changed;
    }
    if let Some(s) = stored.iter_mut().find(|s| file_stem(&s.path).eq_ignore_ascii_case("zerodb_ytdlp")) {
        s.path = path;
        return true;
    }
    if dismissed == Some(mtime_key(bundled).as_str()) {
        return false;
    }
    let mut id = adapter_id_from(&path);
    let base = id.clone();
    let mut n = 2;
    while stored.iter().any(|s| s.id == id) {
        id = format!("{base}-{n}");
        n += 1;
    }
    stored.push(Stored { id, path });
    true
}

/// Ответ потока вызова адаптера.
#[derive(Debug)]
pub enum AdapterMsg {
    Caps { adapter_id: String, result: Result<Capabilities, String> },
    Account { adapter_id: String, service: String, result: Result<AccountStatus, AccountFailure> },
    Collections { adapter_id: String, service: String, result: Result<Vec<CollectionRow>, String> },
    /// Плейлист сервиса получен: ядро сохраняет треки и создаёт плейлист (`service.rs`).
    Playlist { adapter_id: String, service: String, id_or_url: String, result: Result<PlaylistDump, String> },
}

/// Ошибка вызова аккаунта: «нужен вход» отличается от прочих.
#[derive(Debug)]
pub enum AccountFailure {
    NeedsLogin,
    Cancelled,
    Other(String),
}

impl From<AdapterError> for AccountFailure {
    fn from(e: AdapterError) -> Self {
        if e.needs_login() {
            AccountFailure::NeedsLogin
        } else if matches!(e, AdapterError::Cancelled) {
            AccountFailure::Cancelled
        } else {
            AccountFailure::Other(e.to_string())
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Stored {
    id: String,
    path: String,
}

struct Installed {
    id: String,
    path: String,
    adapter: Arc<Adapter>,
    caps: Option<Capabilities>,
    error: Option<String>,
    checking: bool,
    accounts: HashMap<String, (AccountState, Option<String>)>,
}

/// Адаптеры и их аккаунты. Живёт в потоке ядра.
pub struct AdaptersRuntime {
    list: Vec<Installed>,
    connecting: HashMap<(String, String), Arc<AtomicBool>>,
    /// Идущие запросы плейлистов: (адаптер, сервис, ссылка) → флаг отмены.
    playlist_loads: HashMap<(String, String, String), Arc<AtomicBool>>,
    post: Arc<dyn Fn(AdapterMsg) + Send + Sync>,
}

impl AdaptersRuntime {
    /// Читает список и запускает опрос возможностей каждого адаптера.
    pub fn new(db: &Db, post: Box<dyn Fn(AdapterMsg) + Send + Sync>) -> Self {
        let stored: Vec<Stored> = match db.get_setting(KV_ADAPTERS) {
            Ok(Some(raw)) => serde_json::from_str(&raw).unwrap_or_else(|e| {
                log::warn!("список адаптеров испорчен: {e}");
                Vec::new()
            }),
            Ok(None) => Vec::new(),
            Err(e) => {
                log::warn!("список адаптеров не прочитан: {e}");
                Vec::new()
            }
        };
        let mut stored = stored;
        if let Some(bundled) = bundled_adapter_path() {
            let dismissed = db.get_setting(KV_BUNDLED_DISMISSED).ok().flatten();
            if merge_bundled(&mut stored, &bundled, dismissed.as_deref()) {
                log::info!("адаптер из установщика: {}", bundled.display());
                if let Ok(raw) = serde_json::to_string(&stored) {
                    let _ = db.set_setting(KV_ADAPTERS, &raw);
                }
            }
        }
        let mut rt = Self { list: Vec::new(), connecting: HashMap::new(), playlist_loads: HashMap::new(), post: Arc::from(post) };
        for s in stored {
            rt.list.push(installed(s.id, s.path));
        }
        let ids: Vec<String> = rt.list.iter().map(|a| a.id.clone()).collect();
        for id in ids {
            rt.probe(&id);
        }
        rt
    }

    pub fn state_event(&self) -> CoreEvent {
        CoreEvent::AdaptersState { adapters: self.rows() }
    }

    /// Хотя бы один адаптер ещё не ответил, что умеет (так бывает сразу после запуска).
    pub fn checking(&self) -> bool {
        self.list.iter().any(|a| a.checking)
    }

    /// Источники поиска: по одному на сервис с поиском у каждого ответившего адаптера.
    pub fn active(&self) -> Vec<ActiveSource> {
        let mut out = Vec::new();
        for a in &self.list {
            let Some(caps) = &a.caps else { continue };
            for s in caps.services.iter().filter(|s| s.search) {
                out.push(ActiveSource {
                    provider_id: adapter_provider_id(&a.id, &s.id),
                    name: s.title.clone(),
                    source: Arc::new(AdapterSource {
                        adapter: a.adapter.clone(),
                        service: s.id.clone(),
                    }),
                });
            }
        }
        out
    }

    /// Команда UI. Возвращает события (ошибка и/или `AdaptersState`) и признак смены источников.
    pub fn handle(&mut self, db: &Db, cmd: AdapterCommand) -> (Vec<CoreEvent>, bool) {
        let mut events = Vec::new();
        let mut sources_changed = false;
        match cmd {
            AdapterCommand::List => {}
            AdapterCommand::Install { path } => match self.install(db, &path) {
                Ok(id) => self.probe(&id),
                Err(message) => events.push(CoreEvent::Error { message }),
            },
            AdapterCommand::Remove { adapter_id } => {
                if let Some(bundled) = bundled_adapter_path()
                    && self.list.iter().any(|a| a.id == adapter_id && Path::new(&a.path) == bundled)
                {
                    let _ = db.set_setting(KV_BUNDLED_DISMISSED, &mtime_key(&bundled));
                }
                // Запросы удалённого адаптера прерываются, а не докачивают в фоне.
                if let Some(a) = self.list.iter().find(|a| a.id == adapter_id) {
                    a.adapter.close();
                }
                // Идущие импорты закрываются сразу и с понятной причиной, а не ошибкой «Отменено» из потока.
                self.playlist_loads.retain(|(id, service, _), cancel| {
                    if *id != adapter_id {
                        return true;
                    }
                    cancel.store(true, Ordering::SeqCst);
                    events.push(CoreEvent::AdapterImport {
                        adapter_id: id.clone(),
                        service: service.clone(),
                        state: AdapterImportState::Failed { message: tr("адаптер удалён").to_owned() },
                    });
                    false
                });
                let before = self.list.len();
                self.list.retain(|a| a.id != adapter_id);
                self.connecting.retain(|(id, _), cancel| {
                    if *id == adapter_id {
                        cancel.store(true, Ordering::Relaxed);
                    }
                    *id != adapter_id
                });
                if self.list.len() != before {
                    sources_changed = true;
                    if let Err(message) = self.save(db) {
                        events.push(CoreEvent::Error { message });
                    }
                }
            }
            AdapterCommand::Refresh { adapter_id } => self.probe(&adapter_id),
            AdapterCommand::Connect { adapter_id, service, profile } => self.connect(&adapter_id, &service, profile),
            AdapterCommand::CancelConnect { adapter_id, service } => {
                if let Some(cancel) = self.connecting.remove(&(adapter_id.clone(), service.clone())) {
                    cancel.store(true, Ordering::Relaxed);
                }
                self.set_account(&adapter_id, &service, AccountState::NotConnected, None);
            }
            AdapterCommand::Disconnect { adapter_id, service } => self.disconnect(&adapter_id, &service),
            AdapterCommand::Collections { adapter_id, service } => {
                let Some(adapter) = self.adapter(&adapter_id) else { return (events, false) };
                let post = self.post.clone();
                spawn("adapter-collections", move || {
                    let result = adapter
                        .collections(&service)
                        .map(|list| {
                            list.into_iter()
                                .map(|c| CollectionRow {
                                    id: c.id,
                                    title: c.title,
                                    likes: matches!(c.kind, CollectionKind::Likes),
                                    count: c.count,
                                })
                                .collect()
                        })
                        .map_err(|e| if e.needs_login() { tr("Нужен вход в аккаунт (Настройки → Аккаунты)").to_owned() } else { e.to_string() });
                    post(AdapterMsg::Collections { adapter_id, service, result });
                });
                return (events, false);
            }
            AdapterCommand::ImportPlaylist { adapter_id, service, id_or_url, .. } => {
                let Some(adapter) = self.adapter(&adapter_id) else { return (events, false) };
                events.push(CoreEvent::AdapterImport {
                    adapter_id: adapter_id.clone(),
                    service: service.clone(),
                    state: AdapterImportState::Started,
                });
                let post = self.post.clone();
                let cancel = Arc::new(AtomicBool::new(false));
                let key = (adapter_id.clone(), service.clone(), id_or_url.clone());
                if let Some(old) = self.playlist_loads.insert(key, cancel.clone()) {
                    old.store(true, Ordering::SeqCst);
                }
                spawn("adapter-playlist", move || {
                    let result =
                        adapter.playlist(&service, id_or_url.trim(), Some(&cancel)).map_err(|e| e.to_string());
                    // Просмотр закрыли: ответ не должен достаться новому просмотру той же ссылки.
                    if cancel.load(Ordering::SeqCst) {
                        return;
                    }
                    post(AdapterMsg::Playlist { adapter_id, service, id_or_url, result });
                });
                return (events, false);
            }
        }
        events.push(self.state_event());
        (events, sources_changed)
    }

    /// Плейлист больше не нужен (просмотр закрыли): запрос к адаптеру прерывается.
    pub fn cancel_playlist(&mut self, adapter_id: &str, service: &str, id_or_url: &str) {
        let key = (adapter_id.to_owned(), service.to_owned(), id_or_url.to_owned());
        if let Some(cancel) = self.playlist_loads.remove(&key) {
            cancel.store(true, Ordering::SeqCst);
        }
    }

    /// Ответ потока вызова. Возвращает события и признак смены источников.
    pub fn on_msg(&mut self, msg: AdapterMsg) -> (Vec<CoreEvent>, bool) {
        let mut sources_changed = false;
        match msg {
            AdapterMsg::Collections { adapter_id, service, result } => {
                return (vec![CoreEvent::AdapterCollections { adapter_id, service, result }], false);
            }
            // Сохранение треков делает `service.rs` до вызова `on_msg`.
            AdapterMsg::Playlist { .. } => return (Vec::new(), false),
            AdapterMsg::Caps { adapter_id, result } => {
                let Some(a) = self.list.iter_mut().find(|a| a.id == adapter_id) else { return (Vec::new(), false) };
                a.checking = false;
                match result {
                    Ok(caps) => {
                        a.error = None;
                        let accounts: Vec<String> =
                            caps.services.iter().filter(|s| s.account).map(|s| s.id.clone()).collect();
                        a.accounts.retain(|k, _| accounts.contains(k));
                        a.caps = Some(caps);
                        sources_changed = true;
                        for service in accounts {
                            self.status(&adapter_id, &service);
                        }
                    }
                    Err(message) => {
                        a.error = Some(message);
                        if a.caps.take().is_some() {
                            sources_changed = true;
                        }
                    }
                }
            }
            AdapterMsg::Account { adapter_id, service, result } => {
                self.connecting.remove(&(adapter_id.clone(), service.clone()));
                let (state, name) = match result {
                    Ok(st) if st.connected => (AccountState::Connected, st.display_name),
                    Ok(_) => (AccountState::NotConnected, None),
                    Err(AccountFailure::NeedsLogin) => (AccountState::NotConnected, None),
                    Err(AccountFailure::Cancelled) => (AccountState::NotConnected, None),
                    Err(AccountFailure::Other(m)) => (AccountState::Error(m), None),
                };
                self.set_account(&adapter_id, &service, state, name);
            }
        }
        (vec![self.state_event()], sources_changed)
    }

    /// Поиск в сервисе ответил «нужен вход»: при подключённом аккаунте — «сессия истекла».
    pub fn mark_needs_login(&mut self, pid: &ProviderId) -> Option<CoreEvent> {
        let (adapter_id, service) = split_adapter_provider(pid)?;
        let a = self.list.iter_mut().find(|a| a.id == adapter_id)?;
        let entry = a.accounts.get_mut(service)?;
        if entry.0 == AccountState::Connected {
            entry.0 = AccountState::Expired;
            return Some(self.state_event());
        }
        None
    }

    // ------------------------------------------------------------------ внутреннее

    fn rows(&self) -> Vec<AdapterRow> {
        self.list
            .iter()
            .map(|a| AdapterRow {
                adapter_id: a.id.clone(),
                name: a.caps.as_ref().map_or_else(|| file_stem(&a.path), |c| c.name.clone()),
                version: a.caps.as_ref().map(|c| c.version.clone()).unwrap_or_default(),
                path: a.path.clone(),
                services: a
                    .caps
                    .iter()
                    .flat_map(|c| c.services.iter())
                    .map(|s| {
                        let (account, display_name) = a
                            .accounts
                            .get(&s.id)
                            .cloned()
                            .unwrap_or((if s.account { AccountState::Unknown } else { AccountState::NotConnected }, None));
                        AdapterServiceRow {
                            provider_id: adapter_provider_id(&a.id, &s.id),
                            service: s.id.clone(),
                            title: s.title.clone(),
                            has_account: s.account,
                            account,
                            display_name,
                            collections: s.collections,
                            playlists: s.playlists,
                        }
                    })
                    .collect(),
                error: a.error.clone(),
                checking: a.checking,
            })
            .collect()
    }

    fn install(&mut self, db: &Db, path: &str) -> Result<String, String> {
        let p = Path::new(path);
        if !p.is_file() {
            return Err(tr("Файл адаптера не найден"));
        }
        if self.list.iter().any(|a| a.path.eq_ignore_ascii_case(path)) {
            return Err(tr("Этот адаптер уже установлен"));
        }
        let base = adapter_id_from(path);
        let mut id = base.clone();
        let mut n = 2;
        while self.list.iter().any(|a| a.id == id) {
            id = format!("{base}-{n}");
            n += 1;
        }
        self.list.push(installed(id.clone(), path.to_owned()));
        self.save(db)?;
        Ok(id)
    }

    fn save(&self, db: &Db) -> Result<(), String> {
        let stored: Vec<Stored> = self.list.iter().map(|a| Stored { id: a.id.clone(), path: a.path.clone() }).collect();
        let raw = serde_json::to_string(&stored).map_err(|e| e.to_string())?;
        db.set_setting(KV_ADAPTERS, &raw).map_err(|e| trf("Список адаптеров не сохранён: {}", &[&e]))
    }

    fn probe(&mut self, adapter_id: &str) {
        let Some(a) = self.list.iter_mut().find(|a| a.id == adapter_id) else { return };
        a.checking = true;
        let adapter = a.adapter.clone();
        let id = adapter_id.to_owned();
        let post = self.post.clone();
        spawn("adapter-caps", move || {
            let result = adapter.capabilities().map_err(|e| e.to_string());
            post(AdapterMsg::Caps { adapter_id: id, result });
        });
    }

    fn status(&mut self, adapter_id: &str, service: &str) {
        let Some(adapter) = self.adapter(adapter_id) else { return };
        let (id, svc, post) = (adapter_id.to_owned(), service.to_owned(), self.post.clone());
        spawn("adapter-account", move || {
            let result = adapter.account_status(&svc).map_err(AccountFailure::from);
            post(AdapterMsg::Account { adapter_id: id, service: svc, result });
        });
    }

    fn connect(&mut self, adapter_id: &str, service: &str, profile: Option<String>) {
        let Some(adapter) = self.adapter(adapter_id) else { return };
        let key = (adapter_id.to_owned(), service.to_owned());
        if self.connecting.contains_key(&key) {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.connecting.insert(key, cancel.clone());
        self.set_account(adapter_id, service, AccountState::Connecting, None);
        let (id, svc, post) = (adapter_id.to_owned(), service.to_owned(), self.post.clone());
        spawn("adapter-connect", move || {
            let result = adapter.account_connect(&svc, profile.as_deref(), Some(&cancel)).map_err(AccountFailure::from);
            // Отменённый вход: состояние уже выставлено командой `CancelConnect`.
            if !cancel.load(Ordering::Relaxed) {
                post(AdapterMsg::Account { adapter_id: id, service: svc, result });
            }
        });
    }

    fn disconnect(&mut self, adapter_id: &str, service: &str) {
        let Some(adapter) = self.adapter(adapter_id) else { return };
        let (id, svc, post) = (adapter_id.to_owned(), service.to_owned(), self.post.clone());
        spawn("adapter-disconnect", move || {
            let result = adapter
                .account_disconnect(&svc)
                .map(|()| AccountStatus { connected: false, display_name: None })
                .map_err(AccountFailure::from);
            post(AdapterMsg::Account { adapter_id: id, service: svc, result });
        });
    }

    fn adapter(&self, adapter_id: &str) -> Option<Arc<Adapter>> {
        self.list.iter().find(|a| a.id == adapter_id).map(|a| a.adapter.clone())
    }

    /// Сервисы адаптеров, которые умеют искать публичные плейлисты (`adapter.search_playlists`):
    /// (id адаптера, сервис, клиент).
    pub fn playlist_search_targets(&self) -> Vec<(String, String, Arc<Adapter>)> {
        self.list
            .iter()
            .filter(|a| a.error.is_none())
            .flat_map(|a| {
                let services = a.caps.as_ref().map(|c| c.services.as_slice()).unwrap_or_default();
                services
                    .iter()
                    .filter(|s| s.playlist_search)
                    .map(|s| (a.id.clone(), s.id.clone(), a.adapter.clone()))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    fn set_account(&mut self, adapter_id: &str, service: &str, state: AccountState, name: Option<String>) {
        if let Some(a) = self.list.iter_mut().find(|a| a.id == adapter_id) {
            a.accounts.insert(service.to_owned(), (state, name));
        }
    }
}

fn installed(id: String, path: String) -> Installed {
    Installed {
        adapter: Arc::new(Adapter::new(&path)),
        id,
        path,
        caps: None,
        error: None,
        checking: false,
        accounts: HashMap::new(),
    }
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    if let Err(e) = thread::Builder::new().name(name.into()).spawn(f) {
        log::warn!("поток адаптера не запущен: {e}");
    }
}

fn file_stem(path: &str) -> String {
    Path::new(path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| path.to_owned())
}

/// Идентификатор из имени файла: латиница, цифры, `-`/`_`; иначе `adapter`.
fn adapter_id_from(path: &str) -> String {
    let id: String = file_stem(path)
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    let id = id.trim_matches('-').to_owned();
    if id.is_empty() { "adapter".into() } else { id }
}

// ---------------------------------------------------------------------- источник

/// Сервис адаптера как источник поиска и загрузки.
pub struct AdapterSource {
    adapter: Arc<Adapter>,
    service: String,
}

impl AdapterSource {
    fn find(&self, query: &str, limit: usize, cancel: Option<&AtomicBool>) -> sources::Result<Vec<RemoteTrack>> {
        let tracks = self.adapter.search(&self.service, query, limit, cancel).map_err(Self::error)?;
        Ok(tracks.into_iter().take(limit).map(remote_track).collect())
    }

    fn check_allowed(t: &RemoteTrack, for_download: bool) -> sources::Result<()> {
        if for_download && !t.actions.download {
            return Err(SourceError::NotAllowed(tr("адаптер не разрешает скачивание этого трека")));
        }
        if !for_download && !t.actions.stream {
            return Err(SourceError::NotAllowed(tr("трек нельзя слушать")));
        }
        Ok(())
    }

    fn error(e: AdapterError) -> SourceError {
        if e.needs_login() {
            // `reason_for` превращает code 40 в `ReasonCode::AuthRequired`.
            SourceError::Api { provider: ProviderKind::External, code: Some(40), message: e.to_string() }
        } else {
            SourceError::Unavailable { provider: ProviderKind::External, reason: e.to_string() }
        }
    }

    /// `direct` — можно ссылку, по которой играть уже во время загрузки; иначе адаптер вправе скачать файл сам.
    fn resolve(&self, t: &RemoteTrack, direct: bool, cancel: Option<&AtomicBool>) -> sources::Result<DownloadSpec> {
        let r = self.adapter.resolve(&self.service, &t.remote_id, direct, cancel).map_err(|e| {
            if e != AdapterError::Cancelled {
                log::warn!("{}: трек {:?} не получен: {e}", self.service, t.remote_id);
            }
            Self::error(e)
        })?;
        let url = match &r.file {
            Some(f) if is_adapter_file(Path::new(f)) => format!("{ADAPTER_FILE_PREFIX}{f}"),
            Some(f) => {
                return Err(SourceError::Unavailable {
                    provider: ProviderKind::External,
                    reason: trf("адаптер отдал файл вне {}: {}", &[&adapter_files_dir().display(), &f]),
                });
            }
            None => r.url,
        };
        let layout = match (r.parts, r.range_bytes) {
            (urls, _) if !urls.is_empty() => StreamLayout::Parts { urls, duration_ms: r.duration_ms },
            (_, Some(bytes)) if bytes > 0 => StreamLayout::Ranges(bytes),
            _ => StreamLayout::Whole,
        };
        Ok(DownloadSpec {
            url,
            headers: r.headers.into_iter().collect(),
            ext: r.ext,
            expected_size: r.size,
            supports_range: false,
            layout,
        })
    }
}

impl Source for AdapterSource {
    fn kind(&self) -> ProviderKind {
        ProviderKind::External
    }

    fn search(&self, query: &str, limit: usize) -> sources::Result<Vec<RemoteTrack>> {
        self.find(query, limit, None)
    }

    fn search_cancellable(&self, query: &str, limit: usize, cancel: &AtomicBool) -> sources::Result<Vec<RemoteTrack>> {
        self.find(query, limit, Some(cancel))
    }

    fn resolve_stream(&self, t: &RemoteTrack) -> sources::Result<DownloadSpec> {
        Self::check_allowed(t, false)?;
        self.resolve(t, true, None)
    }

    fn resolve_download(&self, t: &RemoteTrack) -> sources::Result<DownloadSpec> {
        Self::check_allowed(t, true)?;
        self.resolve(t, false, None)
    }

    fn resolve_cancellable(&self, t: &RemoteTrack, for_download: bool, cancel: &AtomicBool) -> sources::Result<DownloadSpec> {
        Self::check_allowed(t, for_download)?;
        self.resolve(t, !for_download, Some(cancel))
    }
}

/// Запись и кандидат для трека адаптера (импорт плейлиста): тот же провайдер, что у поиска,
/// поэтому повторный импорт или поиск находят уже сохранённого кандидата.
pub fn import_rows(
    adapter_id: &str,
    service: &str,
    service_title: &str,
    t: &AdapterTrack,
) -> (storage::NewRemoteRecording, storage::NewRemoteCandidate) {
    let key = crate::sources_cfg::provider_key(&adapter_provider_id(adapter_id, service));
    let recording = storage::NewRemoteRecording {
        title: t.title.clone(),
        artist: t.artist.clone(),
        album: t.album.clone().unwrap_or_default(),
        version_tag: String::new(),
        duration_ms: t.duration_ms.and_then(|d| u32::try_from(d).ok()),
        isrc: None,
        origin: format!("remote:{key}"),
    };
    let candidate = storage::NewRemoteCandidate {
        provider_key: key,
        provider_name: service_title.to_owned(),
        external_id: t.id.clone(),
        origin: "adapter".to_owned(),
        codec: None,
        bitrate_kbps: None,
        license_url: None,
        license_label: None,
        download_allowed: t.downloadable,
        stream_allowed: true,
        external_url: t.page_url.clone(),
    };
    (recording, candidate)
}

impl AdaptersRuntime {
    /// Название сервиса для интерфейса (`YouTube`), иначе его id.
    pub fn service_title(&self, adapter_id: &str, service: &str) -> String {
        self.list
            .iter()
            .find(|a| a.id == adapter_id)
            .and_then(|a| a.caps.as_ref())
            .and_then(|c| c.services.iter().find(|s| s.id == service))
            .map_or_else(|| service.to_owned(), |s| s.title.clone())
    }
}

fn remote_track(t: AdapterTrack) -> RemoteTrack {
    RemoteTrack {
        provider: ProviderKind::External,
        remote_id: t.id,
        title: t.title,
        artist: t.artist,
        album: t.album.filter(|a| !a.trim().is_empty()),
        duration_ms: t.duration_ms,
        isrc: None,
        cover_url: t.cover_url,
        format: None,
        bitrate_kbps: None,
        license: License::default(),
        actions: Actions { stream: true, download: t.downloadable, open_source_page: t.page_url.is_some() },
        page_url: t.page_url,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_adapter_merged_once() {
        let dir = std::env::temp_dir().join(format!("zerodb-bundled-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("zerodb-ytdlp.exe");
        std::fs::write(&exe, b"x").unwrap();

        let mut list = Vec::new();
        assert!(merge_bundled(&mut list, &exe, None));
        assert_eq!(list[0].id, "zerodb-ytdlp");
        assert!(!merge_bundled(&mut list, &exe, None), "уже в списке");

        // личный скрипт подменяется, id остаётся
        let mut list = vec![Stored { id: "my".into(), path: r"F:\x\zerodb_ytdlp.py".into() }];
        assert!(merge_bundled(&mut list, &exe, None));
        assert_eq!((list.len(), list[0].id.as_str()), (1, "my"));
        assert_eq!(Path::new(&list[0].path), exe.as_path());

        // тот же адаптер из исчезнувшей папки: лишняя запись убирается, единственная — переезжает
        let gone = r"F:\gone\adapters\ytdlp\zerodb-ytdlp.exe";
        let here = exe.display().to_string();
        let mut list =
            vec![Stored { id: "zerodb-ytdlp".into(), path: here }, Stored { id: "zerodb-ytdlp-2".into(), path: gone.into() }];
        assert!(merge_bundled(&mut list, &exe, None));
        assert_eq!((list.len(), list[0].id.as_str()), (1, "zerodb-ytdlp"));
        let mut list = vec![Stored { id: "zerodb-ytdlp".into(), path: gone.into() }];
        assert!(merge_bundled(&mut list, &exe, None));
        assert_eq!((list.len(), list[0].id.as_str(), Path::new(&list[0].path)), (1, "zerodb-ytdlp", exe.as_path()));

        // такой же рабочий адаптер в другой папке — второй не добавляем
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let other = other.join("zerodb-ytdlp.exe");
        std::fs::write(&other, b"x").unwrap();
        let mut list = vec![Stored { id: "zerodb-ytdlp".into(), path: other.display().to_string() }];
        assert!(!merge_bundled(&mut list, &exe, None));
        assert_eq!(list.len(), 1);
        list.push(Stored { id: "zerodb-ytdlp-2".into(), path: gone.into() });
        assert!(merge_bundled(&mut list, &exe, None));
        assert_eq!((list.len(), list[0].id.as_str(), Path::new(&list[0].path)), (1, "zerodb-ytdlp", other.as_path()));

        // удалён пользователем — пока файл тот же, не возвращаем
        let mut list = Vec::new();
        assert!(!merge_bundled(&mut list, &exe, Some(&mtime_key(&exe))));
        assert!(merge_bundled(&mut list, &exe, Some("0")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn adapter_ids_are_safe() {
        assert_eq!(adapter_id_from(r"C:\Tools\My YT-dlp Adapter.py"), "my-yt-dlp-adapter");
        assert_eq!(adapter_id_from(r"C:\Tools\Адаптер.exe"), "adapter");
    }
}
