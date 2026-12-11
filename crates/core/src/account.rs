//! Аккаунт ZeroDB (облако Supabase): вход, регистрация, продление сессии, выход.
//!
//! Где что лежит:
//! - токен продления (`refresh_token`) — в Диспетчере учётных данных Windows, запись
//!   `zerodb-account:<device_id>`. `device_id` — случайный идентификатор этой папки данных
//!   (`account.device_id` в `kv_settings`), поэтому тестовый запуск с отдельной папкой данных
//!   не видит и не портит вход основного экземпляра;
//! - почта и идентификатор пользователя — `account.email`, `account.user_id` в `kv_settings`;
//! - короткоживущий `access_token` — только в памяти.
//!
//! Токен продления одноразовый: после каждого продления сервер выдаёт новый, и его нужно сохранить
//! до того, как он понадобится снова. Сеть — в рабочих потоках, итог приходит ядру через `AccountMsg`.
//! Без связи вход не сбрасывается: программа считает пользователя вошедшим и продлит сессию позже.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cloud::{AuthClient, AuthError, Config, Session, SignUpOutcome};
use core_model::i18n::{tr, trf};
use core_model::{AccountCommand, AccountStatus, CoreEvent};
use storage::Db;

use crate::sources_cfg::CredentialStore;

/// Ключи `kv_settings`.
pub const KEY_DEVICE: &str = "account.device_id";
pub const KEY_EMAIL: &str = "account.email";
pub const KEY_USER_ID: &str = "account.user_id";
/// Продлеваем сессию, когда до её конца остаётся меньше стольких секунд.
const REFRESH_MARGIN_SECS: i64 = 300;
/// Пауза перед повтором продления после сбоя связи.
const RETRY_AFTER: Duration = Duration::from_secs(60);
/// Минимальная длина пароля (как у Supabase по умолчанию).
pub const MIN_PASSWORD: usize = 6;

/// Сообщения рабочих потоков. Ответы устаревших действий (`generation`) отбрасываются.
pub enum AccountMsg {
    /// Вход по паролю.
    SignedIn { generation: u64, result: Result<Session, AuthError> },
    /// Продление сессии.
    Refreshed { generation: u64, result: Result<Session, AuthError> },
    SignedUp { generation: u64, email: String, result: Result<SignUpOutcome, AuthError> },
    ResetSent { generation: u64, email: String, result: Result<(), AuthError> },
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
        AuthError::Other(code, detail) => {
            log::warn!("аккаунт: ответ {code}: {detail}");
            trf("Сервер ZeroDB ответил ошибкой (код {})", &[code])
        }
    }
}

/// Случайный идентификатор (32 hex-символа) для имени записи в хранилище секретов.
fn random_id() -> String {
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

/// Состояние аккаунта в ядре. Все методы вызываются из потока ядра.
pub struct AccountRuntime {
    client: AuthClient,
    credentials: Arc<dyn CredentialStore>,
    /// Имя записи с токеном продления в хранилище секретов.
    credential_user: String,
    notify: Arc<dyn Fn(AccountMsg) + Send + Sync>,
    email: Option<String>,
    /// Идентификатор пользователя Supabase (для синхронизации: чья коллекция на этом устройстве).
    user_id: Option<String>,
    refresh_token: Option<String>,
    /// Действующая сессия (после входа или продления в этом запуске).
    session: Option<Session>,
    /// Идёт вход, регистрация или отправка письма (кнопки заблокированы).
    busy: bool,
    /// Идёт продление (фоново, кнопки не блокирует).
    refreshing: bool,
    retry_at: Option<Instant>,
    /// Растёт при входе, регистрации и выходе: ответы прежних действий игнорируются.
    generation: u64,
    message: String,
    error: bool,
}

impl AccountRuntime {
    /// Читает сохранённый вход. `notify` передаёт сообщения рабочих потоков в ядро.
    pub fn new(
        db: &Db,
        config: Config,
        credentials: Arc<dyn CredentialStore>,
        notify: Arc<dyn Fn(AccountMsg) + Send + Sync>,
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
        if refresh_token.is_none() && email.is_some() {
            user_id = None;
            // Почта есть, а токена нет (запись удалили вручную): считаем, что вход не выполнен.
            email = None;
            save(db, KEY_EMAIL, "");
            save(db, KEY_USER_ID, "");
        }
        Self {
            client: AuthClient::new(config),
            credentials,
            credential_user,
            notify,
            email,
            user_id,
            refresh_token,
            session: None,
            busy: false,
            refreshing: false,
            retry_at: None,
            generation: 0,
            message: String::new(),
            error: false,
        }
    }

    pub fn status(&self) -> AccountStatus {
        AccountStatus {
            email: self.email.clone(),
            busy: self.busy,
            message: self.message.clone(),
            error: self.error,
            sync: Default::default(),
        }
    }

    pub fn state_event(&self) -> CoreEvent {
        CoreEvent::Account(self.status())
    }

    /// Действующий токен доступа (для синхронизации); `None` — нет входа или сессия ещё не продлена.
    pub fn access_token(&self) -> Option<&str> {
        self.session
            .as_ref()
            .filter(|s| !s.needs_refresh(cloud::now_secs(), 30))
            .map(|s| s.access_token.as_str())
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
        }
        vec![self.state_event()]
    }

    /// Забыть вход на этом устройстве.
    fn clear(&mut self, db: &Db) {
        self.generation += 1;
        self.busy = false;
        self.refreshing = false;
        self.retry_at = None;
        self.session = None;
        self.refresh_token = None;
        self.email = None;
        self.user_id = None;
        if let Err(e) = self.credentials.delete(&self.credential_user) {
            log::warn!("аккаунт: токен не удалён из хранилища секретов: {e}");
        }
        save(db, KEY_EMAIL, "");
        save(db, KEY_USER_ID, "");
    }

    /// Новая сессия: сохранить токен продления, почту и идентификатор пользователя.
    fn accept(&mut self, db: &Db, session: Session) {
        if let Err(e) = self.credentials.set(&self.credential_user, &session.refresh_token) {
            log::warn!("аккаунт: токен не сохранён в хранилище секретов: {e}");
            self.set_message(tr("Вход выполнен, но не сохранён: после перезапуска войдите снова").to_owned(), true);
        }
        let email = if session.email.is_empty() { self.email.clone().unwrap_or_default() } else { session.email.clone() };
        save(db, KEY_EMAIL, &email);
        save(db, KEY_USER_ID, &session.user_id);
        self.email = Some(email);
        if !session.user_id.is_empty() {
            self.user_id = Some(session.user_id.clone());
        }
        self.refresh_token = Some(session.refresh_token.clone());
        self.session = Some(session);
        self.retry_at = None;
    }

    /// Ответ рабочего потока.
    pub fn on_msg(&mut self, db: &Db, msg: AccountMsg) -> Vec<CoreEvent> {
        match msg {
            AccountMsg::SignedIn { generation, result } => {
                if generation != self.generation {
                    return Vec::new();
                }
                self.busy = false;
                match result {
                    Ok(session) => {
                        self.set_message(String::new(), false);
                        self.accept(db, session);
                    }
                    Err(e) => self.set_message(error_text(&e), true),
                }
            }
            AccountMsg::Refreshed { generation, result } => {
                self.refreshing = false;
                if generation != self.generation {
                    return Vec::new();
                }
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
    fn runtime(db: &Db, creds: Arc<MemoryCredentials>) -> (AccountRuntime, mpsc::Receiver<AccountMsg>) {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        let rt = AccountRuntime::new(
            db,
            Config::new(&format!("http://127.0.0.1:{port}"), "k"),
            creds,
            Arc::new(move |m| {
                let _ = tx.send(m);
            }),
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
        }
    }

    #[test]
    fn invalid_input_is_rejected_without_network() {
        let db = Db::open_in_memory().unwrap();
        let (mut rt, rx) = runtime(&db, Arc::default());
        rt.handle(&db, AccountCommand::SignIn { email: "nope".into(), password: "x".into() });
        assert!(rt.status().error && !rt.status().busy);
        rt.handle(&db, AccountCommand::SignUp { email: "me@mail.ru".into(), password: "123".into() });
        assert!(rt.status().error && !rt.status().busy);
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
    }

    #[test]
    fn sign_in_success_persists_and_sign_out_clears() {
        let db = Db::open_in_memory().unwrap();
        let creds = Arc::new(MemoryCredentials::default());
        let (mut rt, _rx) = runtime(&db, creds.clone());
        rt.handle(&db, AccountCommand::SignIn { email: "me@mail.ru".into(), password: "secret1".into() });
        assert!(rt.status().busy);
        let generation = rt.generation;
        rt.on_msg(&db, AccountMsg::SignedIn { generation, result: Ok(session("r1")) });
        let st = rt.status();
        assert_eq!(st.email.as_deref(), Some("me@mail.ru"));
        assert!(!st.busy && !st.error);
        assert_eq!(rt.access_token(), Some("at"));
        assert_eq!(creds.get(&rt.credential_user).unwrap().as_deref(), Some("r1"));
        assert_eq!(db.get_setting(KEY_USER_ID).unwrap().as_deref(), Some("u-1"));

        // Перезапуск с той же папкой данных: вход восстановлен, токен — из хранилища.
        let (rt2, _rx2) = runtime(&db, creds.clone());
        assert_eq!(rt2.status().email.as_deref(), Some("me@mail.ru"));
        assert_eq!(rt2.refresh_token.as_deref(), Some("r1"));
        assert_eq!(rt2.access_token(), None);

        rt.handle(&db, AccountCommand::SignOut);
        assert_eq!(rt.status().email, None);
        assert_eq!(creds.get(&rt.credential_user).unwrap(), None);
        assert_eq!(db.get_setting(KEY_EMAIL).unwrap().as_deref(), Some(""));
    }

    #[test]
    fn separate_data_dirs_use_separate_credentials() {
        let creds = Arc::new(MemoryCredentials::default());
        let a = Db::open_in_memory().unwrap();
        let b = Db::open_in_memory().unwrap();
        let (ra, _x) = runtime(&a, creds.clone());
        let (rb, _y) = runtime(&b, creds);
        assert_ne!(ra.credential_user, rb.credential_user);
    }

    #[test]
    fn stale_answers_are_ignored() {
        let db = Db::open_in_memory().unwrap();
        let (mut rt, _rx) = runtime(&db, Arc::default());
        rt.handle(&db, AccountCommand::SignIn { email: "me@mail.ru".into(), password: "secret1".into() });
        let old = rt.generation;
        rt.handle(&db, AccountCommand::SignOut);
        assert!(rt.on_msg(&db, AccountMsg::SignedIn { generation: old, result: Ok(session("r1")) }).is_empty());
        assert_eq!(rt.status().email, None);
    }

    #[test]
    fn refresh_rotates_token_and_expired_session_signs_out() {
        let db = Db::open_in_memory().unwrap();
        let creds = Arc::new(MemoryCredentials::default());
        let (mut rt, rx) = runtime(&db, creds.clone());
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

    #[test]
    fn tick_refreshes_restored_session_and_network_failure_keeps_login() {
        let db = Db::open_in_memory().unwrap();
        let creds = Arc::new(MemoryCredentials::default());
        {
            let (mut rt, _rx) = runtime(&db, creds.clone());
            let g = rt.generation;
            rt.on_msg(&db, AccountMsg::SignedIn { generation: g, result: Ok(session("r1")) });
        }
        let (mut rt, rx) = runtime(&db, creds);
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
}
