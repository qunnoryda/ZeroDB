//! Профиль аккаунта: имя и аватарка.
//!
//! Имя и путь к аватарке лежат в таблице `public.profiles` (REST `…/rest/v1/profiles`, строка одна
//! на пользователя, правила доступа — только своя строка). Сама картинка — в приватном бакете
//! Storage `avatars` по пути `<user_id>/avatar-<время>.png`; читается и пишется с токеном пользователя.
//! Миграция — `server/supabase/migrations/0003_profiles_avatars.sql`.

use serde_json::{Value, json};

use crate::auth::{AuthError, parse_error};
use crate::{Config, now_secs, shared_agent};

/// Больше этого размера аватарку не принимаем (в бакете лимит тот же).
const AVATAR_LIMIT: u64 = 2 * 1024 * 1024;
const BUCKET: &str = "avatars";

/// Строка профиля из облака.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    /// Имя, которое задал пользователь; `None` — в облаке нет.
    pub display_name: Option<String>,
    /// Путь объекта в бакете `avatars`; `None` — аватарки нет.
    pub avatar_path: Option<String>,
}

/// Клиент профиля. Дёшево клонируется (общий пул соединений).
#[derive(Clone)]
pub struct ProfileClient {
    config: Config,
    agent: ureq::Agent,
}

impl ProfileClient {
    pub fn new(config: Config) -> Self {
        Self { config, agent: shared_agent() }
    }

    fn rest_url(&self, path: &str) -> String {
        format!("{}/rest/v1/{}", self.config.url, path)
    }

    /// Адрес объекта. `prefix` — `object` (загрузка, удаление) или `object/authenticated` (чтение).
    fn object_url(&self, prefix: &str, path: &str) -> String {
        format!("{}/storage/v1/{prefix}/{BUCKET}/{path}", self.config.url)
    }

    /// Строка профиля вошедшего пользователя; `None` — строки ещё нет.
    pub fn get(&self, token: &str) -> Result<Option<Profile>, AuthError> {
        let url = self.rest_url("profiles?select=display_name,avatar_path");
        let mut resp = self
            .agent
            .get(url.as_str())
            .header("apikey", self.config.key.as_str())
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/json")
            .call()
            .map_err(network)?;
        let status = resp.status().as_u16();
        let body = resp.body_mut().read_to_string().map_err(network)?;
        check(status, &body)?;
        parse_profile(&body)
    }

    /// Записывает поля профиля; не переданные поля не меняются. `avatar_path = Some(None)` — убрать аватарку.
    /// `user_id` сервер берёт из токена (значение по умолчанию в таблице).
    pub fn upsert(
        &self,
        token: &str,
        display_name: Option<&str>,
        avatar_path: Option<Option<&str>>,
    ) -> Result<(), AuthError> {
        let mut fields = serde_json::Map::new();
        if let Some(name) = display_name {
            fields.insert("display_name".into(), json!(name));
        }
        if let Some(path) = avatar_path {
            fields.insert("avatar_path".into(), json!(path));
        }
        let url = self.rest_url("profiles?on_conflict=user_id");
        let mut resp = self
            .agent
            .post(url.as_str())
            .header("apikey", self.config.key.as_str())
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .header("Prefer", "resolution=merge-duplicates,return=minimal")
            .send(Value::Object(fields).to_string())
            .map_err(network)?;
        let status = resp.status().as_u16();
        let body = resp.body_mut().read_to_string().map_err(network)?;
        check(status, &body)
    }

    /// Загружает PNG в бакет под новым именем (`<user_id>/avatar-<время>.png`); возвращает путь объекта.
    pub fn upload_avatar(&self, token: &str, user_id: &str, png: &[u8]) -> Result<String, AuthError> {
        let path = format!("{user_id}/avatar-{}.png", now_secs());
        let url = self.object_url("object", &path);
        let mut resp = self
            .agent
            .post(url.as_str())
            .header("apikey", self.config.key.as_str())
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "image/png")
            .header("x-upsert", "true")
            .send(png)
            .map_err(network)?;
        let status = resp.status().as_u16();
        let body = resp.body_mut().read_to_string().map_err(network)?;
        check(status, &body)?;
        Ok(path)
    }

    /// Скачивает аватарку (не больше [`AVATAR_LIMIT`] байт).
    pub fn download_avatar(&self, token: &str, path: &str) -> Result<Vec<u8>, AuthError> {
        let url = self.object_url("object/authenticated", path);
        let mut resp = self
            .agent
            .get(url.as_str())
            .header("apikey", self.config.key.as_str())
            .header("Authorization", format!("Bearer {token}"))
            .call()
            .map_err(network)?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let body = resp.body_mut().read_to_string().map_err(network)?;
            return Err(check(status, &body).unwrap_err());
        }
        resp.body_mut()
            .with_config()
            .limit(AVATAR_LIMIT)
            .read_to_vec()
            // обрыв при чтении — сетевая ошибка (повторяема), а не «ответ сервера»
            .map_err(|e| AuthError::Network(format!("аватарка не прочитана: {e}")))
    }

    /// Удаляет объект аватарки.
    pub fn delete_avatar(&self, token: &str, path: &str) -> Result<(), AuthError> {
        let url = self.object_url("object", path);
        let mut resp = self
            .agent
            .delete(url.as_str())
            .header("apikey", self.config.key.as_str())
            .header("Authorization", format!("Bearer {token}"))
            .call()
            .map_err(network)?;
        let status = resp.status().as_u16();
        let body = resp.body_mut().read_to_string().map_err(network)?;
        check(status, &body)
    }
}

fn network(e: ureq::Error) -> AuthError {
    AuthError::Network(e.to_string())
}

/// Успешный ответ — `Ok`; 401 — сессия не действует; остальное — общий разбор ошибок Auth.
fn check(status: u16, body: &str) -> Result<(), AuthError> {
    if (200..300).contains(&status) {
        Ok(())
    } else if status == 401 {
        Err(AuthError::SessionExpired)
    } else {
        Err(parse_error(status, body))
    }
}

/// Первая строка ответа PostgREST (массив из одного элемента или пустой массив).
fn parse_profile(body: &str) -> Result<Option<Profile>, AuthError> {
    let v: Value =
        serde_json::from_str(body).map_err(|e| AuthError::Other(200, format!("профиль не разобран: {e}")))?;
    let Some(row) = v.as_array().and_then(|rows| rows.first()) else { return Ok(None) };
    Ok(Some(Profile {
        display_name: row["display_name"].as_str().map(str::to_owned),
        avatar_path: row["avatar_path"].as_str().map(str::to_owned),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::serve_once;
    use std::net::TcpListener;

    #[test]
    fn parses_profile_rows() {
        assert_eq!(parse_profile("[]").unwrap(), None);
        let p = parse_profile(r#"[{"display_name":"Анна","avatar_path":null}]"#).unwrap().unwrap();
        assert_eq!(p, Profile { display_name: Some("Анна".into()), avatar_path: None });
        let p = parse_profile(r#"[{"display_name":null,"avatar_path":"u/avatar-1.png"}]"#).unwrap().unwrap();
        assert_eq!(p.avatar_path.as_deref(), Some("u/avatar-1.png"));
        assert!(matches!(parse_profile("не json"), Err(AuthError::Other(200, _))));
    }

    #[test]
    fn get_sends_bearer_and_reads_first_row() {
        let (addr, join) = serve_once(200, r#"[{"display_name":"Bob","avatar_path":"u-1/avatar-5.png"}]"#);
        let client = ProfileClient::new(Config::new(&addr, "sb_publishable_test"));
        let p = client.get("user-jwt").unwrap().unwrap();
        assert_eq!(p.display_name.as_deref(), Some("Bob"));
        let req = join.join().unwrap().to_ascii_lowercase();
        assert!(req.starts_with("get /rest/v1/profiles?select=display_name,avatar_path "), "{req}");
        assert!(req.contains("apikey: sb_publishable_test"));
        assert!(req.contains("authorization: bearer user-jwt"));
    }

    #[test]
    fn upsert_sends_only_given_fields_with_merge_header() {
        let (addr, join) = serve_once(201, "");
        let client = ProfileClient::new(Config::new(&addr, "k"));
        client.upsert("t", Some("Анна"), Some(None)).unwrap();
        let req = join.join().unwrap();
        assert!(req.starts_with("POST /rest/v1/profiles?on_conflict=user_id "), "{req}");
        assert!(req.to_ascii_lowercase().contains("prefer: resolution=merge-duplicates,return=minimal"));
        assert!(req.contains(r#""display_name":"Анна""#), "{req}");
        assert!(req.contains(r#""avatar_path":null"#), "{req}");
        assert!(!req.contains("user_id\":"), "user_id клиент не передаёт: {req}");

        let (addr, join) = serve_once(201, "");
        let client = ProfileClient::new(Config::new(&addr, "k"));
        client.upsert("t", None, Some(Some("u/avatar-2.png"))).unwrap();
        let req = join.join().unwrap();
        assert!(req.contains(r#""avatar_path":"u/avatar-2.png""#));
        assert!(!req.contains("display_name"), "{req}");
    }

    #[test]
    fn upload_uses_user_folder_and_upsert_header() {
        let (addr, join) = serve_once(200, r#"{"Key":"avatars/u-1/x.png"}"#);
        let client = ProfileClient::new(Config::new(&addr, "k"));
        let path = client.upload_avatar("t", "u-1", b"PNGDATA").unwrap();
        assert!(path.starts_with("u-1/avatar-") && path.ends_with(".png"), "{path}");
        let req = join.join().unwrap();
        let lower = req.to_ascii_lowercase();
        assert!(req.starts_with(&format!("POST /storage/v1/object/avatars/{path} ")), "{req}");
        assert!(lower.contains("content-type: image/png"));
        assert!(lower.contains("x-upsert: true"));
        assert!(req.ends_with("PNGDATA"));
    }

    #[test]
    fn delete_and_download_paths() {
        let (addr, join) = serve_once(200, r#"{"message":"Successfully deleted"}"#);
        let client = ProfileClient::new(Config::new(&addr, "k"));
        client.delete_avatar("t", "u-1/avatar-1.png").unwrap();
        assert!(join.join().unwrap().starts_with("DELETE /storage/v1/object/avatars/u-1/avatar-1.png "));

        let (addr, join) = serve_once(200, "PNGDATA");
        let client = ProfileClient::new(Config::new(&addr, "k"));
        assert_eq!(client.download_avatar("t", "u-1/avatar-1.png").unwrap(), b"PNGDATA");
        assert!(join.join().unwrap().starts_with("GET /storage/v1/object/authenticated/avatars/u-1/avatar-1.png "));
    }

    #[test]
    fn expired_session_is_reported_as_such() {
        let (addr, join) = serve_once(401, r#"{"code":"PGRST301","message":"JWT expired"}"#);
        let client = ProfileClient::new(Config::new(&addr, "k"));
        assert_eq!(client.get("old").unwrap_err(), AuthError::SessionExpired);
        join.join().unwrap();
    }

    #[test]
    fn unreachable_server_is_network_error() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let client = ProfileClient::new(Config::new(&format!("http://127.0.0.1:{port}"), "k"));
        assert!(matches!(client.get("t"), Err(AuthError::Network(_))));
    }

    #[test]
    fn truncated_body_is_network_error() {
        let client = ProfileClient::new(Config::new(&crate::testutil::serve_truncated(200), "k"));
        assert!(matches!(client.upsert("t", Some("Анна"), None), Err(AuthError::Network(_))));
        let client = ProfileClient::new(Config::new(&crate::testutil::serve_truncated(200), "k"));
        assert!(matches!(client.download_avatar("t", "u/a.png"), Err(AuthError::Network(_))));
    }
}
