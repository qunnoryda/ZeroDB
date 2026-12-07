//! Мастер установки/удаления на Slint. Работа идёт в фоновом потоке, ход — через `invoke_from_event_loop`.

use std::path::PathBuf;
use std::rc::Rc;

use slint::ComponentHandle;

use crate::plan::*;
use crate::steps::{self, Payloads, StepError};
use crate::win;

slint::include_modules!();

fn set_progress(weak: &slint::Weak<Wizard>, value: f32, text: &str) {
    let weak = weak.clone();
    let text = text.to_owned();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_progress(value);
            ui.set_progress_text(text.into());
        }
    });
}

fn show_error(ui: &Wizard, e: StepError) {
    ui.set_error_text(e.message.into());
    ui.set_can_retry(e.retry);
    ui.set_page(5);
}

pub fn run_install(payloads: Payloads, version: &'static str, preset_dir: Option<PathBuf>, integrate: bool) -> Result<(), String> {
    let lad = win::local_app_data()?;
    let previous = win::installed_dir();
    let dir = preset_dir.or_else(|| previous.clone()).unwrap_or_else(|| default_install_dir(&lad));
    let ui = Wizard::new().map_err(|e| e.to_string())?;
    ui.set_mode(0);
    ui.set_page(0);
    ui.set_version(version.into());
    ui.set_install_dir(dir.display().to_string().into());
    ui.set_data_dir(data_dir(&lad).display().to_string().into());
    ui.set_updating(dir.join(EXE_NAME).exists());
    let adapters_installed = adapter_dir(&dir).join(ADAPTER_EXE).exists();
    ui.set_adapters_installed(adapters_installed);
    ui.set_adapters(adapters_installed);
    // Без интеграции (проверка) ярлыки по умолчанию выключены; при обновлении — как были.
    if !integrate {
        ui.set_desktop_shortcut(false);
        ui.set_start_shortcut(false);
    } else if dir.join(EXE_NAME).exists() {
        ui.set_desktop_shortcut(win::desktop_dir().is_some_and(|d| d.join(SHORTCUT_NAME).exists()));
        ui.set_start_shortcut(win::start_menu_dir().is_some_and(|d| d.join(SHORTCUT_NAME).exists()));
    }

    let weak = ui.as_weak();
    ui.on_browse(move || {
        let Some(ui) = weak.upgrade() else { return };
        let start = PathBuf::from(ui.get_install_dir().as_str());
        let mut dlg = rfd::FileDialog::new().set_title("Папка для ZeroDB");
        if let Some(parent) = start.parent().filter(|p| p.is_dir()) {
            dlg = dlg.set_directory(parent);
        }
        if let Some(p) = dlg.pick_folder() {
            // Выбрали общую папку (например, «Программы») — ставим в подпапку ZeroDB.
            let p = if p.join(EXE_NAME).exists() || p.file_name().is_some_and(|n| n == INSTALL_DIR_NAME) {
                p
            } else {
                p.join("ZeroDB")
            };
            ui.set_install_dir(p.display().to_string().into());
            ui.set_updating(p.join(EXE_NAME).exists());
        }
    });

    let start = {
        let weak = ui.as_weak();
        let payloads = Rc::new(payloads);
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let opts = InstallOptions {
                dir: PathBuf::from(ui.get_install_dir().trim()),
                desktop_shortcut: ui.get_desktop_shortcut(),
                start_shortcut: ui.get_start_shortcut(),
                register: integrate,
                adapters: ui.get_adapters(),
            };
            ui.set_progress(0.0);
            ui.set_progress_text("".into());
            ui.set_page(3);
            let weak = ui.as_weak();
            let p = Payloads { player: payloads.player, adapter: payloads.adapter };
            std::thread::spawn(move || {
                win::com_init();
                let result = steps::install(&opts, &p, version, &|v, t| set_progress(&weak, v, t));
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak.upgrade() else { return };
                    match result {
                        Ok(note) => {
                            ui.set_done_note(note.into());
                            ui.set_page(4);
                        }
                        Err(e) => show_error(&ui, e),
                    }
                });
            });
        }
    };
    let start = Rc::new(start);
    let s1 = start.clone();
    ui.on_start_install(move || s1());
    let s2 = start.clone();
    ui.on_retry(move || s2());

    let weak = ui.as_weak();
    ui.on_finish(move || {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_launch() {
            let dir = PathBuf::from(ui.get_install_dir().trim());
            let _ = std::process::Command::new(dir.join(EXE_NAME)).current_dir(&dir).spawn();
        }
        let _ = slint::quit_event_loop();
    });
    ui.on_cancel(|| {
        let _ = slint::quit_event_loop();
    });
    ui.run().map_err(|e| e.to_string())
}

/// Удаление (вторая стадия, из временной копии). Возвращает, удалено ли.
pub fn run_uninstall(dir: PathBuf, integrate: bool) -> Result<bool, String> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let lad = win::local_app_data()?;
    let ui = Wizard::new().map_err(|e| e.to_string())?;
    ui.set_mode(1);
    ui.set_page(10);
    ui.set_version(crate::VERSION.into());
    ui.set_install_dir(dir.display().to_string().into());
    ui.set_data_dir(data_dir(&lad).display().to_string().into());
    let done = Arc::new(AtomicBool::new(false));

    let start = {
        let weak = ui.as_weak();
        let done = done.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let remove_data = ui.get_remove_data();
            ui.set_progress(0.0);
            ui.set_page(11);
            let weak = ui.as_weak();
            let (dir, lad, done) = (dir.clone(), lad.clone(), done.clone());
            std::thread::spawn(move || {
                win::com_init();
                let result = steps::uninstall(&dir, &lad, integrate, remove_data, &|v, t| set_progress(&weak, v, t));
                if result.is_ok() {
                    done.store(true, Ordering::SeqCst);
                }
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak.upgrade() else { return };
                    match result {
                        Ok(()) => ui.set_page(12),
                        Err(e) => show_error(&ui, e),
                    }
                });
            });
        }
    };
    let start = Rc::new(start);
    let s1 = start.clone();
    ui.on_start_uninstall(move || s1());
    let s2 = start.clone();
    ui.on_retry(move || s2());
    ui.on_finish(|| {
        let _ = slint::quit_event_loop();
    });
    ui.on_cancel(|| {
        let _ = slint::quit_event_loop();
    });
    ui.run().map_err(|e| e.to_string())?;
    Ok(done.load(Ordering::SeqCst))
}
