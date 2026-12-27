//! Системные вызовы установщика: известные папки, ярлыки, реестр (HKCU), окно ошибки, отложенная очистка.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, IPersistFile,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_LocalAppData, FOLDERID_Programs, IShellLinkW, KNOWN_FOLDER_FLAG, SHGetKnownFolderPath,
    ShellLink,
};
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
use windows::core::{GUID, HSTRING, Interface};
use winreg::RegKey;
use winreg::enums::HKEY_CURRENT_USER;

use crate::plan::*;

/// Процесс без окна консоли.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// COM для ярлыков; вызывать в каждом потоке, который их создаёт.
pub fn com_init() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
}

/// Окно ошибки (когда мастер ещё не открыт или в тихом режиме не нужен).
pub fn error(text: &str) {
    unsafe {
        MessageBoxW(None::<HWND>, &HSTRING::from(text), &HSTRING::from(APP_NAME), MB_OK | MB_ICONERROR);
    }
}

fn known_folder(id: &GUID) -> Option<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KNOWN_FOLDER_FLAG(0), None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}

pub fn desktop_dir() -> Option<PathBuf> {
    known_folder(&FOLDERID_Desktop)
}

pub fn start_menu_dir() -> Option<PathBuf> {
    known_folder(&FOLDERID_Programs)
}

pub fn local_app_data() -> Result<PathBuf, String> {
    known_folder(&FOLDERID_LocalAppData)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .ok_or_else(|| "не найдена папка %LOCALAPPDATA%".to_owned())
}

pub fn create_shortcut(lnk: &Path, target: &Path, workdir: &Path) -> windows::core::Result<()> {
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(target))?;
        link.SetWorkingDirectory(&HSTRING::from(workdir))?;
        // значок по номеру ресурса (-1), а не по порядку (0): под «exe,0» кеш Windows мог запомнить
        // прежнюю иконку, и панель задач показывала её у запущенного с ярлыка окна
        link.SetIconLocation(&HSTRING::from(target), -1)?;
        link.SetDescription(&HSTRING::from(format!("{APP_NAME} — музыкальный плеер")))?;
        let file: IPersistFile = link.cast()?;
        file.Save(&HSTRING::from(lnk), true)?;
    }
    Ok(())
}

pub fn write_uninstall_entry(dir: &Path, version: &str, size: u64) -> io::Result<()> {
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(UNINSTALL_KEY)?;
    for (name, value) in uninstall_entry(dir, version, size) {
        match value {
            RegValue::Str(s) => key.set_value(name, &s)?,
            RegValue::Dword(n) => key.set_value(name, &n)?,
        }
    }
    Ok(())
}

/// Удаляет запись в «Приложениях», только если она про эту папку.
pub fn remove_uninstall_entry(dir: &Path) {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let ours = hkcu
        .open_subkey(UNINSTALL_KEY)
        .and_then(|k| k.get_value::<String, _>("InstallLocation"))
        .is_ok_and(|loc| same_dir(Path::new(&loc), dir));
    if ours {
        let _ = hkcu.delete_subkey_all(UNINSTALL_KEY);
    }
}

/// Тип файла ZeroDB для «Открыть с помощью» (HKCU\Software\Classes).
const PROG_ID: &str = "ZeroDB.Audio";
/// Ссылки на комнаты и запуск из Discord («Присоединиться», когда программа закрыта; число — ID приложения, как в
/// `app-slint/src/discord.rs`).
const URL_SCHEMES: &[&str] = &["zerodb", "discord-1579987821387718820"];
const AUDIO_EXTS: &[&str] = &[
    "mp3", "flac", "m4a", "mp4", "aac", "ogg", "oga", "opus", "wav", "aif", "aiff", "alac",
];

/// Добавляет ZeroDB в «Открыть с помощью» для аудиофайлов. Программу по умолчанию не меняет:
/// это решает пользователь в Параметрах Windows.
pub fn register_file_types(exe: &Path) -> io::Result<()> {
    let classes = RegKey::predef(HKEY_CURRENT_USER).create_subkey(r"Software\Classes")?.0;
    let command = format!("\"{}\" \"%1\"", exe.display());
    let icon = format!("\"{}\",0", exe.display());

    let (prog, _) = classes.create_subkey(PROG_ID)?;
    prog.set_value("", &"Аудиофайл")?;
    prog.create_subkey("DefaultIcon")?.0.set_value("", &icon)?;
    prog.create_subkey(r"shell\open\command")?.0.set_value("", &command)?;

    let (app, _) = classes.create_subkey(format!(r"Applications\{EXE_NAME}"))?;
    app.set_value("FriendlyAppName", &"ZeroDB")?;
    app.create_subkey(r"shell\open\command")?.0.set_value("", &command)?;
    let (types, _) = app.create_subkey("SupportedTypes")?;
    for ext in AUDIO_EXTS {
        types.set_value(format!(".{ext}"), &"")?;
        classes.create_subkey(format!(r".{ext}\OpenWithProgids"))?.0.set_value(PROG_ID, &"")?;
    }
    for scheme in URL_SCHEMES {
        let (key, _) = classes.create_subkey(scheme)?;
        key.set_value("", &"URL:ZeroDB")?;
        key.set_value("URL Protocol", &"")?;
        key.create_subkey("DefaultIcon")?.0.set_value("", &icon)?;
        key.create_subkey(r"shell\open\command")?.0.set_value("", &command)?;
    }
    notify_assoc_changed();
    Ok(())
}

/// Убирает то, что записал `register_file_types`.
pub fn unregister_file_types() {
    let Ok(classes) = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(r"Software\Classes", winreg::enums::KEY_ALL_ACCESS)
    else {
        return;
    };
    let _ = classes.delete_subkey_all(PROG_ID);
    for scheme in URL_SCHEMES {
        let _ = classes.delete_subkey_all(scheme);
    }
    let _ = classes.delete_subkey_all(format!(r"Applications\{EXE_NAME}"));
    for ext in AUDIO_EXTS {
        if let Ok(k) = classes.open_subkey_with_flags(format!(r".{ext}\OpenWithProgids"), winreg::enums::KEY_ALL_ACCESS) {
            let _ = k.delete_value(PROG_ID);
        }
    }
    notify_assoc_changed();
}

fn notify_assoc_changed() {
    use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
}

/// Папка из записи в «Приложениях» (прежняя установка), если есть.
pub fn installed_dir() -> Option<PathBuf> {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(UNINSTALL_KEY)
        .and_then(|k| k.get_value::<String, _>("InstallLocation"))
        .ok()
        .map(PathBuf::from)
}

/// После выхода: временная копия удаляет себя, а также `uninstall.exe` (его держит первая стадия,
/// пока ждёт) и папку установки, если она пуста (`rmdir` без `/s`).
pub fn schedule_cleanup(dir: Option<&Path>) {
    use std::os::windows::process::CommandExt;
    let Ok(me) = std::env::current_exe() else { return };
    let is_temp_copy = me.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("zerodb-uninstall-"));
    if !is_temp_copy {
        return;
    }
    let mut cmd = format!("/C ping -n 3 127.0.0.1 >nul & del /f /q \"{}\"", me.display());
    if let Some(dir) = dir {
        cmd += &format!(" & del /f /q \"{}\" & rmdir \"{}\"", dir.join(UNINSTALLER_NAME).display(), dir.display());
    }
    let _ = Command::new("cmd").raw_arg(cmd).creation_flags(CREATE_NO_WINDOW).spawn();
}

/// Запуск из папки установки: своя копия во временной папке удалит и `uninstall.exe`.
pub fn relaunch_from_temp(args: &Args, dir: &Path) -> Result<(), String> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let tmp = std::env::temp_dir().join(format!("zerodb-uninstall-{}.exe", std::process::id()));
    std::fs::copy(&me, &tmp).map_err(|e| format!("не удалось подготовить удаление: {e}"))?;
    let mut child = Command::new(&tmp)
        .args(temp_stage_args(args, dir))
        .current_dir(std::env::temp_dir())
        .spawn()
        .map_err(|e| format!("не удалось запустить удаление: {e}"))?;
    // В тихом режиме ждём, чтобы вернуть настоящий код выхода.
    if args.silent {
        let status = child.wait().map_err(|e| e.to_string())?;
        if !status.success() {
            return Err("удаление не удалось".to_owned());
        }
    }
    Ok(())
}

/// Закрывает запущенный из `dir` ZeroDB (и адаптер), чтобы файлы можно было заменить или удалить.
/// Плеер сворачивается в трей, поэтому закрытие окна не помогает — процесс завершается.
/// Ждёт до 5 с на каждый; возвращает, сколько процессов закрыто.
pub fn close_running(dir: &Path) -> usize {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
        QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
    };
    use windows::core::PWSTR;

    let me = std::process::id();
    let mut closed = 0;
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return 0 };
        let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snap, &mut entry).is_ok();
        while ok {
            let pid = entry.th32ProcessID;
            if pid != me
                && pid != 0
                && let Ok(h) =
                    OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid)
            {
                let mut buf = [0u16; 1024];
                let mut len = buf.len() as u32;
                if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok() {
                    let path = PathBuf::from(String::from_utf16_lossy(&buf[..len as usize]));
                    if should_close(&path, dir) && TerminateProcess(h, 0).is_ok() {
                        WaitForSingleObject(h, 5000);
                        closed += 1;
                    }
                }
                let _ = CloseHandle(h);
            }
            ok = Process32NextW(snap, &mut entry).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    closed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_is_created() {
        com_init();
        let tmp = std::env::temp_dir().join(format!("zerodb-lnk-test-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let target = std::env::current_exe().unwrap();
        let lnk = tmp.join(SHORTCUT_NAME);
        create_shortcut(&lnk, &target, &tmp).unwrap();
        assert!(std::fs::metadata(&lnk).unwrap().len() > 0);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn known_folders_resolve() {
        assert!(local_app_data().unwrap().is_dir());
        assert!(desktop_dir().is_some() && start_menu_dir().is_some());
    }
}
