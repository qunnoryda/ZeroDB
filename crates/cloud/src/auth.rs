//! Supabase Auth (GoTrue) по REST: `signup`, `token`, `logout`, `recover`.
//!
//! Ответ при успехе — сессия: `access_token` (JWT, живёт около часа), `refresh_token` (одноразовый:
//! после продления приходит новый, старый больше не действует), `expires_at`/`expires_in`, `user`.
//! Ошибки приходят в двух видах: новый `{"code":400,"error_code":"…","msg":"…"}` и старый OAuth
//! `{"error":"invalid_grant","error_description":"…"}`; разбираются оба.

use serde_json::{Value, json};

use crate::{Config, now_secs, shared_agent};

/// Сессия входа. `Debug` написан вручную: токены в выводе скрыты.
#[derive(Clone, PartialEq, Eq)]
pub struct Session {
    pub access_token: String,
    pub refresh_token: String,
    /// Когда истекает `access_token`, unix-секунды.
    pub expires_at: i64,
    /// Идентификатор пользователя Supabase (UUID).
    pub user_id: String,
    pub email: String,
    /// Имя из профиля провайдера (Google/GitHub): `user_metadata`. Пусто, если в профиле его нет.
    pub display_name: String,
    /// Чем вошли последний раз по данным сервера: `google`, `github`, `email`. Пусто — не прислал.
    pub provider: String,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("expires_at", &self.expires_at)
            .field("user_id", &self.user_id)
            .field("email", &self.email)
            .finish_non_exhaustive()
    }
}

impl Session {
    /// Пора продлить: до конца жизни `access_token` осталось меньше `margin_secs`.
    pub fn needs_refresh(&self, now: i64, margin_secs: i64) -> bool {
        self.expires_at - margin_secs <= now
    }
}

/// Итог регистрации.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignUpOutcome {
    /// Подтверждение почты в проекте выключено: пользователь сразу вошёл.
    SignedIn(Session),
    /// Нужно перейти по ссылке из письма, потом войти. Supabase отвечает так же, если адрес уже
    /// зарегистрирован (чтобы по ответу нельзя было узнать чужие адреса).
    ConfirmEmail,
}

/// Ошибка Supabase Auth.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthError {
    /// Нет связи, таймаут, сбой TLS. Сессию при этом не сбрасываем.
    Network(String),
    /// Неверная почта или пароль.
    InvalidCredentials,
    /// Почта ещё не подтверждена.
    EmailNotConfirmed,
    /// Адрес уже зарегистрирован.
    UserExists,
    /// Пароль слишком простой; в строке — пояснение сервера (на английском, для журнала).
    WeakPassword(String),
    /// Неверный адрес почты.
    InvalidEmail,
    /// Слишком много запросов или писем подряд.
    RateLimited,
    /// Сессия больше не действует (токен продления отозван, использован или истёк): нужен вход.
    SessionExpired,
    /// Регистрация в проекте выключена.
    SignupDisabled,
    /// Сервер временно недоступен (5xx).
    Unavailable(u16),
    /// Прочее: код ответа и текст сервера (для журнала). Код 0 — ошибка на этой машине
    /// (например, не открылся приёмник входа), не ответ сервера.
    Other(u16, String),
    /// Вход через браузер отменён пользователем.
    Cancelled,
    /// Вход через браузер не завершён в отведённое время.
    BrowserTimeout,
    /// Провайдер (Google, GitHub) отказал во входе; в строке — его пояснение (для журнала).
    ProviderDenied(String),
    /// Этот способ входа не включён в проекте Supabase.
    ProviderDisabled,
}

impl AuthError {
    /// Повторить позже имеет смысл (связь, перегрузка сервера), а данные входа не виноваты.
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Network(_) | Self::RateLimited | Self::Unavailable(_))
    }
}

/// Разбор ошибки по коду ответа и телу.
pub fn parse_error(status: u16, body: &str) -> AuthError {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let code = v["error_code"].as_str().or_else(|| v["error"].as_str()).unwrap_or("");
    let text = v["msg"]
        .as_str()
        .or_else(|| v["error_description"].as_str())
        .or_else(|| v["message"].as_str())
        .unwrap_or("")
        .to_owned();
    match code {
        "invalid_credentials" => return AuthError::InvalidCredentials,
        "email_not_confirmed" => return AuthError::EmailNotConfirmed,
        "user_already_exists" | "email_exists" => return AuthError::UserExists,
        "weak_password" => return AuthError::WeakPassword(text),
        "email_address_invalid" | "email_address_not_authorized" => return AuthError::InvalidEmail,
        "over_request_rate_limit" | "over_email_send_rate_limit" => return AuthError::RateLimited,
        "signup_disabled" | "email_provider_disabled" => return AuthError::SignupDisabled,
        "refresh_token_not_found" | "refresh_token_already_used" | "session_not_found" | "session_expired"
        | "bad_jwt" | "user_not_found" => return AuthError::SessionExpired,
        _ => {}
    }
    // Старые ответы без `error_code`: `invalid_grant` с пояснением.
    let lower = text.to_lowercase();
    if code == "invalid_grant" {
        if lower.contains("email not confirmed") {
            return AuthError::EmailNotConfirmed;
        }
        if lower.contains("refresh token") {
            return AuthError::SessionExpired;
        }
        return AuthError::InvalidCredentials;
    }
    match status {
        429 => AuthError::RateLimited,
        500..=599 => AuthError::Unavailable(status),
        _ => AuthError::Other(status, text),
    }
}

/// Сессия из ответа `token` или `signup`; `None`, если токенов в ответе нет.
pub fn parse_session(body: &str, now: i64) -> Option<Session> {
    let v: Value = serde_json::from_str(body).ok()?;
    let access_token = v["access_token"].as_str().filter(|s| !s.is_empty())?.to_owned();
    let refresh_token = v["refresh_token"].as_str().filter(|s| !s.is_empty())?.to_owned();
    let expires_at = v["expires_at"]
        .as_i64()
        .or_else(|| v["expires_in"].as_i64().map(|s| now + s))
        .unwrap_or(now + 3600);
    let user = &v["user"];
    let meta = &user["user_metadata"];
    let display_name = ["full_name", "name", "user_name", "preferred_username"]
        .iter()
        .find_map(|key| meta[*key].as_str().map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("")
        .to_owned();
    Some(Session {
        access_token,
        refresh_token,
        expires_at,
        user_id: user["id"].as_str().unwrap_or("").to_owned(),
        email: user["email"].as_str().unwrap_or("").to_owned(),
        display_name,
        provider: last_provider(user),
    })
}

/// Способ последнего входа: из привязанных к аккаунту — тот, которым входили позже всего
/// (`last_sign_in_at` в ISO 8601, сравнивается как строка), иначе — тот, с которым аккаунт создан.
fn last_provider(user: &Value) -> String {
    user["identities"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| Some((i["last_sign_in_at"].as_str()?, i["provider"].as_str()?)))
        .max()
        .map(|(_, provider)| provider)
        .or_else(|| user["app_metadata"]["provider"].as_str())
        .unwrap_or("")
        .to_owned()
}

/// Клиент Supabase Auth. Дёшево клонируется (общий пул соединений).
#[derive(Clone)]
pub struct AuthClient {
    config: Config,
    agent: ureq::Agent,
}

impl AuthClient {
    pub fn new(config: Config) -> Self {
        Self { config, agent: shared_agent() }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// POST с JSON-телом; `bearer` — токен пользователя для методов, где он нужен.
    fn post(&self, path: &str, body: &Value, bearer: Option<&str>) -> Result<(u16, String), AuthError> {
        let url = self.config.auth_url(path);
        let mut req = self
            .agent
            .post(url.as_str())
            .header("apikey", self.config.key.as_str())
            .header("Content-Type", "application/json");
        if let Some(token) = bearer {
            req = req.header("Authorization", format!("Bearer {token}"));
        }
        let mut resp = req.send(body.to_string()).map_err(|e| AuthError::Network(e.to_string()))?;
        let status = resp.status().as_u16();
        let text = resp.body_mut().read_to_string().map_err(|e| AuthError::Network(e.to_string()))?;
        Ok((status, text))
    }

    fn session_from(&self, status: u16, body: &str) -> Result<Session, AuthError> {
        if !(200..300).contains(&status) {
            return Err(parse_error(status, body));
        }
        parse_session(body, now_secs()).ok_or_else(|| AuthError::Other(status, "в ответе нет сессии".into()))
    }

    /// Регистрация по почте и паролю.
    pub fn sign_up(&self, email: &str, password: &str) -> Result<SignUpOutcome, AuthError> {
        let (status, body) = self.post("signup", &json!({ "email": email, "password": password }), None)?;
        if !(200..300).contains(&status) {
            return Err(parse_error(status, &body));
        }
        Ok(match parse_session(&body, now_secs()) {
            Some(session) => SignUpOutcome::SignedIn(session),
            None => SignUpOutcome::ConfirmEmail,
        })
    }

    /// Вход по почте и паролю.
    pub fn sign_in(&self, email: &str, password: &str) -> Result<Session, AuthError> {
        let (status, body) =
            self.post("token?grant_type=password", &json!({ "email": email, "password": password }), None)?;
        self.session_from(status, &body)
    }

    /// Продление сессии. Возвращает новую сессию с новым `refresh_token`: его нужно сохранить вместо старого.
    pub fn refresh(&self, refresh_token: &str) -> Result<Session, AuthError> {
        let (status, body) =
            self.post("token?grant_type=refresh_token", &json!({ "refresh_token": refresh_token }), None)?;
        self.session_from(status, &body)
    }

    /// Выход: сервер отзывает токены продления этой сессии. `access_token` при этом доживает свой час.
    pub fn sign_out(&self, access_token: &str) -> Result<(), AuthError> {
        let (status, body) = self.post("logout?scope=local", &json!({}), Some(access_token))?;
        if (200..300).contains(&status) { Ok(()) } else { Err(parse_error(status, &body)) }
    }

    /// Письмо со ссылкой для нового пароля. Сервер отвечает одинаково и для незнакомого адреса.
    pub fn recover(&self, email: &str) -> Result<(), AuthError> {
        let (status, body) = self.post("recover", &json!({ "email": email }), None)?;
        if (200..300).contains(&status) { Ok(()) } else { Err(parse_error(status, &body)) }
    }

    /// Обмен кода из браузера на сессию (вход через Google/GitHub, PKCE). `verifier` — тот, чей
    /// `challenge` ушёл в адрес входа.
    pub fn exchange_code(&self, auth_code: &str, verifier: &str) -> Result<Session, AuthError> {
        let (status, body) = self.post(
            "token?grant_type=pkce",
            &json!({ "auth_code": auth_code, "code_verifier": verifier }),
            None,
        )?;
        self.session_from(status, &body)
    }

    /// Включён ли способ входа `provider` (`google`, `github`) в проекте: `GET …/auth/v1/settings`.
    pub fn provider_enabled(&self, provider: &str) -> Result<bool, AuthError> {
        let url = self.config.auth_url("settings");
        let mut resp = self
            .agent
            .get(url.as_str())
            .header("apikey", self.config.key.as_str())
            .call()
            .map_err(|e| AuthError::Network(e.to_string()))?;
        let status = resp.status().as_u16();
        let body = resp.body_mut().read_to_string().map_err(|e| AuthError::Network(e.to_string()))?;
        if !(200..300).contains(&status) {
            return Err(parse_error(status, &body));
        }
        let v: Value = serde_json::from_str(&body).map_err(|e| AuthError::Other(status, e.to_string()))?;
        Ok(v["external"][provider].as_bool().unwrap_or(false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::serve_once;
    use std::net::TcpListener;

    #[test]
    fn display_name_comes_from_first_non_empty_metadata_field() {
        let body = r#"{"access_token":"a","refresh_token":"r","expires_in":60,"user":{"id":"u","email":"e@x.y",
            "user_metadata":{"full_name":"  ","name":"Анна","user_name":"anna"}}}"#;
        assert_eq!(parse_session(body, 0).unwrap().display_name, "Анна");
        let bare = r#"{"access_token":"a","refresh_token":"r","expires_in":60,"user":{"id":"u"}}"#;
        assert_eq!(parse_session(bare, 0).unwrap().display_name, "");
    }

    #[test]
    fn provider_is_the_latest_identity_or_the_first_one() {
        let parse = |user: &str| {
            parse_session(&format!(r#"{{"access_token":"a","refresh_token":"r","user":{user}}}"#), 0).unwrap().provider
        };
        let two = r#"{"app_metadata":{"provider":"google"},"identities":[
            {"provider":"google","last_sign_in_at":"2026-12-01T10:00:00Z"},
            {"provider":"github","last_sign_in_at":"2026-12-20T10:00:00Z"}]}"#;
        assert_eq!(parse(two), "github");
        assert_eq!(parse(r#"{"app_metadata":{"provider":"google"}}"#), "google");
        assert_eq!(parse("{}"), "");
    }

    #[test]
    fn parses_session_with_expires_at() {
        let body = r#"{"access_token":"a.b.c","token_type":"bearer","expires_in":3600,"expires_at":1800000000,
            "refresh_token":"r1","user":{"id":"u-1","email":"me@example.com"}}"#;
        let s = parse_session(body, 100).unwrap();
        assert_eq!(s.access_token, "a.b.c");
        assert_eq!(s.refresh_token, "r1");
        assert_eq!(s.expires_at, 1_800_000_000);
        assert_eq!(s.user_id, "u-1");
        assert_eq!(s.email, "me@example.com");
    }

    #[test]
    fn session_without_expires_at_uses_expires_in() {
        let body = r#"{"access_token":"a","refresh_token":"r","expires_in":60,"user":{"id":"u"}}"#;
        assert_eq!(parse_session(body, 1000).unwrap().expires_at, 1060);
    }

    #[test]
    fn signup_user_without_tokens_is_not_a_session() {
        let body = r#"{"id":"u-1","email":"me@example.com","confirmation_sent_at":"2026-12-11T10:00:00Z"}"#;
        assert!(parse_session(body, 0).is_none());
    }

    #[test]
    fn session_debug_hides_tokens() {
        let s = Session {
            access_token: "secret-access".into(),
            refresh_token: "secret-refresh".into(),
            expires_at: 5,
            user_id: "u".into(),
            email: "e".into(),
            display_name: String::new(),
            provider: String::new(),
        };
        let text = format!("{s:?}");
        assert!(!text.contains("secret-access") && !text.contains("secret-refresh"));
        assert!(s.needs_refresh(0, 60));
        assert!(!s.needs_refresh(0, 1));
    }

    #[test]
    fn parses_new_style_errors() {
        let e = |code: &str| parse_error(400, &format!(r#"{{"code":400,"error_code":"{code}","msg":"x"}}"#));
        assert_eq!(e("invalid_credentials"), AuthError::InvalidCredentials);
        assert_eq!(e("email_not_confirmed"), AuthError::EmailNotConfirmed);
        assert_eq!(e("user_already_exists"), AuthError::UserExists);
        assert_eq!(e("email_exists"), AuthError::UserExists);
        assert_eq!(e("weak_password"), AuthError::WeakPassword("x".into()));
        assert_eq!(e("email_address_invalid"), AuthError::InvalidEmail);
        assert_eq!(e("over_email_send_rate_limit"), AuthError::RateLimited);
        assert_eq!(e("refresh_token_already_used"), AuthError::SessionExpired);
        assert_eq!(e("session_not_found"), AuthError::SessionExpired);
        assert_eq!(e("signup_disabled"), AuthError::SignupDisabled);
    }

    #[test]
    fn parses_old_style_and_status_errors() {
        let grant = |d: &str| parse_error(400, &format!(r#"{{"error":"invalid_grant","error_description":"{d}"}}"#));
        assert_eq!(grant("Invalid login credentials"), AuthError::InvalidCredentials);
        assert_eq!(grant("Email not confirmed"), AuthError::EmailNotConfirmed);
        assert_eq!(grant("Invalid Refresh Token: Already Used"), AuthError::SessionExpired);
        assert_eq!(parse_error(429, ""), AuthError::RateLimited);
        assert_eq!(parse_error(503, "<html>"), AuthError::Unavailable(503));
        assert_eq!(parse_error(418, r#"{"msg":"teapot"}"#), AuthError::Other(418, "teapot".into()));
        assert!(AuthError::Network("x".into()).is_transient());
        assert!(!AuthError::InvalidCredentials.is_transient());
    }

    #[test]
    fn sign_in_sends_key_and_credentials_and_reads_session() {
        let (addr, join) = serve_once(
            200,
            r#"{"access_token":"at","refresh_token":"rt","expires_in":3600,"user":{"id":"u-9","email":"a@b.c"}}"#,
        );
        let client = AuthClient::new(Config::new(&addr, "sb_publishable_test"));
        let s = client.sign_in("a@b.c", "pw123456").unwrap();
        assert_eq!((s.access_token.as_str(), s.refresh_token.as_str(), s.user_id.as_str()), ("at", "rt", "u-9"));
        let req = join.join().unwrap();
        assert!(req.starts_with("POST /auth/v1/token?grant_type=password "), "{req}");
        assert!(req.to_ascii_lowercase().contains("apikey: sb_publishable_test"));
        assert!(!req.to_ascii_lowercase().contains("authorization:"));
        assert!(req.contains(r#""email":"a@b.c""#) && req.contains(r#""password":"pw123456""#));
    }

    #[test]
    fn sign_up_with_confirmation_and_errors_over_http() {
        let (addr, join) = serve_once(200, r#"{"id":"u","email":"a@b.c","confirmation_sent_at":"now"}"#);
        let client = AuthClient::new(Config::new(&addr, "k"));
        assert_eq!(client.sign_up("a@b.c", "pw123456").unwrap(), SignUpOutcome::ConfirmEmail);
        assert!(join.join().unwrap().starts_with("POST /auth/v1/signup "));

        let (addr, join) = serve_once(400, r#"{"code":400,"error_code":"invalid_credentials","msg":"Invalid login credentials"}"#);
        let client = AuthClient::new(Config::new(&addr, "k"));
        assert_eq!(client.sign_in("a@b.c", "bad").unwrap_err(), AuthError::InvalidCredentials);
        join.join().unwrap();
    }

    #[test]
    fn sign_out_sends_bearer_token() {
        let (addr, join) = serve_once(204, "");
        let client = AuthClient::new(Config::new(&addr, "k"));
        client.sign_out("user-jwt").unwrap();
        let req = join.join().unwrap();
        assert!(req.starts_with("POST /auth/v1/logout?scope=local "));
        assert!(req.to_ascii_lowercase().contains("authorization: bearer user-jwt"));
    }

    #[test]
    fn pkce_exchange_and_provider_settings_over_http() {
        let (addr, join) = serve_once(
            200,
            r#"{"access_token":"at","refresh_token":"rt","expires_in":3600,"user":{"id":"u-2","email":"g@x.y"}}"#,
        );
        let client = AuthClient::new(Config::new(&addr, "k"));
        let s = client.exchange_code("code-1", "verifier-1").unwrap();
        assert_eq!(s.user_id, "u-2");
        let req = join.join().unwrap();
        assert!(req.starts_with("POST /auth/v1/token?grant_type=pkce "), "{req}");
        assert!(req.contains(r#""auth_code":"code-1""#) && req.contains(r#""code_verifier":"verifier-1""#));

        let settings = r#"{"external":{"google":true,"github":false}}"#;
        let (addr, join) = serve_once(200, settings);
        let client = AuthClient::new(Config::new(&addr, "k"));
        assert!(client.provider_enabled("google").unwrap());
        let req = join.join().unwrap();
        assert!(req.starts_with("GET /auth/v1/settings "), "{req}");

        let (addr, join) = serve_once(200, settings);
        let client = AuthClient::new(Config::new(&addr, "k"));
        assert!(!client.provider_enabled("github").unwrap());
        join.join().unwrap();

        let (addr, join) = serve_once(200, settings);
        let client = AuthClient::new(Config::new(&addr, "k"));
        assert!(!client.provider_enabled("apple").unwrap(), "нет поля — способ выключен");
        join.join().unwrap();
    }

    #[test]
    fn unreachable_server_is_network_error() {
        // Порт закрыт: соединение отклоняется сразу.
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let client = AuthClient::new(Config::new(&format!("http://127.0.0.1:{port}"), "k"));
        assert!(matches!(client.recover("a@b.c"), Err(AuthError::Network(_))));
    }

    #[test]
    fn truncated_body_is_network_error_not_success() {
        // Обрыв при чтении тела на 200 раньше давал «успех» (пустое тело → подтверждение почты).
        let client = AuthClient::new(Config::new(&crate::testutil::serve_truncated(200), "k"));
        assert!(matches!(client.sign_up("a@b.c", "pw"), Err(AuthError::Network(_))));
    }
}
