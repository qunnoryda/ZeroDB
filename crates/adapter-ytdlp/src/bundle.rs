//! Распакованный yt-dlp в папке адаптера: `yt-dlp-<версия>\yt-dlp.exe` и `_internal`.
//!
//! Однофайловый `yt-dlp.exe` при каждом запуске распаковывает себя во временную папку — это лишняя секунда перед
//! каждым треком. Сама себя распакованная сборка не обновляет, поэтому обновляем её здесь: новая версия ложится в
//! соседнюю папку и встаёт на место переименованием, прерванная загрузка рабочую версию не трогает.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

use crate::rpc::log;
use crate::ytdlp;

const RELEASES: &str = "https://github.com/yt-dlp/yt-dlp/releases";
const ZIP: &str = "yt-dlp_win.zip";
const SUMS: &str = "SHA2-256SUMS";
const PREFIX: &str = "yt-dlp-";
/// Недокачанное: `yt-dlp.new-<pid>`. С [`PREFIX`] не пересекается.
const TEMP_PREFIX: &str = "yt-dlp.new-";
/// Недокачанное старше этого осталось от прерванной установки.
const TEMP_TTL: Duration = Duration::from_secs(30 * 60);
/// Архив весит около 20 МБ; больше этого — не он.
const MAX_ZIP: u64 = 200 * 1024 * 1024;

type Version = Vec<u32>;

/// `2026.12.12` → числа. Всё остальное (и попытка выйти из папки) — `None`.
fn parse_version(s: &str) -> Option<Version> {
    let v: Version = s.split('.').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    (v.len() >= 3 && s.bytes().all(|b| b.is_ascii_digit() || b == b'.')).then_some(v)
}

/// Установленные версии, новая — первой.
fn installed(dir: &Path) -> Vec<(Version, PathBuf)> {
    let mut out: Vec<(Version, PathBuf)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let version = parse_version(e.file_name().to_str()?.strip_prefix(PREFIX)?)?;
            let path = e.path();
            path.join("yt-dlp.exe").is_file().then_some((version, path))
        })
        .collect();
    out.sort_by(|a, b| b.0.cmp(&a.0));
    out
}

/// Программа самой новой распакованной версии.
pub fn current(dir: &Path) -> Option<PathBuf> {
    installed(dir).into_iter().next().map(|(_, d)| d.join("yt-dlp.exe"))
}

fn agent(redirects: u32) -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(30)))
            .timeout_recv_body(Some(Duration::from_secs(300)))
            .max_redirects(redirects)
            .max_redirects_will_error(false)
            .user_agent(concat!("ZeroDB-ytdlp/", env!("CARGO_PKG_VERSION")))
            .build(),
    )
}

/// Метка последнего выпуска: `releases/latest` перенаправляет на `releases/tag/<метка>`.
fn latest_tag() -> Result<String, String> {
    let resp = agent(0).get(format!("{RELEASES}/latest")).call().map_err(|e| format!("GitHub: {e}"))?;
    let tag = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .and_then(|l| l.rsplit_once("/tag/"))
        .map(|(_, t)| t.to_owned());
    tag.filter(|t| parse_version(t).is_some()).ok_or_else(|| "GitHub не назвал последнюю версию yt-dlp".to_owned())
}

/// Хеш файла `name` из `SHA2-256SUMS` (`<хеш>  <имя>` или `<хеш> *<имя>`).
fn find_sum(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, file) = line.split_once(char::is_whitespace)?;
        let ok = file.trim_start().trim_start_matches('*') == name
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit());
        ok.then(|| hash.to_ascii_lowercase())
    })
}

/// Скачивает `url` в `dest`, возвращает SHA-256. `progress` — доля 0..1.
fn download(url: &str, dest: &Path, progress: &dyn Fn(f32)) -> Result<String, String> {
    let resp = agent(10).get(url).call().map_err(|e| format!("{url}: {e}"))?;
    let total: Option<u64> =
        resp.headers().get("content-length").and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok());
    let mut reader = resp.into_body().into_reader().take(MAX_ZIP);
    let mut file = File::create(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    let (mut hasher, mut buf, mut got) = (Sha256::new(), vec![0u8; 256 * 1024], 0u64);
    loop {
        let n = reader.read(&mut buf).map_err(|e| format!("загрузка прервана: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n]).map_err(|e| format!("{}: {e}", dest.display()))?;
        got += n as u64;
        if let Some(t) = total.filter(|t| *t > 0) {
            progress(got as f32 / t as f32);
        }
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Распаковка системным `tar.exe` (есть в Windows 10 1803 и новее).
fn unzip(zip: &Path, dest: &Path) -> Result<(), String> {
    let tar = std::env::var_os("SystemRoot")
        .map(|r| Path::new(&r).join("System32").join("tar.exe"))
        .filter(|p| p.is_file())
        .ok_or("не найден tar.exe (нужна Windows 10 1803 или новее)")?;
    let mut cmd = Command::new(tar);
    cmd.arg("-xf").arg(zip).arg("-C").arg(dest).stdin(Stdio::null());
    ytdlp::hide_window(&mut cmd);
    let out = cmd.output().map_err(|e| format!("tar: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!("не удалось распаковать yt-dlp: {}", String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// Ставит последнюю версию, если её ещё нет. `Some` — программа новой версии, `None` — она уже стоит.
pub fn install_latest(dir: &Path, progress: &dyn Fn(f32)) -> Result<Option<PathBuf>, String> {
    let tag = latest_tag()?;
    if installed(dir).first().is_some_and(|(v, _)| parse_version(&tag).is_some_and(|t| *v >= t)) {
        remove_old(dir);
        return Ok(None);
    }
    remove_leftovers(dir, SystemTime::now());
    let sums = agent(10)
        .get(format!("{RELEASES}/download/{tag}/{SUMS}"))
        .call()
        .and_then(|r| r.into_body().read_to_string())
        .map_err(|e| format!("{SUMS}: {e}"))?;
    let expected = find_sum(&sums, ZIP).ok_or_else(|| format!("в {SUMS} нет {ZIP}"))?;

    let temp = dir.join(format!("{TEMP_PREFIX}{}", std::process::id()));
    let result = (|| {
        let files = temp.join("files");
        fs::create_dir_all(&files).map_err(|e| format!("{}: {e}", files.display()))?;
        let zip = temp.join(ZIP);
        if download(&format!("{RELEASES}/download/{tag}/{ZIP}"), &zip, progress)? != expected {
            return Err(format!("контрольная сумма не совпала: {ZIP}"));
        }
        unzip(&zip, &files)?;
        // Заодно первый запуск: антивирус проверит файлы сейчас, а не перед треком.
        let version = ytdlp::version(&files.join("yt-dlp.exe")).ok_or("новый yt-dlp не запустился")?;
        if version != tag {
            return Err(format!("вместо yt-dlp {tag} скачалась версия {version}"));
        }
        put_in_place(&files, &dir.join(format!("{PREFIX}{tag}")))
    })();
    let _ = fs::remove_dir_all(&temp);
    let exe = result?;
    remove_old(dir);
    Ok(Some(exe))
}

fn put_in_place(files: &Path, dest: &Path) -> Result<PathBuf, String> {
    let exe = dest.join("yt-dlp.exe");
    // папка без программы — остаток неудачного удаления
    if dest.exists() && !exe.is_file() {
        let _ = fs::remove_dir_all(dest);
    }
    let mut attempt = 0;
    loop {
        match fs::rename(files, dest) {
            Ok(()) => return Ok(exe),
            // ту же версию только что поставил соседний процесс
            Err(_) if exe.is_file() => return Ok(exe),
            // антивирус ещё держит файлы
            Err(_) if attempt < 20 => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(e) => return Err(format!("{}: {e}", dest.display())),
        }
    }
}

/// Убирает прежние версии и однофайловый `yt-dlp.exe`. Запущенную версию Windows удалить не даст: программа
/// удаляется первой, и если не вышло — папка остаётся целой до следующего раза.
fn remove_old(dir: &Path) {
    let versions = installed(dir);
    if versions.is_empty() {
        return;
    }
    for (_, old) in &versions[1..] {
        if fs::remove_file(old.join("yt-dlp.exe")).is_ok() {
            let _ = fs::remove_dir_all(old);
        }
    }
    for name in ["yt-dlp.exe", "yt-dlp.exe.old"] {
        let _ = fs::remove_file(dir.join(name));
    }
}

/// Убирает брошенные загрузки; свежие может ещё писать соседний процесс.
fn remove_leftovers(dir: &Path, now: SystemTime) {
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|m| now.duration_since(m).is_ok_and(|a| a > TEMP_TTL));
        if old && e.file_name().to_string_lossy().starts_with(TEMP_PREFIX) {
            let _ = fs::remove_dir_all(e.path());
        }
    }
}

/// `zerodb-ytdlp.exe --install-ytdlp`: вызывают установщики. Проценты — строками в stdout. Возвращает код выхода.
pub fn install_command() -> i32 {
    let Some(dir) = crate::config::app_dir() else {
        log("не удалось узнать свою папку");
        return 1;
    };
    let last = std::cell::Cell::new(0);
    let result = install_latest(&dir, &|f| {
        let pct = (f * 100.0) as u32;
        if pct > last.get() {
            last.set(pct);
            println!("{pct}");
        }
    });
    match result {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("zerodb-bundle-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn put(dir: &Path, version: &str) -> PathBuf {
        let d = dir.join(format!("{PREFIX}{version}"));
        fs::create_dir_all(d.join("_internal")).unwrap();
        fs::write(d.join("yt-dlp.exe"), version).unwrap();
        d
    }

    #[test]
    fn versions_are_numbers_only() {
        assert_eq!(parse_version("2026.12.12"), Some(vec![2026, 12, 12]));
        for bad in ["..", "2026.12", "2026.12.12/..", "nightly", "2026.+1.2", ""] {
            assert_eq!(parse_version(bad), None, "{bad}");
        }
    }

    #[test]
    fn newest_complete_version_wins_and_old_ones_go() {
        let dir = temp("pick");
        assert_eq!(current(&dir), None);
        fs::write(dir.join("yt-dlp.exe"), "one file").unwrap();
        remove_old(&dir);
        assert!(dir.join("yt-dlp.exe").exists(), "без замены прежний файл остаётся");
        let old = put(&dir, "2026.9.30");
        let new = put(&dir, "2026.12.12");
        fs::create_dir_all(dir.join(format!("{PREFIX}2027.1.1"))).unwrap(); // без программы
        fs::write(dir.join("deno.exe"), "d").unwrap();
        assert_eq!(current(&dir), Some(new.join("yt-dlp.exe")));
        remove_old(&dir);
        assert!(!old.exists() && !dir.join("yt-dlp.exe").exists());
        assert!(new.join("_internal").exists() && dir.join("deno.exe").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn placed_over_broken_folder_and_beside_neighbour() {
        let dir = temp("place");
        let files = || {
            let f = dir.join("files");
            fs::create_dir_all(&f).unwrap();
            fs::write(f.join("yt-dlp.exe"), "new").unwrap();
            f
        };
        let dest = dir.join(format!("{PREFIX}2026.12.12"));
        fs::create_dir_all(dest.join("_internal")).unwrap();
        let exe = put_in_place(&files(), &dest).unwrap();
        assert_eq!(fs::read_to_string(&exe).unwrap(), "new");
        fs::write(&exe, "neighbour").unwrap();
        assert_eq!(put_in_place(&files(), &dest).unwrap(), exe);
        assert_eq!(fs::read_to_string(&exe).unwrap(), "neighbour");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_abandoned_downloads_are_removed() {
        let dir = temp("left");
        fs::create_dir_all(dir.join(format!("{TEMP_PREFIX}1"))).unwrap();
        remove_leftovers(&dir, SystemTime::now());
        assert!(dir.join(format!("{TEMP_PREFIX}1")).exists());
        remove_leftovers(&dir, SystemTime::now() + TEMP_TTL * 2);
        assert!(!dir.join(format!("{TEMP_PREFIX}1")).exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sum_is_found_by_exact_name() {
        let (a, b) = ("1".repeat(64), "AB".repeat(32));
        let sums = format!("{a}  yt-dlp_win_x86.zip\n{b} *{ZIP}\n");
        assert_eq!(find_sum(&sums, ZIP), Some(b.to_lowercase()));
        assert_eq!(find_sum(&sums, "yt-dlp.exe"), None);
        assert_eq!(find_sum(&format!("short  {ZIP}"), ZIP), None);
    }
}
