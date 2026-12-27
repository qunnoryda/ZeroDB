//! Аккаунт ZeroDB (облако Supabase): вход, регистрация, вход через Google и GitHub, продление сессии,
//! выход, имя и аватарка профиля.
//!
//! Где что лежит:
//! - токен продления (`refresh_token`) — в Диспетчере учётных данных Windows, запись
//!   `zerodb-account:<device_id>`. `device_id` — случайный идентификатор этой папки данных
//!   (`account.device_id` в `kv_settings`), поэтому тестовый запуск с отдельной папкой данных
//!   не видит и не портит вход основного экземпляра;
//! - почта, идентификатор пользователя, имя и путь аватарки в облаке — `account.*` в `kv_settings`;
//! - аватарка — файл `<папка данных>/account/avatar.png` (256×256, PNG): видна сразу, даже без связи;
//! - короткоживущий `access_token` — только в памяти.
//!
//! Токен продления одноразовый: после каждого продления сервер выдаёт новый, и его нужно сохранить
//! до того, как он понадобится снова. Сеть — в рабочих потоках, итог приходит ядру через `AccountMsg`.
//! Без связи вход не сбрасывается: программа считает пользователя вошедшим и продлит сессию позже.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use cloud::oauth::{Loopback, Pkce, authorize_url};
use cloud::{AuthClient, AuthError, Config, Profile, ProfileClient, Session, SignUpOutcome};
use core_model::i18n::{tr, trf};
use core_model::{AccountCommand, AccountStatus, CoreEvent, OAuthProvider};
use image::imageops::FilterType;
use image::{GenericImageView, ImageFormat};
use storage::Db;

use crate::sources_cfg::CredentialStore;

/// Ключи `kv_settings`.
pub const KEY_DEVICE: &str = "account.device_id";
pub const KEY_EMAIL: &str = "account.email";
pub const KEY_USER_ID: &str = "account.user_id";
/// Имя, которое задал пользователь или прислал профиль облака.
pub const KEY_DISPLAY_NAME: &str = "account.display_name";
/// Путь аватарки в облаке (бакет `avatars`); пусто — аватарки нет.
pub const KEY_AVATAR_REMOTE: &str = "account.avatar_remote";
/// Чем вошли: `google`, `github` или `email`.
pub const KEY_PROVIDER: &str = "account.provider";
/// Продлеваем сессию, когда до её конца остаётся меньше стольких секунд.
const REFRESH_MARGIN_SECS: i64 = 300;
/// Пауза перед повтором продления после сбоя связи.
const RETRY_AFTER: Duration = Duration::from_secs(60);
/// Минимальная длина пароля (как у Supabase по умолчанию).
pub const MIN_PASSWORD: usize = 6;
/// Сколько ждём входа через браузер.
const BROWSER_WAIT: Duration = Duration::from_secs(5 * 60);
/// Длина имени, которое задаёт пользователь.
const NAME_MAX: usize = 40;
/// Сторона аватарки, пикселей.
const AVATAR_SIDE: u32 = 256;
/// Папка и файл аватарки внутри папки данных.
const AVATAR_DIR: &str = "account";
const AVATAR_FILE: &str = "avatar.png";

/// Сообщения рабочих потоков. Ответы устаревших действий (`generation`) отбрасываются.
pub enum AccountMsg {
    /// Вход по паролю или через браузер (Google/GitHub).
    SignedIn {
        generation: u64,
        result: Result<Session, AuthError>,
    },
    /// Продление сессии.
    Refreshed {
        generation: u64,
        result: Result<Session, AuthError>,
    },
    SignedUp {
        generation: u64,
        email: String,
        result: Result<SignUpOutcome, AuthError>,
    },
    ResetSent {
        generation: u64,
        email: String,
        result: Result<(), AuthError>,
    },
    /// Профиль из облака и, если нужно, скачанная аватарка.
    ProfileLoaded {
        generation: u64,
        result: Result<(Option<Profile>, Option<Vec<u8>>), AuthError>,
    },
    /// Аватарка загружена в облако: путь объекта. `op` — номер действия с аватаркой, с которым загрузку начали.
    AvatarSaved {
        generation: u64,
        op: u64,
        result: Result<String, AuthError>,
    },
}

/// Похожа ли строка на адрес почты: что-то до `@`, после — домен с точкой.
pub fn looks_like_email(email: &str) -> bool {
    let Some((name, domain)) = email.split_once('@') else { return false };
    !name.is_empty()
        && !domain.contains('@')
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !email.chars().any(char::is_whitespace)
}

/// Текст ошибки для пользователя.
pub fn error_text(e: &AuthError) -> String {
    match e {
        AuthError::Network(detail) => {
            log::info!("аккаунт: нет связи: {detail}");
            tr("Нет связи с сервером ZeroDB. Проверьте интернет и попробуйте ещё раз").to_owned()
        }
        AuthError::InvalidCredentials => tr("Неверная почта или пароль").to_owned(),
        AuthError::EmailNotConfirmed => {
            tr("Почта ещё не подтверждена: откройте ссылку из письма ZeroDB и войдите снова").to_owned()
        }
        AuthError::UserExists => tr("Этот адрес уже зарегистрирован. Войдите или восстановите пароль").to_owned(),
        AuthError::WeakPassword(detail) => {
            log::info!("аккаунт: слабый пароль: {detail}");
            trf("Пароль слишком простой: не короче {} символов, лучше с буквами и цифрами", &[&MIN_PASSWORD])
        }
        AuthError::InvalidEmail => tr("Сервер не принял этот адрес почты").to_owned(),
        AuthError::RateLimited => tr("Слишком много попыток подряд. Подождите немного и повторите").to_owned(),
        AuthError::SessionExpired => tr("Вход устарел — войдите снова").to_owned(),
        AuthError::SignupDisabled => tr("Регистрация сейчас закрыта").to_owned(),
        AuthError::Unavailable(code) => trf("Сервер ZeroDB временно недоступен (код {})", &[code]),
        AuthError::Cancelled => tr("Вход отменён").to_owned(),
        AuthError::BrowserTimeout => tr("Вход через браузер не завершён за 5 минут. Попробуйте ещё раз").to_owned(),
        AuthError::ProviderDenied(detail) => {
            log::info!("аккаунт: сервис отказал во входе: {detail}");
            tr("Сервис отказал во входе").to_owned()
        }
        AuthError::ProviderDisabled => tr("Этот способ входа пока не включён на сервере ZeroDB").to_owned(),
        // Код 0 — ошибка на этой машине (приёмник входа, браузер), не ответ сервера.
        AuthError::Other(0, detail) => {
            log::warn!("аккаунт: вход в браузере: {detail}");
            tr("Не удалось открыть вход в браузере. Попробуйте ещё раз").to_owned()
        }
        AuthError::Other(code, detail) => {
            log::warn!("аккаунт: ответ {code}: {detail}");
            trf("Сервер ZeroDB ответил ошибкой (код {})", &[code])
        }
    }
}

/// Случайный идентификатор (32 hex-символа) для имени записи в хранилище секретов.
pub(crate) fn random_id() -> String {
    let part = || {
        let mut h = RandomState::new().build_hasher();
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
        h.write_u32(std::process::id());
        h.finish()
    };
    format!("{:016x}{:016x}", part(), part())
}

fn save(db: &Db, key: &str, value: &str) {
    if let Err(e) = db.set_setting(key, value) {
        log::warn!("настройка {key} не сохранена: {e}");
    }
}

/// Картинка → квадрат по центру, 256×256, PNG. `None` — файл не открылся как картинка.
pub fn avatar_png(source: &Path) -> Option<Vec<u8>> {
    let img = image::ImageReader::open(source).ok()?.with_guessed_format().ok()?.decode().ok()?;
    let (w, h) = img.dimensions();
    let side = w.min(h);
    if side == 0 {
        return None;
    }
    let square = img.crop_imm((w - side) / 2, (h - side) / 2, side, side).resize_exact(
        AVATAR_SIDE,
        AVATAR_SIDE,
        FilterType::Lanczos3,
    );
    let mut out = Vec::new();
    square.write_to(&mut Cursor::new(&mut out), ImageFormat::Png).ok()?;
    Some(out)
}

fn write_avatar_file(file: &Path, png: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(file, png)
}

fn remove_file_quietly(file: &Path) {
    match std::fs::remove_file(file) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => log::warn!("аватарка не удалена: {e}"),
    }
}

/// Вход через браузер: проверка способа, адрес входа, приёмник ответа, код → сессия.
fn sign_in_in_browser(client: &AuthClient, provider: OAuthProvider, cancel: &AtomicBool) -> Result<Session, AuthError> {
    if !client.provider_enabled(provider.id())? {
        return Err(AuthError::ProviderDisabled);
    }
    let pkce = Pkce::new();
    let receiver = Loopback::bind()?;
    let url = authorize_url(client.config(), provider.id(), &receiver.redirect_uri(), &pkce.challenge);
    webbrowser::open(&url).map_err(|e| AuthError::Other(0, format!("браузер не открылся: {e}")))?;
    let code = receiver.wait(BROWSER_WAIT, cancel)?;
    client.exchange_code(&code, &pkce.verifier)
}

/// Профиль из облака и, если надо, аватарка. Аватарка скачивается, только если в облаке другой файл
/// или локального файла нет. Ошибка скачивания аватарки не мешает имени.
fn load_profile(
    p: &ProfileClient,
    token: &str,
    known_remote: &str,
    have_file: bool,
) -> Result<(Option<Profile>, Option<Vec<u8>>), AuthError> {
    let Some(profile) = p.get(token)? else { return Ok((None, None)) };
    let avatar = match profile.avatar_path.as_deref() {
        Some(path) if path != known_remote || !have_file => match p.download_avatar(token, path) {
            Ok(bytes) => Some(bytes),
            Err(e) => {
                log::info!("аккаунт: аватарка не загружена: {e:?}");
                None
            }
        },
        _ => None,
    };
    Ok((Some(profile), avatar))
}

/// Загрузка аватарки в облако, запись пути в профиль и удаление прежнего объекта.
fn upload_avatar_chain(
    p: &ProfileClient,
    token: &str,
    user_id: &str,
    png: &[u8],
    old: &str,
) -> Result<String, AuthError> {
    let path = p.upload_avatar(token, user_id, png)?;
    p.upsert(token, None, Some(Some(path.as_str())))?;
    if !old.is_empty()
        && old != path
        && let Err(e) = p.delete_avatar(token, old)
    {
        log::info!("аккаунт: прежняя аватарка не удалена: {e:?}");
    }
    Ok(path)
}

/// Состояние аккаунта в ядре. Все методы вызываются из потока ядра.
pub struct AccountRuntime {
    client: AuthClient,
    profile: ProfileClient,
    credentials: Arc<dyn CredentialStore>,
    /// Идентификатор этой установки.
    device_id: String,
    /// Имя записи с токеном продления в хранилище секретов.
    credential_user: String,
    notify: Arc<dyn Fn(AccountMsg) + Send + Sync>,
    /// Папка данных: здесь лежит аватарка (`account/avatar.png`).
    data_dir: PathBuf,
    email: Option<String>,
    /// Идентификатор пользователя Supabase (для синхронизации: чья коллекция на этом устройстве).
    user_id: Option<String>,
    refresh_token: Option<String>,
    /// Действующая сессия (после входа или продления в этом запуске).
    session: Option<Session>,
    /// Имя, которое задал пользователь или прислал профиль облака.
    display_name: Option<String>,
    /// Чем вошли; пусто — ещё неизвестно (вход выполнен прежней версией программы).
    provider: String,
    /// Способ входа, который сейчас выполняется: станет `provider`, когда вход удастся.
    signing_with: &'static str,
    /// Имя из профиля Google/GitHub (из сессии).
    oauth_name: Option<String>,
    /// Путь аватарки в облаке; пусто — нет. Совпадает с `account.avatar_remote`.
    avatar_remote: String,
    /// Аватарка выбрана без связи: отправить в облако при ближайшем входе или продлении.
    avatar_pending: bool,
    avatar_rev: u64,
    /// Растёт при каждой смене и удалении аватарки: итог загрузки прежнего действия не применяется.
    avatar_op: u64,
    /// Профиль уже загружен в этом запуске (после входа или первого продления).
    profile_loaded: bool,
    /// Идёт вход, регистрация или отправка письма (кнопки заблокированы).
    busy: bool,
    /// Идёт продление (фоново, кнопки не блокирует).
    refreshing: bool,
    retry_at: Option<Instant>,
    /// Растёт при входе, регистрации и выходе: ответы прежних действий игнорируются.
    generation: u64,
    /// Открыт браузер для входа через Google/GitHub, ядро ждёт ответа.
    waiting_browser: bool,
    /// Флаг отмены ожидания браузера (его поднимает `CancelSignIn` или новый вход).
    cancel: Option<Arc<AtomicBool>>,
    message: String,
    error: bool,
}

impl AccountRuntime {
    /// Читает сохранённый вход. `notify` передаёт сообщения рабочих потоков в ядро;
    /// `data_dir` — папка данных программы (аватарка лежит в её подпапке `account`).
    pub fn new(
        db: &Db,
        config: Config,
        credentials: Arc<dyn CredentialStore>,
        notify: Arc<dyn Fn(AccountMsg) + Send + Sync>,
        data_dir: PathBuf,
    ) -> Self {
        let get = |key: &str| db.get_setting(key).ok().flatten().filter(|v| !v.trim().is_empty());
        let device = get(KEY_DEVICE).unwrap_or_else(|| {
            let id = random_id();
            save(db, KEY_DEVICE, &id);
            id
        });
        let credential_user = format!("zerodb-account:{device}");
        let refresh_token = match credentials.get(&credential_user) {
            Ok(token) => token.filter(|t| !t.is_empty()),
            Err(e) => {
                log::warn!("аккаунт: хранилище секретов недоступно: {e}");
                None
            }
        };
        let mut email = get(KEY_EMAIL);
        let mut user_id = get(KEY_USER_ID);
        let mut display_name = get(KEY_DISPLAY_NAME);
        let mut provider = get(KEY_PROVIDER).unwrap_or_default();
        let mut avatar_remote = get(KEY_AVATAR_REMOTE).unwrap_or_default();
        if refresh_token.is_none() && email.is_some() {
            // Почта есть, а токена нет (запись удалили вручную): считаем, что вход не выполнен.
            email = None;
            user_id = None;
            display_name = None;
            avatar_remote.clear();
            provider.clear();
            save(db, KEY_PROVIDER, "");
            save(db, KEY_EMAIL, "");
            save(db, KEY_USER_ID, "");
            save(db, KEY_DISPLAY_NAME, "");
            save(db, KEY_AVATAR_REMOTE, "");
        }
        let profile = ProfileClient::new(config.clone());
        Self {
            client: AuthClient::new(config),
            profile,
            credentials,
            device_id: device,
            credential_user,
            notify,
            data_dir,
            email,
            user_id,
            refresh_token,
            session: None,
            display_name,
            provider,
            signing_with: "",
            oauth_name: None,
            avatar_remote,
            avatar_pending: false,
            avatar_rev: 0,
            avatar_op: 0,
            profile_loaded: false,
            busy: false,
            refreshing: false,
            retry_at: None,
            generation: 0,
            waiting_browser: false,
            cancel: None,
            message: String::new(),
            error: false,
        }
    }

    pub fn status(&self) -> AccountStatus {
        let avatar = self.email.is_some().then(|| self.avatar_file()).filter(|p| p.is_file());
        AccountStatus {
            email: self.email.clone(),
            busy: self.busy,
            message: self.message.clone(),
            error: self.error,
            sync: Default::default(),
            display_name: self.shown_name(),
            avatar,
            avatar_rev: self.avatar_rev,
            waiting_browser: self.waiting_browser,
            provider: self.provider.clone(),
        }
    }

    /// Имя для меню: заданное, из профиля провайдера или часть почты до `@`. Вход не выполнен — пусто.
    fn shown_name(&self) -> String {
        let Some(email) = self.email.as_deref() else { return String::new() };
        self.display_name
            .clone()
            .or_else(|| self.oauth_name.clone())
            .unwrap_or_else(|| email.split('@').next().unwrap_or(email).to_owned())
    }

    /// Имя, которое можно показать другим людям: без запасного варианта из почты.
    pub fn chosen_name(&self) -> Option<&str> {
        self.display_name.as_deref().or(self.oauth_name.as_deref())
    }

    fn avatar_file(&self) -> PathBuf {
        self.data_dir.join(AVATAR_DIR).join(AVATAR_FILE)
    }

    pub fn state_event(&self) -> CoreEvent {
        CoreEvent::Account(self.status())
    }

    /// Действующий токен доступа (для синхронизации); `None` — нет входа или сессия ещё не продлена.
    pub fn access_token(&self) -> Option<&str> {
        self.session.as_ref().filter(|s| !s.needs_refresh(cloud::now_secs(), 30)).map(|s| s.access_token.as_str())
    }

    /// Идентификатор этой установки (он же — в канале устройств).
    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// Идентификатор вошедшего пользователя.
    pub fn user_id(&self) -> Option<&str> {
        self.user_id.as_deref().filter(|_| self.email.is_some())
    }

    /// Сервер не принял токен доступа: продлить сессию при ближайшем `tick`.
    pub fn force_refresh(&mut self) {
        self.session = None;
        self.retry_at = None;
    }

    fn set_message(&mut self, text: String, error: bool) {
        self.message = text;
        self.error = error;
    }

    fn spawn(&self, name: &str, job: impl FnOnce(AuthClient) -> AccountMsg + Send + 'static) -> bool {
        let client = self.client.clone();
        let notify = Arc::clone(&self.notify);
        std::thread::Builder::new().name(name.into()).spawn(move || notify(job(client))).is_ok()
    }

    /// То же для профиля: задание получает клиент профиля, итог уходит в `notify`.
    fn spawn_profile(&self, name: &str, job: impl FnOnce(ProfileClient) -> AccountMsg + Send + 'static) -> bool {
        let client = self.profile.clone();
        let notify = Arc::clone(&self.notify);
        std::thread::Builder::new().name(name.into()).spawn(move || notify(job(client))).is_ok()
    }

    /// Фоновое действие без ответа в ядро (запись имени, удаление аватарки): ошибки только в журнал.
    fn fire(&self, name: &str, job: impl FnOnce(ProfileClient) + Send + 'static) {
        let client = self.profile.clone();
        if std::thread::Builder::new().name(name.into()).spawn(move || job(client)).is_err() {
            log::info!("аккаунт: поток «{name}» не запущен");
        }
    }

    /// Команда из настроек. Сетевые действия идут в фоне; итог придёт через `on_msg`.
    pub fn handle(&mut self, db: &Db, cmd: AccountCommand) -> Vec<CoreEvent> {
        match cmd {
            AccountCommand::SignIn { email, password } => {
                let email = email.trim().to_owned();
                if !looks_like_email(&email) {
                    self.set_message(tr("Введите адрес почты, например name@mail.ru").to_owned(), true);
                } else if password.is_empty() {
                    self.set_message(tr("Введите пароль").to_owned(), true);
                } else {
                    self.generation += 1;
                    let generation = self.generation;
                    self.busy = true;
                    self.signing_with = "email";
                    self.set_message(String::new(), false);
                    if !self.spawn("account-signin", move |c| AccountMsg::SignedIn {
                        generation,
                        result: c.sign_in(&email, &password),
                    }) {
                        self.busy = false;
                        self.set_message(tr("Не удалось запустить вход").to_owned(), true);
                    }
                }
            }
            AccountCommand::SignUp { email, password } => {
                let email = email.trim().to_owned();
                if !looks_like_email(&email) {
                    self.set_message(tr("Введите адрес почты, например name@mail.ru").to_owned(), true);
                } else if password.chars().count() < MIN_PASSWORD {
                    self.set_message(trf("Пароль должен быть не короче {} символов", &[&MIN_PASSWORD]), true);
                } else {
                    self.generation += 1;
                    let generation = self.generation;
                    self.busy = true;
                    self.set_message(String::new(), false);
                    let mail = email.clone();
                    if !self.spawn("account-signup", move |c| AccountMsg::SignedUp {
                        generation,
                        email: mail,
                        result: c.sign_up(&email, &password),
                    }) {
                        self.busy = false;
                        self.set_message(tr("Не удалось запустить регистрацию").to_owned(), true);
                    }
                }
            }
            AccountCommand::ResetPassword { email } => {
                let email = email.trim().to_owned();
                if !looks_like_email(&email) {
                    self.set_message(tr("Введите адрес почты, на который зарегистрирован аккаунт").to_owned(), true);
                } else {
                    self.generation += 1;
                    let generation = self.generation;
                    self.busy = true;
                    self.set_message(String::new(), false);
                    let mail = email.clone();
                    if !self.spawn("account-recover", move |c| AccountMsg::ResetSent {
                        generation,
                        email: mail,
                        result: c.recover(&email),
                    }) {
                        self.busy = false;
                        self.set_message(tr("Не удалось отправить письмо").to_owned(), true);
                    }
                }
            }
            AccountCommand::SignOut => {
                // Сервер отзывает токены в фоне; локально выходим сразу и при любом ответе.
                if let Some(token) = self.session.as_ref().map(|s| s.access_token.clone()) {
                    let client = self.client.clone();
                    let _ = std::thread::Builder::new().name("account-signout".into()).spawn(move || {
                        if let Err(e) = client.sign_out(&token) {
                            log::info!("аккаунт: выход на сервере не подтверждён: {e:?}");
                        }
                    });
                }
                self.clear(db);
                self.set_message(tr("Вы вышли из аккаунта").to_owned(), false);
            }
            // Синхронизацию запускает ядро (`service/sync.rs`), сюда команда не доходит.
            AccountCommand::SyncNow => {}
            AccountCommand::SignInWith { provider } => self.start_browser_sign_in(provider),
            AccountCommand::CancelSignIn => self.cancel_browser_sign_in(),
            AccountCommand::SetAvatar { path } => self.set_avatar(&path),
            AccountCommand::RemoveAvatar => self.remove_avatar(db),
            AccountCommand::SetDisplayName { name } => self.set_display_name(db, &name),
        }
        vec![self.state_event()]
    }

    /// Вход через Google или GitHub: откроется браузер, ответ придёт на локальный адрес.
    fn start_browser_sign_in(&mut self, provider: OAuthProvider) {
        self.abort_browser_wait();
        self.generation += 1;
        let generation = self.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        self.busy = true;
        self.waiting_browser = true;
        self.signing_with = provider.id();
        self.cancel = Some(Arc::clone(&cancel));
        self.set_message(String::new(), false);
        if !self.spawn("account-oauth", move |c| AccountMsg::SignedIn {
            generation,
            result: sign_in_in_browser(&c, provider, &cancel),
        }) {
            self.busy = false;
            self.waiting_browser = false;
            self.cancel = None;
            self.set_message(tr("Не удалось запустить вход").to_owned(), true);
        }
    }

    /// Отмена ожидания браузера. Без ожидания ничего не трогаем (чтобы не сорвать вход по паролю).
    fn cancel_browser_sign_in(&mut self) {
        if !self.waiting_browser {
            return;
        }
        self.abort_browser_wait();
        self.generation += 1;
        self.busy = false;
        self.waiting_browser = false;
        self.set_message(String::new(), false);
    }

    /// Поднимает флаг отмены текущего ожидания браузера (если оно есть).
    fn abort_browser_wait(&mut self) {
        if let Some(flag) = self.cancel.take() {
            flag.store(true, Ordering::SeqCst);
        }
    }

    /// Новая аватарка: уменьшаем, сохраняем на устройстве и отправляем в облако.
    fn set_avatar(&mut self, source: &Path) {
        if self.email.is_none() {
            self.set_message(tr("Сначала войдите в аккаунт").to_owned(), true);
            return;
        }
        let Some(png) = avatar_png(source) else {
            self.set_message(tr("Не удалось открыть картинку").to_owned(), true);
            return;
        };
        if let Err(e) = write_avatar_file(&self.avatar_file(), &png) {
            log::warn!("аватарка не сохранена: {e}");
            self.set_message(tr("Не удалось сохранить аватарку на этом устройстве").to_owned(), true);
            return;
        }
        self.avatar_rev += 1;
        self.avatar_op += 1;
        let old = self.avatar_remote.clone();
        match (self.access_token().map(str::to_owned), self.user_id.clone()) {
            (Some(token), Some(uid)) => {
                self.avatar_pending = false;
                self.set_message(String::new(), false);
                self.spawn_avatar(token, uid, png, old);
            }
            _ => {
                self.avatar_pending = true;
                self.set_message(
                    tr("Аватарка сохранена на этом устройстве; в облако отправим позже").to_owned(),
                    false,
                );
            }
        }
    }

    /// Отправка аватарки в фоне; итог придёт через `AvatarSaved`.
    fn spawn_avatar(&mut self, token: String, user_id: String, png: Vec<u8>, old: String) {
        let generation = self.generation;
        let op = self.avatar_op;
        if !self.spawn_profile("account-avatar", move |p| AccountMsg::AvatarSaved {
            generation,
            op,
            result: upload_avatar_chain(&p, &token, &user_id, &png, &old),
        }) {
            self.set_message(tr("Не удалось отправить аватарку").to_owned(), true);
        }
    }

    /// Убрать аватарку: на этом устройстве сразу, в облаке — в фоне.
    fn remove_avatar(&mut self, db: &Db) {
        remove_file_quietly(&self.avatar_file());
        self.avatar_pending = false;
        self.avatar_rev += 1;
        self.avatar_op += 1;
        let old = std::mem::take(&mut self.avatar_remote);
        save(db, KEY_AVATAR_REMOTE, "");
        if let Some(token) = self.access_token().map(str::to_owned) {
            self.fire("account-avatar-remove", move |p| {
                if let Err(e) = p.upsert(&token, None, Some(None)) {
                    log::info!("аккаунт: аватарка не убрана в профиле: {e:?}");
                }
                if !old.is_empty()
                    && let Err(e) = p.delete_avatar(&token, &old)
                {
                    log::info!("аккаунт: аватарка не удалена из хранилища: {e:?}");
                }
            });
        }
        self.set_message(tr("Аватарка удалена").to_owned(), false);
    }

    /// Имя для меню аккаунта. Пустое имя — снова будет имя из профиля провайдера или почта.
    fn set_display_name(&mut self, db: &Db, raw: &str) {
        let name: String = raw.trim().chars().take(NAME_MAX).collect();
        self.display_name = (!name.is_empty()).then(|| name.clone());
        save(db, KEY_DISPLAY_NAME, &name);
        if let Some(token) = self.access_token().map(str::to_owned) {
            self.fire("account-name", move |p| {
                if let Err(e) = p.upsert(&token, Some(&name), None) {
                    log::info!("аккаунт: имя не отправлено в облако: {e:?}");
                }
            });
        }
        self.set_message(tr("Имя сохранено").to_owned(), false);
    }

    /// Забыть вход на этом устройстве.
    fn clear(&mut self, db: &Db) {
        self.generation += 1;
        self.abort_browser_wait();
        self.busy = false;
        self.waiting_browser = false;
        self.refreshing = false;
        self.retry_at = None;
        self.session = None;
        self.refresh_token = None;
        self.email = None;
        self.user_id = None;
        self.display_name = None;
        self.provider.clear();
        self.oauth_name = None;
        self.avatar_pending = false;
        self.profile_loaded = false;
        self.avatar_rev += 1;
        remove_file_quietly(&self.avatar_file());
        self.avatar_remote.clear();
        save(db, KEY_PROVIDER, "");
        if let Err(e) = self.credentials.delete(&self.credential_user) {
            log::warn!("аккаунт: токен не удалён из хранилища секретов: {e}");
        }
        save(db, KEY_EMAIL, "");
        save(db, KEY_USER_ID, "");
        save(db, KEY_DISPLAY_NAME, "");
        save(db, KEY_AVATAR_REMOTE, "");
    }

    /// Новая сессия: сохранить токен продления, почту и идентификатор пользователя.
    fn accept(&mut self, db: &Db, session: Session) {
        if let Err(e) = self.credentials.set(&self.credential_user, &session.refresh_token) {
            log::warn!("аккаунт: токен не сохранён в хранилище секретов: {e}");
            self.set_message(tr("Вход выполнен, но не сохранён: после перезапуска войдите снова").to_owned(), true);
        }
        let email =
            if session.email.is_empty() { self.email.clone().unwrap_or_default() } else { session.email.clone() };
        save(db, KEY_EMAIL, &email);
        save(db, KEY_USER_ID, &session.user_id);
        self.email = Some(email);
        if !session.user_id.is_empty() {
            self.user_id = Some(session.user_id.clone());
        }
        // Способ, которым вошли здесь, известен точно; ответ сервера нужен только для прежних входов.
        if self.provider.is_empty() {
            self.provider = session.provider.clone();
        }
        save(db, KEY_PROVIDER, &self.provider);
        self.oauth_name = (!session.display_name.is_empty()).then(|| session.display_name.clone());
        self.refresh_token = Some(session.refresh_token.clone());
        self.session = Some(session);
        self.retry_at = None;
        self.after_session();
    }

    /// После нового или продлённого токена: профиль (один раз за запуск) и отложенная аватарка.
    fn after_session(&mut self) {
        let Some(session) = self.session.as_ref() else { return };
        let token = session.access_token.clone();
        if !self.profile_loaded {
            let generation = self.generation;
            let known = self.avatar_remote.clone();
            let have_file = self.avatar_file().is_file();
            let t = token.clone();
            self.profile_loaded = self.spawn_profile("account-profile", move |p| AccountMsg::ProfileLoaded {
                generation,
                result: load_profile(&p, &t, &known, have_file),
            });
        }
        if self.avatar_pending {
            match (std::fs::read(self.avatar_file()), self.user_id.clone()) {
                (Ok(png), Some(uid)) => {
                    let old = self.avatar_remote.clone();
                    self.spawn_avatar(token, uid, png, old);
                }
                (Err(_), _) => self.avatar_pending = false,
                _ => {}
            }
        }
    }

    /// Применяет профиль из облака: имя, аватарку (запись файла или удаление, если в облаке её убрали).
    fn apply_profile(&mut self, db: &Db, profile: Option<Profile>, avatar: Option<Vec<u8>>) {
        let Some(profile) = profile else { return };
        if let Some(name) = profile.display_name {
            let name = name.trim().to_owned();
            self.display_name = (!name.is_empty()).then(|| name.clone());
            save(db, KEY_DISPLAY_NAME, &name);
        }
        match (profile.avatar_path, avatar) {
            (Some(path), Some(bytes)) if !self.avatar_pending => match write_avatar_file(&self.avatar_file(), &bytes) {
                Ok(()) => {
                    save(db, KEY_AVATAR_REMOTE, &path);
                    self.avatar_remote = path;
                    self.avatar_rev += 1;
                }
                Err(e) => log::warn!("аватарка из облака не сохранена: {e}"),
            },
            (None, _) if !self.avatar_pending && !self.avatar_remote.is_empty() => {
                // В облаке аватарку убрали (с другого устройства).
                remove_file_quietly(&self.avatar_file());
                self.avatar_remote.clear();
                save(db, KEY_AVATAR_REMOTE, "");
                self.avatar_rev += 1;
            }
            _ => {}
        }
    }

    /// Ответ рабочего потока.
    pub fn on_msg(&mut self, db: &Db, msg: AccountMsg) -> Vec<CoreEvent> {
        match msg {
            AccountMsg::SignedIn { generation, result } => {
                if generation != self.generation {
                    return Vec::new();
                }
                self.busy = false;
                self.waiting_browser = false;
                self.cancel = None;
                match result {
                    Ok(session) => {
                        self.provider = self.signing_with.to_owned();
                        self.set_message(String::new(), false);
                        self.accept(db, session);
                    }
                    Err(e) => self.set_message(error_text(&e), true),
                }
            }
            AccountMsg::Refreshed { generation, result } => {
                // Ответ устаревшего поколения не должен сбрасывать флаг текущего продления.
                if generation != self.generation {
                    return Vec::new();
                }
                self.refreshing = false;
                match result {
                    Ok(session) => self.accept(db, session),
                    Err(e) if e.is_transient() || matches!(e, AuthError::Other(..)) => {
                        log::info!("аккаунт: продление отложено: {e:?}");
                        self.retry_at = Some(Instant::now() + RETRY_AFTER);
                        return Vec::new();
                    }
                    Err(e) => {
                        log::info!("аккаунт: сессия не продлена: {e:?}");
                        self.clear(db);
                        self.set_message(error_text(&AuthError::SessionExpired), true);
                    }
                }
            }
            AccountMsg::SignedUp { generation, email, result } => {
                if generation != self.generation {
                    return Vec::new();
                }
                self.busy = false;
                match result {
                    Ok(SignUpOutcome::SignedIn(session)) => {
                        self.provider = "email".to_owned();
                        self.set_message(String::new(), false);
                        self.accept(db, session);
                    }
                    Ok(SignUpOutcome::ConfirmEmail) => self.set_message(
                        trf("Письмо отправлено на {}. Откройте ссылку из письма, затем нажмите «Войти»", &[&email]),
                        false,
                    ),
                    Err(e) => self.set_message(error_text(&e), true),
                }
            }
            AccountMsg::ResetSent { generation, email, result } => {
                if generation != self.generation {
                    return Vec::new();
                }
                self.busy = false;
                match result {
                    Ok(()) => self.set_message(
                        trf("Если {} зарегистрирован, на него придёт письмо со ссылкой для нового пароля", &[&email]),
                        false,
                    ),
                    Err(e) => self.set_message(error_text(&e), true),
                }
            }
            AccountMsg::ProfileLoaded { generation, result } => {
                if generation != self.generation {
                    return Vec::new();
                }
                match result {
                    Ok((profile, avatar)) => self.apply_profile(db, profile, avatar),
                    Err(e) => log::info!("аккаунт: профиль не загружен: {e:?}"),
                }
            }
            AccountMsg::AvatarSaved { generation, op, result } => {
                if generation != self.generation {
                    return Vec::new();
                }
                match result {
                    Ok(path) if op != self.avatar_op => {
                        // Аватарку сменили или убрали, пока шла загрузка: локально этот путь не применяем.
                        // Если файла нет — её убрали, а загрузка уже записала путь в профиль: снимаем его снова.
                        if !self.avatar_file().is_file()
                            && let Some(token) = self.access_token().map(str::to_owned)
                        {
                            self.fire("account-avatar-cleanup", move |p| {
                                if let Err(e) = p.upsert(&token, None, Some(None)) {
                                    log::info!("аккаунт: аватарка не убрана в профиле: {e:?}");
                                }
                                if let Err(e) = p.delete_avatar(&token, &path) {
                                    log::info!("аккаунт: аватарка не удалена из хранилища: {e:?}");
                                }
                            });
                        }
                    }
                    Ok(path) => {
                        self.avatar_pending = false;
                        save(db, KEY_AVATAR_REMOTE, &path);
                        self.avatar_remote = path;
                        self.set_message(tr("Аватарка сохранена").to_owned(), false);
                    }
                    Err(e) => {
                        if matches!(e, AuthError::SessionExpired) {
                            self.force_refresh();
                        }
                        // После продления сессии аватарка отправится заново (`avatar_pending`).
                        self.avatar_pending = e.is_transient() || matches!(e, AuthError::SessionExpired);
                        self.set_message(error_text(&e), true);
                    }
                }
            }
        }
        vec![self.state_event()]
    }

    /// Продлевает сессию, если она есть и скоро истечёт (или ещё не продлена в этом запуске).
    /// Вызывается ядром при каждом событии и по тишине.
    pub fn tick(&mut self) {
        if self.refreshing || self.busy {
            return;
        }
        let Some(token) = self.refresh_token.clone() else { return };
        if self.session.as_ref().is_some_and(|s| !s.needs_refresh(cloud::now_secs(), REFRESH_MARGIN_SECS)) {
            return;
        }
        if self.retry_at.is_some_and(|t| Instant::now() < t) {
            return;
        }
        let generation = self.generation;
        self.refreshing =
            self.spawn("account-refresh", move |c| AccountMsg::Refreshed { generation, result: c.refresh(&token) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources_cfg::MemoryCredentials;
    use std::sync::mpsc;

    #[test]
    fn email_check() {
        assert!(looks_like_email("name@mail.ru"));
        assert!(looks_like_email("a.b+c@sub.example.com"));
        for bad in ["", "name", "@mail.ru", "name@", "name@mail", "name@.ru", "name@mail.", "a b@mail.ru", "a@b@c.ru"] {
            assert!(!looks_like_email(bad), "{bad}");
        }
    }

    /// Ядро без сети: сервер на закрытом порту, секреты в памяти, сообщения — в канал.
    fn runtime(db: &Db, creds: Arc<MemoryCredentials>, dir: &Path) -> (AccountRuntime, mpsc::Receiver<AccountMsg>) {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        let rt = AccountRuntime::new(
            db,
            Config::new(&format!("http://127.0.0.1:{port}"), "k"),
            creds,
            Arc::new(move |m| {
                let _ = tx.send(m);
            }),
            dir.to_path_buf(),
        );
        (rt, rx)
    }

    fn session(refresh: &str) -> Session {
        Session {
            access_token: "at".into(),
            refresh_token: refresh.into(),
            expires_at: cloud::now_secs() + 3600,
            user_id: "u-1".into(),
            email: "me@mail.ru".into(),
            display_name: String::new(),
            provider: "google".into(),
        }
    }

    /// Войти (минуя сеть): принять сессию, как если бы сервер её выдал.
    fn sign_in_fake(db: &Db, rt: &mut AccountRuntime, s: Session) {
        let g = rt.generation;
        rt.on_msg(db, AccountMsg::SignedIn { generation: g, result: Ok(s) });
    }

    #[test]
    fn avatar_upload_finished_after_removal_is_not_applied() {
        let db = Db::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut rt, _rx) = runtime(&db, Arc::default(), dir.path());
        let g = rt.generation;
        rt.avatar_remote = "old/a.png".into();
        // Загрузка начата, затем аватарку убрали: её ответ с прежним номером действия.
        let op = rt.avatar_op;
        rt.handle(&db, AccountCommand::RemoveAvatar);
        rt.on_msg(&db, AccountMsg::AvatarSaved { generation: g, op, result: Ok("new/b.png".into()) });
        assert!(rt.avatar_remote.is_empty(), "удалённая аватарка не должна вернуться");
    }

    #[test]
    fn invalid_input_is_rejected_without_network() {
        let db = Db::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut rt, rx) = runtime(&db, Arc::default(), dir.path());
        rt.handle(&db, AccountCommand::SignIn { email: "nope".into(), password: "x".into() });
        assert!(rt.status().error && !rt.status().busy);
        rt.handle(&db, AccountCommand::SignUp { email: "me@mail.ru".into(), password: "123".into() });
        assert!(rt.status().error && !rt.status().busy);
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
    }

    #[test]
    fn sign_in_success_persists_and_sign_out_clears() {
        let db = Db::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let creds = Arc::new(MemoryCredentials::default());
        let (mut rt, _rx) = runtime(&db, creds.clone(), dir.path());
        rt.handle(&db, AccountCommand::SignIn { email: "me@mail.ru".into(), password: "secret1".into() });
        assert!(rt.status().busy);
        let generation = rt.generation;
        rt.on_msg(&db, AccountMsg::SignedIn { generation, result: Ok(session("r1")) });
        let st = rt.status();
        assert_eq!(st.email.as_deref(), Some("me@mail.ru"));
        assert!(!st.busy && !st.error);
        assert_eq!(rt.access_token(), Some("at"));
        assert_eq!(st.provider, "email", "вошли паролем, хотя сервер называет Google");
        assert_eq!(creds.get(&rt.credential_user).unwrap().as_deref(), Some("r1"));
        assert_eq!(db.get_setting(KEY_USER_ID).unwrap().as_deref(), Some("u-1"));

        // Перезапуск с той же папкой данных: вход восстановлен, токен — из хранилища.
        let (rt2, _rx2) = runtime(&db, creds.clone(), dir.path());
        assert_eq!(rt2.status().email.as_deref(), Some("me@mail.ru"));
        assert_eq!(rt2.status().provider, "email");
        assert_eq!(rt2.refresh_token.as_deref(), Some("r1"));
        assert_eq!(rt2.access_token(), None);

        rt.handle(&db, AccountCommand::SignOut);
        assert_eq!(rt.status().email, None);
        assert_eq!(rt.status().provider, "");
        assert_eq!(creds.get(&rt.credential_user).unwrap(), None);
        assert_eq!(db.get_setting(KEY_EMAIL).unwrap().as_deref(), Some(""));
    }

    #[test]
    fn separate_data_dirs_use_separate_credentials() {
        let creds = Arc::new(MemoryCredentials::default());
        let a = Db::open_in_memory().unwrap();
        let b = Db::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (ra, _x) = runtime(&a, creds.clone(), dir.path());
        let (rb, _y) = runtime(&b, creds, dir.path());
        assert_ne!(ra.credential_user, rb.credential_user);
    }

    #[test]
    fn stale_answers_are_ignored() {
        let db = Db::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut rt, _rx) = runtime(&db, Arc::default(), dir.path());
        rt.handle(&db, AccountCommand::SignIn { email: "me@mail.ru".into(), password: "secret1".into() });
        let old = rt.generation;
        rt.handle(&db, AccountCommand::SignOut);
        assert!(rt.on_msg(&db, AccountMsg::SignedIn { generation: old, result: Ok(session("r1")) }).is_empty());
        assert_eq!(rt.status().email, None);
    }

    #[test]
    fn refresh_rotates_token_and_expired_session_signs_out() {
        let db = Db::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let creds = Arc::new(MemoryCredentials::default());
        let (mut rt, rx) = runtime(&db, creds.clone(), dir.path());
        let g = rt.generation;
        rt.on_msg(&db, AccountMsg::SignedIn { generation: g, result: Ok(session("r1")) });

        rt.on_msg(&db, AccountMsg::Refreshed { generation: g, result: Ok(session("r2")) });
        assert_eq!(creds.get(&rt.credential_user).unwrap().as_deref(), Some("r2"));

        // Сбой связи: вход сохраняется, повтор позже.
        rt.on_msg(&db, AccountMsg::Refreshed { generation: g, result: Err(AuthError::Network("x".into())) });
        assert_eq!(rt.status().email.as_deref(), Some("me@mail.ru"));
        assert!(rt.retry_at.is_some());

        // Токен отозван: выходим и говорим об этом.
        rt.on_msg(&db, AccountMsg::Refreshed { generation: g, result: Err(AuthError::SessionExpired) });
        let st = rt.status();
        assert_eq!(st.email, None);
        assert!(st.error);
        assert_eq!(creds.get(&rt.credential_user).unwrap(), None);
        drop(rx);
    }

    /// Ответ продления прежнего поколения (до выхода) не сбрасывает продление нового входа.
    #[test]
    fn stale_refresh_answer_keeps_current_refresh_flag() {
        let db = Db::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut rt, _rx) = runtime(&db, Arc::default(), dir.path());
        sign_in_fake(&db, &mut rt, session("r1"));
        let old = rt.generation;
        rt.handle(&db, AccountCommand::SignOut);
        sign_in_fake(&db, &mut rt, session("r2"));
        // Новое продление уже в полёте.
        rt.refreshing = true;
        rt.on_msg(&db, AccountMsg::Refreshed { generation: old, result: Ok(session("r3")) });
        assert!(rt.refreshing);
    }

    /// Истёкшая сессия при отправке аватарки: аватарка остаётся в очереди до продления.
    #[test]
    fn avatar_stays_pending_after_session_expired() {
        let db = Db::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut rt, _rx) = runtime(&db, Arc::default(), dir.path());
        sign_in_fake(&db, &mut rt, session("r1"));
        rt.avatar_pending = true;
        let g = rt.generation;
        let op = rt.avatar_op;
        rt.on_msg(&db, AccountMsg::AvatarSaved { generation: g, op, result: Err(AuthError::SessionExpired) });
        assert!(rt.avatar_pending);
    }

    #[test]
    fn tick_refreshes_restored_session_and_network_failure_keeps_login() {
        let db = Db::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let creds = Arc::new(MemoryCredentials::default());
        {
            let (mut rt, _rx) = runtime(&db, creds.clone(), dir.path());
            let g = rt.generation;
            rt.on_msg(&db, AccountMsg::SignedIn { generation: g, result: Ok(session("r1")) });
        }
        let (mut rt, rx) = runtime(&db, creds, dir.path());
        rt.tick();
        assert!(rt.refreshing);
        let msg = rx.recv_timeout(Duration::from_secs(10)).expect("продление должно ответить");
        assert!(matches!(&msg, AccountMsg::Refreshed { result: Err(AuthError::Network(_)), .. }));
        rt.on_msg(&db, msg);
        assert_eq!(rt.status().email.as_deref(), Some("me@mail.ru"));
        // До паузы повтора второй попытки нет.
        rt.tick();
        assert!(!rt.refreshing);
    }

    #[test]
    fn display_name_falls_back_to_provider_name_then_to_email() {
        let db = Db::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut rt, _rx) = runtime(&db, Arc::default(), dir.path());
        let mut s = session("r1");
        s.display_name = "Иван".into();
        sign_in_fake(&db, &mut rt, s);
        assert_eq!(rt.status().display_name, "Иван");

        rt.handle(&db, AccountCommand::SetDisplayName { name: "  Анна  ".into() });
        assert_eq!(rt.status().display_name, "Анна");
        assert_eq!(db.get_setting(KEY_DISPLAY_NAME).unwrap().as_deref(), Some("Анна"));

        rt.handle(&db, AccountCommand::SetDisplayName { name: "   ".into() });
        assert_eq!(rt.status().display_name, "Иван", "пустое имя — снова имя провайдера");

        // Без имени провайдера — часть почты до «@».
        rt.handle(&db, AccountCommand::SignOut);
        sign_in_fake(&db, &mut rt, session("r2"));
        assert_eq!(rt.status().display_name, "me");
    }

    #[test]
    fn name_is_cut_to_limit() {
        let db = Db::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut rt, _rx) = runtime(&db, Arc::default(), dir.path());
        sign_in_fake(&db, &mut rt, session("r1"));
        rt.handle(&db, AccountCommand::SetDisplayName { name: "я".repeat(60) });
        assert_eq!(rt.status().display_name.chars().count(), NAME_MAX);
    }

    #[test]
    fn avatar_needs_login() {
        let db = Db::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut rt, _rx) = runtime(&db, Arc::default(), dir.path());
        let src = dir.path().join("src.png");
        image::RgbImage::from_pixel(64, 64, image::Rgb([1, 2, 3])).save(&src).unwrap();
        rt.handle(&db, AccountCommand::SetAvatar { path: src });
        let st = rt.status();
        assert!(st.error);
        assert_eq!(st.avatar, None);
        assert!(!dir.path().join(AVATAR_DIR).join(AVATAR_FILE).exists());
    }

    #[test]
    fn avatar_is_saved_as_square_png_and_bumps_revision() {
        let db = Db::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut rt, _rx) = runtime(&db, Arc::default(), dir.path());
        sign_in_fake(&db, &mut rt, session("r1"));
        let src = dir.path().join("src.png");
        image::RgbImage::from_pixel(300, 200, image::Rgb([200, 30, 30])).save(&src).unwrap();

        let before = rt.status().avatar_rev;
        rt.handle(&db, AccountCommand::SetAvatar { path: src });
        let st = rt.status();
        assert!(st.avatar_rev > before);
        let file = st.avatar.expect("аватарка должна появиться сразу");
        assert_eq!(image::open(&file).unwrap().dimensions(), (AVATAR_SIDE, AVATAR_SIDE));
    }

    #[test]
    fn avatar_from_profile_is_stored_and_removed_when_cloud_drops_it() {
        let db = Db::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut rt, _rx) = runtime(&db, Arc::default(), dir.path());
        sign_in_fake(&db, &mut rt, session("r1"));

        let profile = Profile { display_name: Some("Bob".into()), avatar_path: Some("u-1/a.png".into()) };
        rt.apply_profile(&db, Some(profile), Some(vec![1, 2, 3]));
        let st = rt.status();
        assert_eq!(st.display_name, "Bob");
        assert!(st.avatar.is_some());
        assert_eq!(db.get_setting(KEY_AVATAR_REMOTE).unwrap().as_deref(), Some("u-1/a.png"));

        rt.apply_profile(&db, Some(Profile { display_name: None, avatar_path: None }), None);
        assert_eq!(rt.status().avatar, None);
        assert_eq!(db.get_setting(KEY_AVATAR_REMOTE).unwrap().as_deref(), Some(""));
        assert_eq!(rt.status().display_name, "Bob", "пустое имя в профиле не стирает локальное");
    }

    #[test]
    fn sign_out_clears_name_and_avatar() {
        let db = Db::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut rt, _rx) = runtime(&db, Arc::default(), dir.path());
        sign_in_fake(&db, &mut rt, session("r1"));
        rt.handle(&db, AccountCommand::SetDisplayName { name: "Анна".into() });
        rt.apply_profile(&db, None, None);
        let src = dir.path().join("src.png");
        image::RgbImage::from_pixel(32, 32, image::Rgb([9, 9, 9])).save(&src).unwrap();
        rt.handle(&db, AccountCommand::SetAvatar { path: src });
        assert!(rt.status().avatar.is_some());

        rt.handle(&db, AccountCommand::SignOut);
        let st = rt.status();
        assert_eq!(st.email, None);
        assert_eq!(st.display_name, "");
        assert_eq!(st.avatar, None);
        assert!(!dir.path().join(AVATAR_DIR).join(AVATAR_FILE).exists());
        assert_eq!(db.get_setting(KEY_DISPLAY_NAME).unwrap().as_deref(), Some(""));
    }

    #[test]
    fn cancel_browser_sign_in_resets_waiting_and_ignores_late_answer() {
        let db = Db::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut rt, rx) = runtime(&db, Arc::default(), dir.path());
        rt.handle(&db, AccountCommand::SignInWith { provider: OAuthProvider::Google });
        let st = rt.status();
        assert!(st.waiting_browser && st.busy);

        rt.handle(&db, AccountCommand::CancelSignIn);
        let st = rt.status();
        assert!(!st.waiting_browser && !st.busy);

        // Поток входа ответит (сервер на закрытом порту) — ответ устаревший, его игнорируем.
        let late = rx.recv_timeout(Duration::from_secs(10)).expect("поток входа должен ответить");
        assert!(rt.on_msg(&db, late).is_empty());
        assert_eq!(rt.status().email, None);
    }
}
