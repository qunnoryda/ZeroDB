//! Запуск yt-dlp.exe и deno.exe (поиск рядом с exe, в PATH, в типовых папках winget).

use std::env;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::config;
use crate::logic::Opts;
use crate::rpc::{GENERAL, RpcError};

/// CREATE_NO_WINDOW: без окна консоли.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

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

pub fn exe() -> Result<PathBuf, RpcError> {
    find_program("yt-dlp.exe", &[]).ok_or_else(|| {
        RpcError::new(
            GENERAL,
            "yt-dlp не найден: переустановите ZeroDB с галочкой «YouTube и SoundCloud» или положите yt-dlp.exe рядом с адаптером",
        )
    })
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
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.output()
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
