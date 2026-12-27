//! Запуск yt-dlp.exe и deno.exe (поиск рядом с exe, в PATH, в типовых папках winget).

use std::env;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, SystemTime};

use crate::{bundle, config};
use crate::logic::Opts;
use crate::rpc::{GENERAL, RpcError};

/// CREATE_NO_WINDOW: без окна консоли.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Не проверять обновление yt-dlp чаще раза в 6 часов.
const UPDATE_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// Прошлая попытка сорвалась или оборвана (нет сети, таймаут): пробовать снова через 10 минут.
const UPDATE_RETRY: Duration = Duration::from_secs(10 * 60);
/// Содержимое метки после удачной проверки; пустая метка — попытка не закончилась успехом.
const UPDATE_OK: &str = "ok";

/// Первый существующий файл: рядом с exe, затем в PATH, затем в `extra`.
fn find_program(name: &str, extra: &[PathBuf]) -> Option<PathBuf> {
    config::app_dir()
        .map(|d| d.join(name))
        .filter(|p| p.is_file())
        .or_else(|| {
            let paths = env::var_os("PATH")?;
            env::split_paths(&paths).map(|d| d.join(name)).find(|p| p.is_file())
        })
        .or_else(|| extra.iter().find(|p| p.is_file()).cloned())
}

/// yt-dlp: распакованный в папке адаптера (запускается быстрее), затем однофайловый рядом или в PATH.
pub fn exe() -> Result<PathBuf, RpcError> {
    let unpacked = config::app_dir().and_then(|dir| bundle::current(&dir));
    unpacked.or_else(|| find_program("yt-dlp.exe", &[])).ok_or_else(|| {
        RpcError::new(
            GENERAL,
            "yt-dlp не найден: переустановите ZeroDB с галочкой «YouTube и SoundCloud» или положите yt-dlp.exe рядом с адаптером",
        )
    })
}

/// Версия программы (`--version`); `None` — не запустилась.
pub fn version(exe: &Path) -> Option<String> {
    let out = run_raw(exe, &["--ignore-config".into(), "--version".into()]).ok().filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Путь к deno: без него YouTube не отдаёт звук. None — если не найден.
pub fn deno() -> Option<String> {
    let mut extra = Vec::new();
    if let Some(local) = env::var_os("LOCALAPPDATA") {
        extra.push(PathBuf::from(local).join("Microsoft").join("WinGet").join("Links").join("deno.exe"));
    }
    if let Some(home) = env::var_os("USERPROFILE") {
        extra.push(PathBuf::from(home).join(".deno").join("bin").join("deno.exe"));
    }
    find_program("deno.exe", &extra).map(|p| p.to_string_lossy().into_owned())
}

fn run_raw(exe: &Path, args: &[String]) -> io::Result<Output> {
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_window(&mut cmd);
    cmd.output()
}

/// Запуск без окна консоли.
pub fn hide_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// Запускает yt-dlp, возвращает stdout. Код != 0 — ошибка, классифицированная по stderr.
pub fn run(exe: &Path, args: &[String]) -> Result<String, RpcError> {
    let out = run_raw(exe, args)
        .map_err(|e| RpcError::new(GENERAL, format!("не удалось запустить yt-dlp: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let msg = if stderr.is_empty() {
            format!("yt-dlp завершился с кодом {}", out.status.code().unwrap_or(-1))
        } else {
            stderr
        };
        return Err(crate::logic::classify(&msg));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Как [`run`], но с `--ignore-errors`: ненулевой код при непустом stdout — частичный успех
/// (часть ссылок недоступна), возвращаем то, что получено.
pub fn run_partial(exe: &Path, args: &[String]) -> Result<String, RpcError> {
    let out = run_raw(exe, args)
        .map_err(|e| RpcError::new(GENERAL, format!("не удалось запустить yt-dlp: {e}")))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if out.status.success() || !stdout.trim().is_empty() {
        return Ok(stdout);
    }
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    Err(crate::logic::classify(&stderr))
}

/// Прошёл ли вызов с кодом 0 (ошибка запуска — тоже «нет»).
pub fn succeeds(exe: &Path, args: &[String]) -> bool {
    run_raw(exe, args).is_ok_and(|o| o.status.success())
}

/// Удобная сборка: `Opts` → аргументы → запуск.
pub fn run_opts(exe: &Path, opts: &Opts, target: &str) -> Result<String, RpcError> {
    run(exe, &crate::logic::cli_args(opts, target))
}

/// Рано ли пробовать обновление снова: `age` — возраст метки, `stamp` — её содержимое.
fn update_too_soon(age: Duration, stamp: &str) -> bool {
    age < if stamp.trim() == UPDATE_OK { UPDATE_EVERY } else { UPDATE_RETRY }
}

/// Обновление yt-dlp не чаще [`UPDATE_EVERY`] (после сбоя — [`UPDATE_RETRY`]); `Some` — программа новой версии.
/// Свой yt-dlp ставит [`bundle`] (и заменяет им однофайловый), чужой (из PATH) обновляет себя сам: `yt-dlp -U`.
pub fn self_update(exe: &Path) -> Option<PathBuf> {
    let stamp = env::temp_dir().join("zerodb-yt-dlp-update.stamp");
    if let Ok(mtime) = std::fs::metadata(&stamp).and_then(|m| m.modified())
        && SystemTime::now()
            .duration_since(mtime)
            .is_ok_and(|age| update_too_soon(age, &std::fs::read_to_string(&stamp).unwrap_or_default()))
    {
        return None;
    }
    // Пустая метка до запуска: соседний процесс не начнёт второе обновление, а оборванное повторится.
    if let Err(e) = std::fs::write(&stamp, b"") {
        crate::rpc::log(format!("не удалось записать метку обновления yt-dlp: {e}"));
        return None;
    }
    let own_dir = config::app_dir().filter(|dir| exe.starts_with(dir));
    let (ok, updated) = match own_dir {
        Some(dir) => match bundle::install_latest(&dir, &|_| {}) {
            Ok(new) => (true, new),
            Err(e) => {
                crate::rpc::log(format!("yt-dlp не обновлён: {e}"));
                (false, None)
            }
        },
        None => {
            let done = run_update(exe);
            (done.is_some(), (done == Some(true)).then(|| exe.to_path_buf()))
        }
    };
    if ok && let Err(e) = std::fs::write(&stamp, UPDATE_OK) {
        crate::rpc::log(format!("не удалось записать метку обновления yt-dlp: {e}"));
    }
    updated
}

/// `yt-dlp -U`: `None` — не вышло, иначе — установлена ли новая версия.
fn run_update(exe: &Path) -> Option<bool> {
    let out = run_raw(exe, &["-U".into()]).ok()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let text = if stdout.is_empty() {
        stderr.into_owned()
    } else if stderr.is_empty() {
        stdout.into_owned()
    } else {
        format!("{stdout}\n{stderr}")
    };
    crate::rpc::log(format!("yt-dlp -U: {}", crate::logic::clip(text.trim(), 300)));
    out.status.success().then(|| text.to_lowercase().contains("updated yt-dlp to"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_update_is_retried_sooner() {
        let quarter = Duration::from_secs(15 * 60);
        assert!(update_too_soon(quarter, "ok"));
        assert!(!update_too_soon(quarter, ""), "сорванная попытка не блокирует обновление на 6 часов");
        assert!(update_too_soon(Duration::from_secs(60), ""));
        assert!(!update_too_soon(UPDATE_EVERY, "ok"));
    }
}
