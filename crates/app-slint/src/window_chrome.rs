//! Своя верхняя панель вместо рамки Windows. Рамку снимает сам Slint (no-frame), изменение размера за
//! края тоже делает он. Здесь — только команды верхней панели (`window-drag`, `window-minimize`,
//! `window-toggle-maximize`, `window-close`) и состояние «развёрнуто» (`window-maximized`).
//!
//! Крестик ведёт себя как у Windows: окно прячется в трей (см. `background.rs`, `wire_close`).
//! Отправляем событие закрытия отложенно, чтобы окно не пряталось внутри обработчика щелчка.

use std::time::Duration;

use slint::ComponentHandle;
use slint::winit_030::WinitWindowAccessor;

use crate::AppWindow;

/// Размер окна из ключа `--size=1536x864` (без рамки Windows, в точках при масштабе 100 %).
pub fn size_arg(arg: &str) -> Option<(f32, f32)> {
    let (w, h) = arg.strip_prefix("--size=")?.split_once(['x', 'X', '×'])?;
    let side = |s: &str| s.trim().parse::<u16>().ok().filter(|v| (360..=16000).contains(v)).map(f32::from);
    Some((side(w)?, side(h)?))
}

/// Отделяет ключ размера от файлов командной строки.
pub fn split_size(args: Vec<String>) -> (Vec<String>, Option<(f32, f32)>) {
    let size = args.iter().find_map(|a| size_arg(a));
    (args.into_iter().filter(|a| size_arg(a).is_none()).collect(), size)
}

/// Ставит размер показанному окну: выходит из мини-плеера и из развёрнутого состояния.
pub fn resize(ui: &AppWindow, (w, h): (f32, f32)) {
    if ui.get_mini_mode() {
        ui.invoke_exit_mini();
    }
    let weak = ui.as_weak();
    // выход из мини-плеера возвращает прежний размер на следующем шаге — наш ставим после него
    slint::Timer::single_shot(Duration::ZERO, move || {
        if let Some(ui) = weak.upgrade() {
            ui.window().set_maximized(false);
            ui.window().set_size(slint::LogicalSize::new(w, h));
            sync_maximized(&ui);
        }
    });
}

/// Подключает команды верхней панели. Вызывать до `ui.show()`.
pub fn install(ui: &AppWindow) {
    let weak = ui.as_weak();
    ui.on_window_drag(move || {
        if let Some(ui) = weak.upgrade() {
            let _ = ui.window().with_winit_window(|w| w.drag_window());
        }
    });

    let weak = ui.as_weak();
    ui.on_window_minimize(move || {
        if let Some(ui) = weak.upgrade() {
            let _ = ui.window().with_winit_window(|w| w.set_minimized(true));
        }
    });

    let weak = ui.as_weak();
    ui.on_window_toggle_maximize(move || {
        if let Some(ui) = weak.upgrade() {
            let now = !ui.window().is_maximized();
            ui.window().set_maximized(now);
            ui.set_window_maximized(now);
        }
    });

    let weak = ui.as_weak();
    ui.on_window_close(move || {
        let weak = weak.clone();
        slint::Timer::single_shot(Duration::ZERO, move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().dispatch_event(slint::platform::WindowEvent::CloseRequested);
            }
        });
    });
}

/// Полный экран из развёрнутого окна. У окна без рамки winit в `WM_NCCALCSIZE` обрезает развёрнутое окно по
/// рабочей области монитора и делает это даже в полноэкранном режиме: окно занимало весь экран, а рисовалось
/// без полосы на месте панели задач. Пока режим включён, отвечаем сами: содержимое — во всё окно.
/// Вызывать до `Window::set_fullscreen`.
#[cfg(windows)]
pub fn allow_full_monitor(window: &slint::Window, on: bool) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
    use windows_sys::Win32::UI::WindowsAndMessaging::{IsZoomed, WM_NCCALCSIZE};

    static FULL: AtomicBool = AtomicBool::new(false);
    const ID: usize = 0x5A44;

    unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, _id: usize, _data: usize) -> LRESULT {
        // SAFETY: hwnd пришёл от Windows; ответ 0 при w != 0 оставляет предложенный прямоугольник окна.
        unsafe {
            if msg == WM_NCCALCSIZE && w != 0 && FULL.load(Ordering::Relaxed) && IsZoomed(hwnd) != 0 {
                return 0;
            }
            DefSubclassProc(hwnd, msg, w, l)
        }
    }

    FULL.store(on, Ordering::Relaxed);
    if on && let Some(hwnd) = crate::media_controls::hwnd(window) {
        // SAFETY: окно живое и своё, вызов из его потока; повторный вызов с тем же ID ничего не добавляет.
        if unsafe { SetWindowSubclass(hwnd as HWND, Some(proc), ID, 0) } == 0 {
            log::warn!("полный экран: обработчик окна не поставлен");
        }
    }
}

#[cfg(not(windows))]
pub fn allow_full_monitor(_window: &slint::Window, _on: bool) {}

/// Ставит `window-maximized` по состоянию окна. Берём признак прямо у winit: при обработке
/// события изменения размера Slint своё состояние может ещё не обновить.
pub fn sync_maximized(ui: &AppWindow) {
    let maximized = ui.window().with_winit_window(|w| w.is_maximized()).unwrap_or_else(|| ui.window().is_maximized());
    if ui.get_window_maximized() != maximized {
        ui.set_window_maximized(maximized);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_key_is_parsed_and_split_from_files() {
        assert_eq!(size_arg("--size=1536x864"), Some((1536.0, 864.0)));
        for bad in ["--size=1536", "--size=ax5", "--size=10x10", "1536x864", "song.mp3"] {
            assert_eq!(size_arg(bad), None, "{bad}");
        }
        let args = vec!["--size=1536x864".to_owned(), "song.mp3".to_owned()];
        assert_eq!(split_size(args), (vec!["song.mp3".to_owned()], Some((1536.0, 864.0))));
    }
}
