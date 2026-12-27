//! Настройки адаптера (zerodb_ytdlp.json рядом с exe) и выбор cookies.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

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

/// Читает конфиг перед изменением и сохранением: отсутствие файла или битый JSON — пустой объект,
/// ошибка чтения — `Err`, чтобы следующий `save` не стёр существующие аккаунты.
pub fn load_for_update(path: &Path) -> io::Result<Value> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(serde_json::from_str::<Value>(&s)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(e),
    }
}

pub fn save(path: &Path, cfg: &Value) -> io::Result<()> {
    let tmp = unique_tmp_path(path);
    let text = serde_json::to_string_pretty(cfg).map_err(io::Error::other)?;
    fs::write(&tmp, text)?;
    let res = fs::rename(&tmp, path);
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// Временный файл рядом с конфигом с уникальным именем (pid, время, счётчик): два процесса
/// или два вызова не пишут в один `.tmp` и не затирают данные друг друга.
fn unique_tmp_path(path: &Path) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    path.with_file_name(format!("{name}.{}.{nanos}.{seq}.tmp", std::process::id()))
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
    fn save_uses_unique_tmp_and_leaves_no_tmp_behind() {
        let dir = std::env::temp_dir().join(format!("zerodb-cfg-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join(CONFIG_NAME);
        // Раньше имя было общим (`…json.tmp`), и параллельные записи делили один файл.
        assert_ne!(unique_tmp_path(&file), unique_tmp_path(&file));
        save(&file, &json!({"accounts": {"youtube": {"browser": "edge"}}})).unwrap();
        save(&file, &json!({"x": 1})).unwrap();
        assert_eq!(load(&file), json!({"x": 1}));
        let leftovers = fs::read_dir(&dir)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().path().extension().is_some_and(|x| x == "tmp"))
            .count();
        assert_eq!(leftovers, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_and_remove_account() {
        let mut cfg = json!({});
        set_account(&mut cfg, "youtube", json!({"browser": "edge"}));
        assert_eq!(status(&cfg, "youtube")["connected"], true);
        remove_account(&mut cfg, "youtube");
        assert_eq!(status(&cfg, "youtube")["connected"], false);
    }

    #[test]
    fn load_for_update_missing_and_broken_json() {
        let dir = std::env::temp_dir().join(format!("zerodb-cfg-upd-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join(CONFIG_NAME);
        assert_eq!(load_for_update(&file).unwrap(), json!({}));
        fs::write(&file, "{broken").unwrap();
        assert_eq!(load_for_update(&file).unwrap(), json!({}));
        fs::write(&file, "[1, 2]").unwrap();
        assert_eq!(load_for_update(&file).unwrap(), json!({}));
        fs::write(&file, r#"{"accounts": {"youtube": {"browser": "firefox"}}}"#).unwrap();
        assert_eq!(
            load_for_update(&file).unwrap(),
            json!({"accounts": {"youtube": {"browser": "firefox"}}})
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
