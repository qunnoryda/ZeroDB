//! Что и куда ставит установщик: разбор аргументов, пути, значения для «Приложений» Windows.
//! Без побочных эффектов (их выполняет `win.rs`).

use std::path::{Path, PathBuf};

pub const APP_NAME: &str = "ZeroDB";
/// Имя файла плеера и папки установки остались прежними: обновление ложится поверх
/// установки из `tools/install.ps1`, а фонотека в `%LOCALAPPDATA%\Phonotheque` не трогается.
pub const EXE_NAME: &str = "phonotheque.exe";
pub const UNINSTALLER_NAME: &str = "uninstall.exe";
pub const INSTALL_DIR_NAME: &str = "Phonotheque";
pub const DATA_DIR_NAME: &str = "Phonotheque";
pub const SHORTCUT_NAME: &str = "ZeroDB.lnk";
/// Ярлык до переименования в ZeroDB.
pub const OLD_SHORTCUT_NAME: &str = "Домашняя фонотека.lnk";
/// Адаптер YouTube/SoundCloud: папка внутри папки установки и файлы в ней.
pub const ADAPTER_SUBDIR: [&str; 2] = ["adapters", "ytdlp"];
pub const ADAPTER_EXE: &str = "zerodb-ytdlp.exe";
pub const YTDLP_EXE: &str = "yt-dlp.exe";
pub const DENO_EXE: &str = "deno.exe";
pub const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\ZeroDB";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    Install,
    /// Запуск `uninstall.exe` из папки установки: копирует себя во временную папку и
    /// перезапускается оттуда (иначе свой файл не удалить).
    Uninstall,
    /// Вторая стадия удаления, из временной копии.
    UninstallFromTemp,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Args {
    pub mode: Mode,
    /// Без вопросов и сообщений; ошибка — код выхода 1. Фонотеку не удаляет никогда.
    pub silent: bool,
    /// Своя папка установки (по умолчанию `%LOCALAPPDATA%\Programs\Phonotheque`).
    pub dir: Option<PathBuf>,
    /// Ярлыки и запись в «Приложениях» (`/no-integration` — без них, для проверки).
    pub integrate: bool,
    /// Тихая установка: ещё и адаптер YouTube/SoundCloud (`/adapters`, скачивает yt-dlp и deno).
    pub adapters: bool,
    /// Обновление из самого плеера (`/update`): без мастера, ярлыки и адаптер — как были,
    /// после установки плеер запускается снова. Ошибку показывает окном.
    pub update: bool,
}

/// Что выбрал пользователь в мастере (или параметры тихого режима).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallOptions {
    pub dir: PathBuf,
    pub desktop_shortcut: bool,
    pub start_shortcut: bool,
    /// Запись в «Приложениях».
    pub register: bool,
    pub adapters: bool,
}

pub fn adapter_dir(install_dir: &Path) -> PathBuf {
    ADAPTER_SUBDIR.iter().fold(install_dir.to_path_buf(), |p, s| p.join(s))
}

pub fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut out = Args { mode: Mode::Install, silent: false, dir: None, integrate: true, adapters: false, update: false };
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.to_ascii_lowercase().as_str() {
            "/uninstall" => out.mode = Mode::Uninstall,
            "/uninstall-from-temp" => out.mode = Mode::UninstallFromTemp,
            "/silent" | "/s" => out.silent = true,
            "/no-integration" => out.integrate = false,
            "/adapters" => out.adapters = true,
            "/update" => out.update = true,
            "/dir" => out.dir = Some(PathBuf::from(it.next().ok_or("после /dir нужен путь")?)),
            _ => return Err(format!("неизвестный параметр: {a}")),
        }
    }
    Ok(out)
}

/// Аргументы для второй стадии удаления.
pub fn temp_stage_args(args: &Args, dir: &Path) -> Vec<String> {
    let mut v = vec!["/uninstall-from-temp".to_owned(), "/dir".to_owned(), dir.display().to_string()];
    if args.silent {
        v.push("/silent".to_owned());
    }
    if !args.integrate {
        v.push("/no-integration".to_owned());
    }
    v
}

pub fn default_install_dir(local_app_data: &Path) -> PathBuf {
    local_app_data.join("Programs").join(INSTALL_DIR_NAME)
}

pub fn data_dir(local_app_data: &Path) -> PathBuf {
    local_app_data.join(DATA_DIR_NAME)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegValue {
    Str(String),
    Dword(u32),
}

/// Запись в «Параметры → Приложения» (HKCU, без прав администратора).
pub fn uninstall_entry(dir: &Path, version: &str, size_bytes: u64) -> Vec<(&'static str, RegValue)> {
    let exe = dir.join(EXE_NAME);
    let un = dir.join(UNINSTALLER_NAME);
    let kb = u32::try_from(size_bytes.div_ceil(1024)).unwrap_or(u32::MAX);
    vec![
        ("DisplayName", RegValue::Str(APP_NAME.to_owned())),
        ("DisplayVersion", RegValue::Str(version.to_owned())),
        ("Publisher", RegValue::Str(APP_NAME.to_owned())),
        ("DisplayIcon", RegValue::Str(format!("{},0", exe.display()))),
        ("InstallLocation", RegValue::Str(dir.display().to_string())),
        ("UninstallString", RegValue::Str(format!("\"{}\" /uninstall", un.display()))),
        ("QuietUninstallString", RegValue::Str(format!("\"{}\" /uninstall /silent", un.display()))),
        ("NoModify", RegValue::Dword(1)),
        ("NoRepair", RegValue::Dword(1)),
        ("EstimatedSize", RegValue::Dword(kb)),
    ]
}

/// Одна и та же папка (без учёта регистра и завершающего разделителя).
pub fn same_dir(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| p.display().to_string().trim_end_matches(['\\', '/']).to_lowercase();
    norm(a) == norm(b)
}

/// Процесс из папки установки, который надо закрыть перед заменой файлов: плеер или адаптер с его
/// утилитами. Сам установщик (`uninstall.exe`) не трогаем — первая стадия удаления ждёт в этой папке.
pub fn should_close(exe: &Path, install_dir: &Path) -> bool {
    let name = exe.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let ours = [EXE_NAME, ADAPTER_EXE, YTDLP_EXE, DENO_EXE].iter().any(|n| n.eq_ignore_ascii_case(name));
    let adapter = adapter_dir(install_dir);
    // yt-dlp лежит в своей папке: `adapters\ytdlp\yt-dlp-<версия>`
    ours && exe.parent().is_some_and(|p| {
        same_dir(p, install_dir) || same_dir(p, &adapter) || p.parent().is_some_and(|pp| same_dir(pp, &adapter))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closes_only_our_processes() {
        let dir = Path::new(r"C:\Users\u\AppData\Local\Programs\Phonotheque");
        assert!(should_close(&dir.join("PHONOTHEQUE.EXE"), dir));
        assert!(should_close(&adapter_dir(dir).join(YTDLP_EXE), dir));
        assert!(should_close(&adapter_dir(dir).join("yt-dlp-2026.12.12").join(YTDLP_EXE), dir));
        assert!(!should_close(&dir.join("other").join(YTDLP_EXE), dir));
        assert!(!should_close(&dir.join(UNINSTALLER_NAME), dir));
        assert!(!should_close(Path::new(r"D:\dev\zerodb\target\release\phonotheque.exe"), dir));
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).to_owned()).collect()
    }

    #[test]
    fn args() {
        assert_eq!(parse_args(s(&[])).unwrap(), Args { mode: Mode::Install, silent: false, dir: None, integrate: true, adapters: false, update: false });
        let u = parse_args(s(&["/update", "/dir", r"C:\Apps\Z"])).unwrap();
        assert!(u.update && u.dir.is_some());
        assert!(parse_args(s(&["/adapters"])).unwrap().adapters);
        let a = parse_args(s(&["/UNINSTALL", "/silent", "/dir", r"C:\x y", "/no-integration"])).unwrap();
        assert_eq!(a.mode, Mode::Uninstall);
        assert!(a.silent && !a.integrate);
        assert_eq!(a.dir, Some(PathBuf::from(r"C:\x y")));
        assert!(parse_args(s(&["/dir"])).is_err());
        assert!(parse_args(s(&["--help"])).is_err());
    }

    #[test]
    fn temp_stage_keeps_flags() {
        let a = parse_args(s(&["/uninstall", "/silent", "/no-integration"])).unwrap();
        let next = parse_args(temp_stage_args(&a, Path::new(r"C:\Apps\Z"))).unwrap();
        assert_eq!(next, Args { mode: Mode::UninstallFromTemp, silent: true, dir: Some(PathBuf::from(r"C:\Apps\Z")), integrate: false, adapters: false, update: false });
    }

    #[test]
    fn paths_and_entry() {
        let lad = Path::new(r"C:\Users\u\AppData\Local");
        let dir = default_install_dir(lad);
        assert_eq!(dir, PathBuf::from(r"C:\Users\u\AppData\Local\Programs\Phonotheque"));
        assert_eq!(data_dir(lad), PathBuf::from(r"C:\Users\u\AppData\Local\Phonotheque"));
        let e = uninstall_entry(&dir, "0.1.0", 14_000_001);
        let get = |k: &str| e.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone()).unwrap();
        assert_eq!(get("UninstallString"), RegValue::Str(format!("\"{}\\uninstall.exe\" /uninstall", dir.display())));
        assert_eq!(get("EstimatedSize"), RegValue::Dword(13_672));
        assert_eq!(get("DisplayName"), RegValue::Str("ZeroDB".into()));
    }

    #[test]
    fn same_dir_ignores_case_and_slash() {
        assert!(same_dir(Path::new(r"C:\A\b\"), Path::new(r"c:\a\B")));
        assert!(!same_dir(Path::new(r"C:\A"), Path::new(r"C:\AB")));
    }
}
