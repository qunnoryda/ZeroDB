//! Облако ZeroDB на Supabase.
//!
//! Вход в аккаунт (Supabase Auth, REST `…/auth/v1`): регистрация, вход по почте и паролю,
//! вход через Google и GitHub ([`oauth`]: PKCE и локальный приёмник на `127.0.0.1`), продление
//! сессии, выход, письмо для сброса пароля. Профиль (имя и аватарка, REST `…/rest/v1/profiles`
//! и Storage `avatars`) — [`profile`]. Синхронизация коллекции — REST `…/rest/v1`, таблицы с `uid`
//! из ADR 0002 ([`sync`]). Устройства в сети — WebSocket `…/realtime/v1` ([`realtime`], ADR 0004).
//!
//! Публичный ключ проекта (`sb_publishable_…`) хранится в программе: он открыт по замыслу Supabase,
//! данные защищают правила доступа в базе (Row Level Security). Секретный ключ сюда не попадает никогда.
//!
//! Все вызовы блокирующие: ядро делает их из рабочих потоков. Тексты для пользователя здесь не
//! пишутся — ошибки типизированы ([`AuthError`]), перевод на язык интерфейса делает ядро.

use std::sync::OnceLock;
use std::time::Duration;

pub mod auth;
pub mod oauth;
pub mod profile;
pub mod realtime;
pub mod sync;
#[cfg(test)]
mod testutil;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(25);

/// Общий HTTP-агент (один пул соединений) для клиентов с таймаутами 8/25 с.
fn shared_agent() -> ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT
        .get_or_init(|| {
            let config = ureq::Agent::config_builder()
                .timeout_connect(Some(CONNECT_TIMEOUT))
                .timeout_global(Some(TOTAL_TIMEOUT))
                .user_agent(concat!("ZeroDB/", env!("CARGO_PKG_VERSION")))
                // Коды ответа разбирают сами клиенты, а не библиотека.
                .http_status_as_error(false)
                .build();
            ureq::Agent::new_with_config(config)
        })
        .clone()
}

pub use auth::{AuthClient, AuthError, Session, SignUpOutcome};
pub use profile::{Profile, ProfileClient};
pub use realtime::{Device, DeviceLink, LinkEvent, PlaybackState, RemoteAction, RemoteCommand, RoomInfo, SharedQueue, SharedStatus, SharedTrack, Suggestion, register_device};
pub use sync::{MemoryServer, RestSync, SyncApi, SyncError, SyncRow};

/// Адрес проекта Supabase ZeroDB.
pub const PROJECT_URL: &str = "https://ycqrkheponoxuyypmxau.supabase.co";
/// Публичный ключ проекта (открытый, для заголовка `apikey`).
pub const PUBLISHABLE_KEY: &str = "sb_publishable_kaRelZ18zru8AghLMEKTWg_PGiAG96z";

/// Куда и с каким ключом обращаться.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// Адрес проекта без завершающего `/`.
    pub url: String,
    /// Публичный ключ проекта.
    pub key: String,
}

impl Config {
    /// Проект ZeroDB. Переменные окружения `ZERODB_SUPABASE_URL` и `ZERODB_SUPABASE_KEY`
    /// подменяют его (тестовый проект, свой сервер Supabase).
    pub fn from_env() -> Self {
        let env = |name: &str| std::env::var(name).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
        Self::new(
            env("ZERODB_SUPABASE_URL").as_deref().unwrap_or(PROJECT_URL),
            env("ZERODB_SUPABASE_KEY").as_deref().unwrap_or(PUBLISHABLE_KEY),
        )
    }

    pub fn new(url: &str, key: &str) -> Self {
        Self { url: url.trim().trim_end_matches('/').to_owned(), key: key.trim().to_owned() }
    }

    /// Адрес метода Supabase Auth, например `token?grant_type=password`.
    pub fn auth_url(&self, path: &str) -> String {
        format!("{}/auth/v1/{}", self.url, path.trim_start_matches('/'))
    }
}

/// Текущее время, unix-секунды.
pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_trims_url_and_builds_auth_paths() {
        let c = Config::new(" https://x.supabase.co/ ", " key ");
        assert_eq!(c.url, "https://x.supabase.co");
        assert_eq!(c.key, "key");
        assert_eq!(c.auth_url("/signup"), "https://x.supabase.co/auth/v1/signup");
        assert_eq!(c.auth_url("token?grant_type=password"), "https://x.supabase.co/auth/v1/token?grant_type=password");
    }

    #[test]
    fn built_in_key_is_publishable_not_secret() {
        assert!(PUBLISHABLE_KEY.starts_with("sb_publishable_"));
        assert!(PROJECT_URL.starts_with("https://"));
    }
}
