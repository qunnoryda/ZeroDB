//! Установщик ZeroDB для текущего пользователя (без прав администратора).
//!
//! Без параметров — мастер: приветствие → папка и ярлыки → YouTube/SoundCloud (адаптер, yt-dlp и
//! deno скачиваются с GitHub) → ход → «Готово». `uninstall.exe /uninstall` — мастер удаления
//! (фонотеку удаляет только по отдельной галочке). Для скриптов: `/silent`, `/dir <папка>`,
//! `/no-integration`, `/adapters`; `/update /dir <папка>` — обновление из плеера (см. `plan.rs`).
#![cfg_attr(windows, windows_subsystem = "windows")]

mod plan;
#[cfg(windows)]
mod download;
#[cfg(windows)]
mod gui;
#[cfg(windows)]
mod steps;
#[cfg(windows)]
mod win;

/// Плеер и адаптер, встроенные при сборке (`build.rs`), сжатые deflate. Пустые — не встроены.
static PLAYER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/payload.bin"));
static ADAPTER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/adapter.bin"));
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Версия для людей: `2.0.0-preview` → `2.0-preview`, `1.5.0` → `1.5`, `1.4.2` → `1.4.2`
/// (нулевой третий номер не показываем; хвост пробной версии остаётся).
#[cfg_attr(not(windows), allow(dead_code))]
fn display_version(v: &str) -> String {
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (v, None),
    };
    let core = core.strip_suffix(".0").filter(|c| c.contains('.')).unwrap_or(core);
    match pre {
        Some(p) => format!("{core}-{p}"),
        None => core.to_owned(),
    }
}


#[cfg(windows)]
fn main() {
    let code = match plan::parse_args(std::env::args().skip(1)) {
        Ok(args) => run(&args),
        Err(e) => {
            win::error(&format!("{e}\n\nПараметры: /uninstall, /silent, /dir <папка>, /no-integration, /adapters, /update"));
            2
        }
    };
    std::process::exit(code);
}

#[cfg(windows)]
fn run(args: &plan::Args) -> i32 {
    use plan::Mode;
    win::com_init();
    let payloads = steps::Payloads { player: PLAYER, adapter: ADAPTER };
    // Везде, где версию видит человек (мастер, «Программы и компоненты»): «2.0-preview».
    let version: &'static str = Box::leak(display_version(VERSION).into_boxed_str());
    let result: Result<(), String> = (|| {
        let lad = win::local_app_data()?;
        let dir = args.dir.clone().unwrap_or_else(|| plan::default_install_dir(&lad));
        match (&args.mode, args.silent) {
            (Mode::Install, _) if args.update => {
                // Плеер, запустивший обновление, к этому моменту обычно уже закрылся; `install`
                // всё равно закроет оставшиеся процессы из папки установки.
                steps::update(&dir, &payloads, version).map_err(|e| e.message)?;
                let _ = std::process::Command::new(dir.join(plan::EXE_NAME)).current_dir(&dir).spawn();
                Ok(())
            }
            (Mode::Install, false) => gui::run_install(payloads, version, args.dir.clone(), args.integrate),
            (Mode::Install, true) => {
                let opts = plan::InstallOptions {
                    dir,
                    desktop_shortcut: args.integrate,
                    start_shortcut: args.integrate,
                    register: args.integrate,
                    adapters: args.adapters,
                };
                steps::install(&opts, &payloads, version, &|_, _| {}).map(|_| ()).map_err(|e| e.message)
            }
            (Mode::Uninstall, _) => win::relaunch_from_temp(args, &dir),
            (Mode::UninstallFromTemp, silent) => {
                let ok = if silent {
                    steps::uninstall(&dir, &lad, args.integrate, false, &|_, _| {}).map_err(|e| e.message).map(|_| true)
                } else {
                    gui::run_uninstall(dir.clone(), args.integrate)
                };
                win::schedule_cleanup(if matches!(ok, Ok(true)) { Some(&dir) } else { None });
                ok.map(|_| ())
            }
        }
    })();
    match result {
        Ok(()) => 0,
        Err(e) => {
            if !args.silent || args.update {
                win::error(&if args.update { format!("Не удалось обновить ZeroDB: {e}") } else { e });
            }
            1
        }
    }
}

#[cfg(not(windows))]
fn main() {
    let _ = (PLAYER, ADAPTER, VERSION);
    eprintln!("Установщик ZeroDB работает только в Windows.");
    std::process::exit(1);
}
