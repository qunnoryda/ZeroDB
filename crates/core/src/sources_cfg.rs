//! Настройка сетевых источников.
//!
//! - Несекретные настройки лежат в `kv_settings`: список серверов Subsonic (JSON без пароля),
//!   ключ Jamendo (client_id — не секрет по условиям Jamendo), флаги включения.
//! - Пароль Subsonic хранится в Диспетчере учётных данных Windows через трейт [`CredentialStore`]
//!   (реализация [`KeyringStore`], запись `Phonotheque` / `subsonic:<server_id>`).
//!   В БД, в логи и в события пароль не попадает.
//! - Экземпляры `sources::Source` строит [`SourceBuilder`] (по умолчанию [`ConfigSourceBuilder`]);
//!   тесты подставляют свой построитель с фейковыми источниками.
//! - Проверка соединения (`TestSource`) идёт в рабочем потоке; результат возвращается ядру как
//!   [`TestOutcome`] и отражается в `SourcesState`.

use core_model::i18n::{tr, trf};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use core_model::{CoreEvent, ProviderId, SourceState, SourceStatus, SourcesCommand};
use serde::{Deserialize, Serialize};
use sources::{
    Audius, InternetArchive, Jamendo, JamendoConfig, ProviderKind, Source, SourceError, Subsonic, SubsonicConfig,
};
use storage::Db;

/// Имя службы в Диспетчере учётных данных Windows.
pub const CREDENTIAL_SERVICE: &str = "Phonotheque";
/// Запрос для проверки соединения (поиск возвращает пустую выдачу, но проходит аутентификацию).
const TEST_QUERY: &str = "test";
/// Сколько ждём ответа при проверке соединения.
pub const TEST_TIMEOUT: Duration = Duration::from_secs(15);

const KV_SUBSONIC: &str = "sources.subsonic";
const KV_JAMENDO_CLIENT_ID: &str = "sources.jamendo.client_id";
const KV_JAMENDO_ENABLED: &str = "sources.jamendo.enabled";
const KV_IA_ENABLED: &str = "sources.internet_archive.enabled";
const KV_AUDIUS_ENABLED: &str = "sources.audius.enabled";

/// Хранилище секретов. Ошибки — строки без содержимого секрета.
pub trait CredentialStore: Send + Sync {
    fn get(&self, user: &str) -> Result<Option<String>, String>;
    fn set(&self, user: &str, secret: &str) -> Result<(), String>;
    fn delete(&self, user: &str) -> Result<(), String>;
}

/// Диспетчер учётных данных Windows (через крейт `keyring`).
pub struct KeyringStore;

impl CredentialStore for KeyringStore {
    fn get(&self, user: &str) -> Result<Option<String>, String> {
        let entry = keyring::Entry::new(CREDENTIAL_SERVICE, user).map_err(|e| e.to_string())?;
        match entry.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn set(&self, user: &str, secret: &str) -> Result<(), String> {
        let entry = keyring::Entry::new(CREDENTIAL_SERVICE, user).map_err(|e| e.to_string())?;
        entry.set_password(secret).map_err(|e| e.to_string())
    }

    fn delete(&self, user: &str) -> Result<(), String> {
        let entry = keyring::Entry::new(CREDENTIAL_SERVICE, user).map_err(|e| e.to_string())?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// Хранилище секретов в памяти (тесты).
#[derive(Default)]
pub struct MemoryCredentials {
    inner: Mutex<HashMap<String, String>>,
}

impl CredentialStore for MemoryCredentials {
    fn get(&self, user: &str) -> Result<Option<String>, String> {
        Ok(self.inner.lock().unwrap_or_else(|e| e.into_inner()).get(user).cloned())
    }

    fn set(&self, user: &str, secret: &str) -> Result<(), String> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).insert(user.to_owned(), secret.to_owned());
        Ok(())
    }

    fn delete(&self, user: &str) -> Result<(), String> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).remove(user);
        Ok(())
    }
}

/// Имя пользователя в хранилище секретов для сервера Subsonic.
pub fn subsonic_user(server_id: &str) -> String {
    format!("subsonic:{server_id}")
}

/// Сервер Subsonic/Navidrome из настроек. Пароля здесь нет.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubsonicServer {
    pub server_id: String,
    pub display_name: String,
    pub base_url: String,
    pub username: String,
    pub enabled: bool,
}

/// Несекретные настройки источников.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcesConfig {
    pub subsonic: Vec<SubsonicServer>,
    pub jamendo_client_id: String,
    pub jamendo_enabled: bool,
    pub internet_archive_enabled: bool,
    pub audius_enabled: bool,
}

impl Default for SourcesConfig {
    fn default() -> Self {
        Self {
            subsonic: Vec::new(),
            jamendo_client_id: String::new(),
            jamendo_enabled: false,
            internet_archive_enabled: true,
            audius_enabled: true,
        }
    }
}

impl SourcesConfig {
    /// Читает настройки из `kv_settings`. Испорченные значения откатываются к умолчаниям.
    pub fn load(db: &Db) -> Self {
        let get = |key: &str| match db.get_setting(key) {
            Ok(v) => v,
            Err(e) => {
                log::warn!("настройка источников {key} не прочитана: {e}");
                None
            }
        };
        let subsonic = get(KV_SUBSONIC)
            .and_then(|raw| match serde_json::from_str::<Vec<SubsonicServer>>(&raw) {
                Ok(list) => Some(list),
                Err(e) => {
                    log::warn!("список серверов Subsonic испорчен: {e}");
                    None
                }
            })
            .unwrap_or_default();
        let defaults = Self::default();
        Self {
            subsonic,
            jamendo_client_id: get(KV_JAMENDO_CLIENT_ID).unwrap_or_default(),
            jamendo_enabled: get(KV_JAMENDO_ENABLED).and_then(|v| parse_flag(&v)).unwrap_or(defaults.jamendo_enabled),
            internet_archive_enabled: get(KV_IA_ENABLED)
                .and_then(|v| parse_flag(&v))
                .unwrap_or(defaults.internet_archive_enabled),
            audius_enabled: get(KV_AUDIUS_ENABLED).and_then(|v| parse_flag(&v)).unwrap_or(defaults.audius_enabled),
        }
    }

    /// Jamendo включён и ключ задан.
    pub fn jamendo_active(&self) -> bool {
        self.jamendo_enabled && !self.jamendo_client_id.is_empty()
    }
}

/// Экземпляр источника, готовый к поиску и resolve.
#[derive(Clone)]
pub struct ActiveSource {
    pub provider_id: ProviderId,
    /// Название для UI и предупреждений (для Subsonic — название сервера).
    pub name: String,
    pub source: Arc<dyn Source>,
}

/// Результат построения: `Err` — текст причины (без секретов).
pub type BuildOutcome = (ProviderId, Result<Arc<dyn Source>, String>);

/// Строит экземпляры источников по настройкам. Серверы Subsonic без пароля пропускаются.
pub trait SourceBuilder: Send + Sync {
    fn build(&self, cfg: &SourcesConfig, creds: &dyn CredentialStore) -> Vec<BuildOutcome>;
}

/// Построитель для реальных клиентов из крейта `sources`.
pub struct ConfigSourceBuilder;

impl SourceBuilder for ConfigSourceBuilder {
    fn build(&self, cfg: &SourcesConfig, creds: &dyn CredentialStore) -> Vec<BuildOutcome> {
        let mut out: Vec<BuildOutcome> = Vec::new();
        for server in cfg.subsonic.iter().filter(|s| s.enabled) {
            let pid = ProviderId::OpenSubsonic { server_id: server.server_id.clone() };
            let password = match creds.get(&subsonic_user(&server.server_id)) {
                Ok(Some(p)) => p,
                Ok(None) => continue,
                Err(e) => {
                    log::warn!("пароль сервера не прочитан: {e}");
                    continue;
                }
            };
            let built = Subsonic::new(SubsonicConfig {
                base_url: server.base_url.clone(),
                username: server.username.clone(),
                password,
            })
            .map(|s| Arc::new(s) as Arc<dyn Source>)
            .map_err(|e| e.to_string());
            out.push((pid, built));
        }
        if cfg.jamendo_active() {
            let client = Jamendo::new(JamendoConfig { client_id: cfg.jamendo_client_id.clone() });
            out.push((ProviderId::Jamendo, Ok(Arc::new(client))));
        }
        if cfg.internet_archive_enabled {
            out.push((ProviderId::InternetArchive, Ok(Arc::new(InternetArchive::new()))));
        }
        if cfg.audius_enabled {
            out.push((ProviderId::Audius, Ok(Arc::new(Audius::new()))));
        }
        out
    }
}

/// Итог проверки соединения. `epoch` — поколение настроек: устаревшие результаты отбрасываются.
#[derive(Debug)]
pub struct TestOutcome {
    pub(crate) epoch: u64,
    pub(crate) provider_id: ProviderId,
    pub(crate) result: Result<(), String>,
    /// Проверка формы Subsonic (`TestSubsonicForm`): результат уходит событием `SubsonicFormTested`.
    pub(crate) form: bool,
}

/// Состояние источников и их настройка. Живёт в потоке ядра.
pub struct SourcesRuntime {
    cfg: SourcesConfig,
    creds: Arc<dyn CredentialStore>,
    builder: Arc<dyn SourceBuilder>,
    /// Построенные источники (включённые и настроенные).
    pub active: Vec<ActiveSource>,
    build_errors: HashMap<String, String>,
    test_status: HashMap<String, SourceStatus>,
    epoch: u64,
    post: Arc<dyn Fn(TestOutcome) + Send + Sync>,
}

impl SourcesRuntime {
    /// `post` отправляет результат проверки обратно в поток ядра.
    pub fn new(
        db: &Db,
        creds: Arc<dyn CredentialStore>,
        builder: Arc<dyn SourceBuilder>,
        post: Box<dyn Fn(TestOutcome) + Send + Sync>,
    ) -> Self {
        let mut rt = Self {
            cfg: SourcesConfig::load(db),
            creds,
            builder,
            active: Vec::new(),
            build_errors: HashMap::new(),
            test_status: HashMap::new(),
            epoch: 0,
            post: Arc::from(post),
        };
        rt.rebuild();
        rt
    }

    /// Событие `SourcesState` с текущим состоянием всех источников.
    pub fn state_event(&self) -> CoreEvent {
        CoreEvent::SourcesState { sources: self.states() }
    }

    /// Обрабатывает команду `UiCommand::Sources`. Возвращает ошибку (если есть) и `SourcesState`.
    pub fn handle(&mut self, db: &Db, cmd: SourcesCommand) -> Vec<CoreEvent> {
        let mut events = Vec::new();
        let result = match cmd {
            SourcesCommand::SetSubsonic { server_id, display_name, base_url, username, password } => {
                self.set_subsonic(db, server_id, display_name, base_url, username, password)
            }
            SourcesCommand::RemoveSubsonic { server_id } => self.remove_subsonic(db, &server_id),
            SourcesCommand::SetJamendoClientId { client_id } => self.set_jamendo(db, &client_id),
            SourcesCommand::SetSourceEnabled { provider_id, enabled } => self.set_enabled(db, &provider_id, enabled),
            SourcesCommand::TestSource { provider_id } => {
                self.start_test(&provider_id);
                Ok(())
            }
            SourcesCommand::TestSubsonicForm { server_id, base_url, username, password } => {
                if let Err(message) = self.start_form_test(server_id, base_url, username, password) {
                    events.push(CoreEvent::SubsonicFormTested { result: Err(message) });
                }
                return events;
            }
        };
        if let Err(message) = result {
            events.push(CoreEvent::Error { message });
        }
        events.push(self.state_event());
        events
    }

    /// Результат проверки соединения из рабочего потока.
    pub fn on_test_outcome(&mut self, outcome: TestOutcome) -> Vec<CoreEvent> {
        if outcome.form {
            return vec![CoreEvent::SubsonicFormTested { result: outcome.result }];
        }
        if outcome.epoch != self.epoch {
            return Vec::new();
        }
        let status = match outcome.result {
            Ok(()) => SourceStatus::Ok,
            Err(msg) => SourceStatus::Error(msg),
        };
        self.test_status.insert(provider_key(&outcome.provider_id), status);
        vec![self.state_event()]
    }

    /// Состояние всех источников (Subsonic по серверам, затем Jamendo, Internet Archive, Audius).
    pub fn states(&self) -> Vec<SourceState> {
        let mut out = Vec::new();
        for server in &self.cfg.subsonic {
            let pid = ProviderId::OpenSubsonic { server_id: server.server_id.clone() };
            let has_secret = self.has_secret(&subsonic_user(&server.server_id));
            out.push(SourceState {
                provider_id: pid.clone(),
                display_name: server.display_name.clone(),
                enabled: server.enabled,
                status: self.status(&pid, has_secret, server.enabled),
                base_url: Some(server.base_url.clone()),
                username: Some(server.username.clone()),
                has_secret,
            });
        }
        let jamendo_key = !self.cfg.jamendo_client_id.is_empty();
        out.push(self.plain_state(ProviderId::Jamendo, self.cfg.jamendo_enabled, jamendo_key));
        out.push(self.plain_state(ProviderId::InternetArchive, self.cfg.internet_archive_enabled, true));
        out.push(self.plain_state(ProviderId::Audius, self.cfg.audius_enabled, true));
        out
    }

    fn plain_state(&self, pid: ProviderId, enabled: bool, configured: bool) -> SourceState {
        let kind = match pid {
            ProviderId::Jamendo => ProviderKind::Jamendo,
            ProviderId::InternetArchive => ProviderKind::InternetArchive,
            _ => ProviderKind::Audius,
        };
        SourceState {
            display_name: kind.label().to_owned(),
            enabled,
            status: self.status(&pid, configured, enabled),
            base_url: None,
            username: None,
            has_secret: configured && matches!(pid, ProviderId::Jamendo),
            provider_id: pid,
        }
    }

    fn status(&self, pid: &ProviderId, configured: bool, enabled: bool) -> SourceStatus {
        if !configured {
            return SourceStatus::NotConfigured;
        }
        if !enabled {
            return SourceStatus::Disabled;
        }
        let key = provider_key(pid);
        if let Some(err) = self.build_errors.get(&key) {
            return SourceStatus::Error(err.clone());
        }
        self.test_status.get(&key).cloned().unwrap_or(SourceStatus::Ok)
    }

    fn has_secret(&self, user: &str) -> bool {
        match self.creds.get(user) {
            Ok(found) => found.is_some(),
            Err(e) => {
                log::warn!("учётные данные не прочитаны: {e}");
                false
            }
        }
    }

    fn rebuild(&mut self) {
        self.active.clear();
        self.build_errors.clear();
        for (pid, built) in self.builder.build(&self.cfg, self.creds.as_ref()) {
            match built {
                Ok(source) => {
                    let name = self.display_name(&pid);
                    self.active.push(ActiveSource { provider_id: pid, name, source });
                }
                Err(e) => {
                    self.build_errors.insert(provider_key(&pid), e);
                }
            }
        }
    }

    fn display_name(&self, pid: &ProviderId) -> String {
        match pid {
            ProviderId::OpenSubsonic { server_id } => self
                .cfg
                .subsonic
                .iter()
                .find(|s| &s.server_id == server_id)
                .map_or_else(|| ProviderKind::Subsonic.label().to_owned(), |s| s.display_name.clone()),
            ProviderId::Jamendo => ProviderKind::Jamendo.label().to_owned(),
            ProviderId::InternetArchive => ProviderKind::InternetArchive.label().to_owned(),
            _ => ProviderKind::Audius.label().to_owned(),
        }
    }

    /// Любое изменение настроек: новое поколение, сброс результата проверки и пересборка источников.
    fn invalidate(&mut self, pid: &ProviderId) {
        self.epoch += 1;
        self.test_status.remove(&provider_key(pid));
        self.rebuild();
    }

    fn set_subsonic(
        &mut self,
        db: &Db,
        server_id: Option<String>,
        display_name: String,
        base_url: String,
        username: String,
        password: Option<String>,
    ) -> Result<(), String> {
        let base = base_url.trim().trim_end_matches('/').to_owned();
        if !(base.starts_with("https://") || base.starts_with("http://")) {
            return Err(tr("Адрес сервера должен начинаться с http:// или https://"));
        }
        let username = username.trim().to_owned();
        if username.is_empty() {
            return Err(tr("Укажите имя пользователя"));
        }
        let display_name = match display_name.trim() {
            "" => base.clone(),
            name => name.to_owned(),
        };
        let password = password.filter(|p| !p.is_empty());
        let existing_index = server_id
            .as_ref()
            .and_then(|id| self.cfg.subsonic.iter().position(|s| &s.server_id == id));
        let id = server_id.unwrap_or_else(new_server_id);
        if existing_index.is_none() && password.is_none() {
            return Err(tr("Введите пароль для нового сервера"));
        }
        if let Some(secret) = &password {
            self.creds
                .set(&subsonic_user(&id), secret)
                .map_err(|e| trf("Не удалось сохранить пароль в Диспетчере учётных данных: {}", &[&e]))?;
        }
        let enabled = existing_index.is_none_or(|i| self.cfg.subsonic[i].enabled);
        let entry = SubsonicServer { server_id: id.clone(), display_name, base_url: base, username, enabled };
        match existing_index {
            Some(i) => self.cfg.subsonic[i] = entry,
            None => self.cfg.subsonic.push(entry),
        }
        self.save_subsonic(db)?;
        self.invalidate(&ProviderId::OpenSubsonic { server_id: id });
        Ok(())
    }

    fn remove_subsonic(&mut self, db: &Db, server_id: &str) -> Result<(), String> {
        let before = self.cfg.subsonic.len();
        self.cfg.subsonic.retain(|s| s.server_id != server_id);
        if self.cfg.subsonic.len() == before {
            return Err(tr("Сервер не найден"));
        }
        self.creds
            .delete(&subsonic_user(server_id))
            .map_err(|e| trf("Не удалось удалить пароль из Диспетчера учётных данных: {}", &[&e]))?;
        self.save_subsonic(db)?;
        self.invalidate(&ProviderId::OpenSubsonic { server_id: server_id.to_owned() });
        Ok(())
    }

    fn set_jamendo(&mut self, db: &Db, client_id: &str) -> Result<(), String> {
        let client_id = client_id.trim().to_owned();
        self.cfg.jamendo_enabled = !client_id.is_empty();
        self.cfg.jamendo_client_id = client_id;
        save(db, KV_JAMENDO_CLIENT_ID, &self.cfg.jamendo_client_id)?;
        save_flag(db, KV_JAMENDO_ENABLED, self.cfg.jamendo_enabled)?;
        self.invalidate(&ProviderId::Jamendo);
        Ok(())
    }

    fn set_enabled(&mut self, db: &Db, pid: &ProviderId, enabled: bool) -> Result<(), String> {
        match pid {
            ProviderId::OpenSubsonic { server_id } => {
                let server = self
                    .cfg
                    .subsonic
                    .iter_mut()
                    .find(|s| &s.server_id == server_id)
                    .ok_or_else(|| tr("Сервер не найден").to_string())?;
                server.enabled = enabled;
                self.save_subsonic(db)?;
            }
            ProviderId::Jamendo => {
                if enabled && self.cfg.jamendo_client_id.is_empty() {
                    return Err(tr("Сначала укажите ключ Jamendo"));
                }
                self.cfg.jamendo_enabled = enabled;
                save_flag(db, KV_JAMENDO_ENABLED, enabled)?;
            }
            ProviderId::InternetArchive => {
                self.cfg.internet_archive_enabled = enabled;
                save_flag(db, KV_IA_ENABLED, enabled)?;
            }
            ProviderId::Audius => {
                self.cfg.audius_enabled = enabled;
                save_flag(db, KV_AUDIUS_ENABLED, enabled)?;
            }
            _ => return Err(tr("Этот источник нельзя включить или выключить здесь")),
        }
        self.invalidate(pid);
        Ok(())
    }

    fn save_subsonic(&self, db: &Db) -> Result<(), String> {
        let json = serde_json::to_string(&self.cfg.subsonic).map_err(|e| e.to_string())?;
        save(db, KV_SUBSONIC, &json)
    }

    /// Запускает проверку в рабочем потоке. Результат придёт через `post`.
    fn start_test(&mut self, pid: &ProviderId) {
        let key = provider_key(pid);
        let Some(active) = self.active.iter().find(|a| &a.provider_id == pid).cloned() else {
            self.test_status.insert(key, SourceStatus::Error(tr("Источник выключен или не настроен")));
            return;
        };
        self.test_status.insert(key, SourceStatus::Testing);
        let epoch = self.epoch;
        let post = self.post.clone();
        let provider_id = pid.clone();
        let source = active.source;
        let spawned = thread::Builder::new().name("source-test".into()).spawn(move || {
            let result = probe(source, TEST_TIMEOUT);
            post(TestOutcome { epoch, provider_id, result, form: false });
        });
        if let Err(e) = spawned {
            log::warn!("проверка источника не запущена: {e}");
            self.test_status.insert(provider_key(pid), SourceStatus::Error(tr("Не удалось начать проверку")));
        }
    }
}

impl SourcesRuntime {
    /// Проверка формы Subsonic без сохранения: клиент строится из введённых данных
    /// (пароль — из формы или сохранённый для `server_id`). Ошибка — сразу, итог — через `post`.
    fn start_form_test(
        &self,
        server_id: Option<String>,
        base_url: String,
        username: String,
        password: Option<String>,
    ) -> Result<(), String> {
        let base_url = base_url.trim().to_owned();
        let username = username.trim().to_owned();
        if base_url.is_empty() || username.is_empty() {
            return Err(tr("Укажите адрес сервера и логин"));
        }
        let password = match password.filter(|p| !p.is_empty()) {
            Some(p) => p,
            None => {
                let saved = server_id.as_deref().and_then(|id| self.creds.get(&subsonic_user(id)).ok().flatten());
                saved.ok_or_else(|| tr("Введите пароль").to_string())?
            }
        };
        let client = Subsonic::new(SubsonicConfig { base_url, username, password })
            .map_err(|_| tr("Адрес сервера указан неверно").to_string())?;
        let source: Arc<dyn Source> = Arc::new(client);
        let epoch = self.epoch;
        let post = self.post.clone();
        let provider_id = ProviderId::OpenSubsonic { server_id: server_id.unwrap_or_default() };
        thread::Builder::new()
            .name("source-test".into())
            .spawn(move || {
                let result = probe(source, TEST_TIMEOUT);
                post(TestOutcome { epoch, provider_id, result, form: true });
            })
            .map(|_| ())
            .map_err(|_| tr("Не удалось начать проверку").to_string())
    }
}

/// Пробный запрос с таймаутом. Ошибка — текст без адресов и секретов.
fn probe(source: Arc<dyn Source>, timeout: Duration) -> Result<(), String> {
    let (tx, rx) = mpsc::channel();
    let spawned = thread::Builder::new().name("source-test-call".into()).spawn(move || {
        let _ = tx.send(source.search(TEST_QUERY, 1));
    });
    if spawned.is_err() {
        return Err(tr("Не удалось начать проверку"));
    }
    match rx.recv_timeout(timeout) {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(test_error_text(&e)),
        Err(RecvTimeoutError::Timeout) => Err(tr("Сервер не ответил вовремя")),
        Err(RecvTimeoutError::Disconnected) => Err(tr("Проверка прервана")),
    }
}

/// Текст ошибки для UI. Сетевые ошибки не выводим целиком: в URL могут быть служебные параметры.
fn test_error_text(e: &SourceError) -> String {
    match e {
        SourceError::Transport(_) => tr("Нет соединения с сервером"),
        SourceError::Http { status, .. } => trf("Сервер ответил HTTP {}", &[&status]),
        SourceError::Api { message, .. } => message.clone(),
        SourceError::Unavailable { reason, .. } => reason.clone(),
        other => other.to_string(),
    }
}

/// Ключ провайдера в БД и во внутренних таблицах: `local`, `opensubsonic:<id>`, `jamendo`, ...
pub fn provider_key(pid: &ProviderId) -> String {
    match pid {
        ProviderId::LocalLibrary => "local".into(),
        ProviderId::OpenSubsonic { server_id } => format!("opensubsonic:{server_id}"),
        ProviderId::Jamendo => "jamendo".into(),
        ProviderId::InternetArchive => "internet_archive".into(),
        ProviderId::Audius => "audius".into(),
        ProviderId::ExternalAdapter { adapter_id } => format!("adapter:{adapter_id}"),
        ProviderId::ImportedPlaylist { playlist_id } => format!("playlist:{playlist_id}"),
    }
}

/// Обратное к [`provider_key`] для ключей, которые пишет ядро.
pub fn parse_provider_key(key: &str) -> Option<ProviderId> {
    if key == "local" {
        return Some(ProviderId::LocalLibrary);
    }
    if let Some(id) = key.strip_prefix("opensubsonic:") {
        return Some(ProviderId::OpenSubsonic { server_id: id.to_owned() });
    }
    if let Some(id) = key.strip_prefix("adapter:") {
        return Some(ProviderId::ExternalAdapter { adapter_id: id.to_owned() });
    }
    match key {
        "jamendo" => Some(ProviderId::Jamendo),
        "internet_archive" => Some(ProviderId::InternetArchive),
        "audius" => Some(ProviderId::Audius),
        _ => None,
    }
}

fn save(db: &Db, key: &str, value: &str) -> Result<(), String> {
    db.set_setting(key, value).map_err(|e| trf("Настройка {} не сохранена: {}", &[&key, &e]))
}

fn save_flag(db: &Db, key: &str, value: bool) -> Result<(), String> {
    save(db, key, if value { "1" } else { "0" })
}

fn parse_flag(value: &str) -> Option<bool> {
    match value {
        "1" | "true" => Some(true),
        "0" | "false" => Some(false),
        _ => None,
    }
}

static SERVER_SEQ: AtomicU64 = AtomicU64::new(1);

/// Новый идентификатор сервера: время и счётчик, без секретов.
fn new_server_id() -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    let seq = SERVER_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("sub{:x}{:x}", nanos, seq)
}

#[cfg(all(test, windows))]
mod keyring_tests {
    use super::{CredentialStore, KeyringStore};

    /// Настоящий Диспетчер учётных данных Windows: отдельная запись теста, в конце удаляется.
    #[test]
    fn keyring_store_round_trip() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let user = format!("test:{}-{nanos}", std::process::id());
        let store = KeyringStore;

        assert_eq!(store.get(&user).unwrap(), None, "записи ещё нет");
        store.set(&user, "first-secret").unwrap();
        assert_eq!(store.get(&user).unwrap().as_deref(), Some("first-secret"));
        store.set(&user, "второй секрет").unwrap();
        assert_eq!(store.get(&user).unwrap().as_deref(), Some("второй секрет"), "перезапись и не-ASCII");
        store.delete(&user).unwrap();
        assert_eq!(store.get(&user).unwrap(), None, "после удаления записи нет");
        store.delete(&user).unwrap();
    }
}
