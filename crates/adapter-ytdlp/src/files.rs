//! Папка для скачанных файлов (ZeroDB принимает файлы только из %TEMP%\ZeroDB-adapters).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Сколько хранить скачанные файлы (ZeroDB копирует их сразу).
pub const FILE_TTL: Duration = Duration::from_secs(3600);

/// Запомненный `client_id` SoundCloud (`soundcloud.rs`).
pub const SOUNDCLOUD_ID_FILE: &str = "soundcloud-client-id.txt";

fn env_dir(key: &str) -> Option<PathBuf> {
    env::var_os(key).filter(|v| !v.is_empty()).map(PathBuf::from)
}

pub fn files_dir() -> PathBuf {
    let base = env_dir("TMP")
        .or_else(|| env_dir("TEMP"))
        .unwrap_or_else(env::temp_dir);
    base.join("ZeroDB-adapters")
}

/// Через сколько после скачивания файл ещё можно отдать повторно (с запасом до удаления).
const REUSE_TTL: Duration = Duration::from_secs(45 * 60);

/// Недавно скачанный файл `<stem>.<ext>` в папке адаптера: ответ `resolve` без нового скачивания.
pub fn reuse(stem: &str) -> Option<serde_json::Value> {
    find_recent(&files_dir(), stem, SystemTime::now()).map(|(path, ext, size)| {
        let abs = std::path::absolute(&path).unwrap_or(path);
        serde_json::json!({"file": abs.to_string_lossy(), "ext": ext, "size": size})
    })
}

fn find_recent(dir: &Path, stem: &str, now: SystemTime) -> Option<(PathBuf, String, u64)> {
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.file_stem().and_then(|s| s.to_str()) != Some(stem) {
            continue;
        }
        let ext = crate::logic::ext_of(&path);
        if !crate::logic::is_playable(&ext) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let fresh = meta.modified().ok().and_then(|m| now.duration_since(m).ok()).is_some_and(|age| age < REUSE_TTL);
        if meta.is_file() && meta.len() > 0 && fresh {
            return Some((path, ext, meta.len()));
        }
    }
    None
}

/// Удаляет файлы в папке старше FILE_TTL. Ошибки игнорируются.
pub fn cleanup_old_files(dir: &Path, now: SystemTime) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        // ключ SoundCloud живёт долго, доставать его заново — лишняя секунда перед треком
        if !meta.is_file() || entry.file_name() == SOUNDCLOUD_ID_FILE {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if now.duration_since(modified).is_ok_and(|age| age > FILE_TTL) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::time::UNIX_EPOCH;

    #[test]
    fn reuse_finds_only_fresh_playable_file() {
        let dir = env::temp_dir().join(format!("zerodb-reuse-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("youtube-abc.m4a"), b"data").unwrap();
        fs::write(dir.join("youtube-abc.part"), b"x").unwrap();
        fs::write(dir.join("youtube-empty.m4a"), b"").unwrap();
        let now = SystemTime::now();
        let (path, ext, size) = find_recent(&dir, "youtube-abc", now).unwrap();
        assert_eq!((ext.as_str(), size), ("m4a", 4));
        assert!(path.ends_with("youtube-abc.m4a"));
        assert!(find_recent(&dir, "youtube-empty", now).is_none());
        assert!(find_recent(&dir, "youtube-zzz", now).is_none());
        assert!(find_recent(&dir, "youtube-abc", now + Duration::from_secs(3600)).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_removes_only_old_files() {
        let dir = env::temp_dir().join(format!("zerodb-ytdlp-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let old = dir.join("old.m4a");
        let new = dir.join("new.m4a");
        File::create(&old).unwrap();
        File::create(&new).unwrap();
        File::options().write(true).open(&old).unwrap().set_modified(UNIX_EPOCH).unwrap();

        cleanup_old_files(&dir, SystemTime::now());

        assert!(!old.exists());
        assert!(new.exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
