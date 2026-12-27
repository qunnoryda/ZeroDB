//! Оболочка Windows: корзина.

use core_model::i18n::{tr, trf};

/// Отправляет файл в корзину. Если корзины на диске нет, Windows сначала спросит, удалить ли
/// файл навсегда (`FOF_WANTNUKEWARNING`).
#[cfg(windows)]
pub fn move_to_recycle_bin(path: &str) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::{
        FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_WANTNUKEWARNING, SHFILEOPSTRUCTW, SHFileOperationW,
    };
    if !std::path::Path::new(path).exists() {
        return Err(tr("файла уже нет"));
    }
    // pFrom — список путей, каждый с нулём на конце, и ещё один нуль в конце списка.
    let from: Vec<u16> = path.encode_utf16().chain([0, 0]).collect();
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: from.as_ptr(),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING) as u16,
        ..Default::default()
    };
    let code = unsafe { SHFileOperationW(&mut op) };
    if code != 0 {
        return Err(trf("код {}", &[&format!("{code:#x}")]));
    }
    if op.fAnyOperationsAborted != 0 {
        return Err(tr("удаление отменено"));
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn move_to_recycle_bin(_path: &str) -> Result<(), String> {
    Err(tr("корзина есть только в Windows"))
}

/// Отправляет файл в корзину в фоновом потоке, чтобы `SHFileOperationW` не вешал UI.
pub fn move_to_recycle_bin_async(
    path: String,
    done: impl FnOnce(String, Result<(), String>) + Send + 'static,
) -> Result<(), String> {
    std::thread::Builder::new()
        .name("recycle-bin".into())
        .spawn(move || {
            let result = move_to_recycle_bin(&path);
            done(path, result);
        })
        .map(|_| ())
        .map_err(|e| e.to_string())
}
