//! Настройки адаптера (zerodb_ytdlp.json рядом с exe) и выбор cookies.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

const CONFIG_NAME: &str = "zerodb_ytdlp.json";

/// Папка, где лежит наш exe (там же yt-dlp.exe и конфиг).
pub fn app_dir() -> Option<PathBuf> {
    std::env::current_exe().ok()?.parent().map(Path::to_path_buf)
}

pub fn path() -> PathBuf {
    app_dir().unwrap_or_default().join(CONFIG_NAME)
}

/// Читает конфиг; при ошибке или не-объекте — пустой объект.
pub fn load(path: &Path) -> Value {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

pub fn save(path: &Path, cfg: &Value) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let text = serde_json::to_string_pretty(cfg).map_err(io::Error::other)?;
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)
}

fn non_empty_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// Запись аккаунта сервиса, если он подключён.
fn account<'a>(cfg: &'a Value, service: &str) -> Option<&'a Value> {
    cfg.get("accounts")?
        .get(service)
        .filter(|a| a.as_object().is_some_and(|o| !o.is_empty()))
}

/// Аргументы yt-dlp для cookies сервиса (пусто, если аккаунт не подключён).
pub fn cookie_args(cfg: &Value, service: &str) -> Vec<String> {
    let Some(acc) = account(cfg, service) else {
        return Vec::new();
    };
    if let Some(b) = non_empty_str(acc, "browser") {
        return vec!["--cookies-from-browser".into(), b.into()];
    }
    if let Some(f) = non_empty_str(acc, "cookies_file") {
        return vec!["--cookies".into(), f.into()];
    }
    Vec::new()
}

/// Имя профиля SoundCloud из подключённого аккаунта (`{"user": …}`, протокол 1.3).
pub fn account_user(cfg: &Value, service: &str) -> Option<String> {
    non_empty_str(account(cfg, service)?, "user").map(str::to_owned)
}

/// Адрес канала YouTube, подключённого по профилю (`{"user", "channel"}`), без cookies.
pub fn account_channel(cfg: &Value, service: &str) -> Option<String> {
    non_empty_str(account(cfg, service)?, "channel").map(str::to_owned)
}

/// `{connected, display_name?}` для account.status / connect.
pub fn status(cfg: &Value, service: &str) -> Value {
    let Some(acc) = account(cfg, service) else {
        return json!({"connected": false});
    };
    if let Some(user) = non_empty_str(acc, "user") {
        return json!({"connected": true, "display_name": user});
    }
    let src = match non_empty_str(acc, "browser") {
        Some(b) => format!("браузер {}", capitalize(b)),
        None => "файл cookies".to_owned(),
    };
    json!({"connected": true, "display_name": format!("cookies: {src}")})
}

pub fn set_account(cfg: &mut Value, service: &str, acc: Value) {
    if let Some(root) = cfg.as_object_mut() {
        let accounts = root.entry("accounts").or_insert_with(|| json!({}));
        if !accounts.is_object() {
            *accounts = json!({});
        }
        if let Some(m) = accounts.as_object_mut() {
            m.insert(service.to_owned(), acc);
        }
    }
}

pub fn remove_account(cfg: &mut Value, service: &str) {
    if let Some(m) = cfg.get_mut("accounts").and_then(Value::as_object_mut) {
        m.remove(service);
    }
}

/// Как Python `str.capitalize()`: первая буква заглавная, остальные строчные.
fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_args_and_status() {
        let cfg = json!({"accounts": {"youtube": {"browser": "firefox"}}});
        assert_eq!(cookie_args(&cfg, "youtube"), ["--cookies-from-browser", "firefox"]);
        assert!(cookie_args(&cfg, "soundcloud").is_empty());
        assert_eq!(status(&cfg, "youtube")["display_name"], "cookies: браузер Firefox");

        let file = json!({"accounts": {"youtube": {"cookies_file": "c.txt"}}});
        assert_eq!(cookie_args(&file, "youtube"), ["--cookies", "c.txt"]);
        assert_eq!(status(&file, "youtube")["display_name"], "cookies: файл cookies");
        assert_eq!(status(&json!({}), "youtube"), json!({"connected": false}));
    }

    #[test]
    fn soundcloud_profile_account() {
        let mut cfg = json!({});
        set_account(&mut cfg, "soundcloud", json!({"user": "akkiemi"}));
        assert_eq!(account_user(&cfg, "soundcloud").as_deref(), Some("akkiemi"));
        assert_eq!(status(&cfg, "soundcloud"), json!({"connected": true, "display_name": "akkiemi"}));
        // у профиля нет cookies: скачивание и поиск идут без них
        assert!(cookie_args(&cfg, "soundcloud").is_empty());
        assert_eq!(account_user(&json!({"accounts": {"soundcloud": {}}}), "soundcloud"), None);
    }

    #[test]
    fn set_and_remove_account() {
        let mut cfg = json!({});
        set_account(&mut cfg, "youtube", json!({"browser": "edge"}));
        assert_eq!(status(&cfg, "youtube")["connected"], true);
        remove_account(&mut cfg, "youtube");
        assert_eq!(status(&cfg, "youtube")["connected"], false);
    }
}
