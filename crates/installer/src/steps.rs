//! Шаги установки и удаления. Общие для мастера и тихого режима; ход сообщают через `progress`.

use std::io;
use std::path::Path;

use crate::plan::*;
use crate::{download, win};

/// Ошибка шага. `retry` — файл занят (ZeroDB запущен): мастер предложит «Повторить».
#[derive(Debug)]
pub struct StepError {
    pub message: String,
    pub retry: bool,
}

impl StepError {
    fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), retry: false }
    }
}

impl From<String> for StepError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

/// Встроенные файлы (сжаты deflate, см. build.rs). Пустой — не встроен.
pub struct Payloads {
    pub player: &'static [u8],
    pub adapter: &'static [u8],
}

fn unpack(data: &[u8], what: &str) -> Result<Vec<u8>, StepError> {
    miniz_oxide::inflate::decompress_to_vec(data)
        .map_err(|e| StepError::new(format!("установщик повреждён ({what}: {e:?})")))
}

fn busy(e: &io::Error) -> bool {
    e.raw_os_error().is_some_and(|c| c == 32 || c == 5)
}

/// Записывает файл через `.new` и замену: при ошибке старая версия остаётся.
fn replace_file(dest: &Path, bytes: &[u8], what: &str) -> Result<(), StepError> {
    let tmp = dest.with_extension("exe.new");
    std::fs::write(&tmp, bytes).map_err(|e| StepError::new(format!("не удалось записать {}: {e}", tmp.display())))?;
    std::fs::rename(&tmp, dest).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        if busy(&e) {
            StepError { message: format!("{APP_NAME} запущен — {what} не заменить. Закройте {APP_NAME} и нажмите «Повторить»."), retry: true }
        } else {
            StepError::new(format!("{}: {e}", dest.display()))
        }
    })
}

/// Ярлык в папке `dir`: создаёт или, если он не нужен, убирает. Без `integrate` (`/no-integration`) чужой ярлык
/// не трогает: он ведёт на обычную установку, а не на эту.
fn set_shortcut(
    dir: Option<std::path::PathBuf>,
    want: bool,
    integrate: bool,
    exe: &Path,
    workdir: &Path,
) -> Result<(), StepError> {
    let Some(d) = dir.filter(|_| want || integrate) else { return Ok(()) };
    let _ = std::fs::remove_file(d.join(OLD_SHORTCUT_NAME));
    let lnk = d.join(SHORTCUT_NAME);
    if want {
        win::create_shortcut(&lnk, exe, workdir).map_err(|e| StepError::new(format!("ярлык в {}: {e}", d.display())))?;
    } else {
        let _ = std::fs::remove_file(lnk);
    }
    Ok(())
}

fn dir_size(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|it| {
            it.flatten()
                .map(|e| match e.metadata() {
                    Ok(m) if m.is_dir() => dir_size(&e.path()),
                    Ok(m) => m.len(),
                    Err(_) => 0,
                })
                .sum()
        })
        .unwrap_or(0)
}

/// Установка. Возвращает примечание для последней страницы (например, что адаптер не скачался).
pub fn install(
    opts: &InstallOptions,
    payloads: &Payloads,
    version: &str,
    progress: &dyn Fn(f32, &str),
) -> Result<String, StepError> {
    if payloads.player.is_empty() {
        return Err(StepError::new("Установщик собран без плеера. Соберите его через tools/build-installer.ps1."));
    }
    let dir = &opts.dir;
    progress(0.02, "Распаковка…");
    let player = unpack(payloads.player, "плеер")?;
    std::fs::create_dir_all(dir).map_err(|e| StepError::new(format!("не удалось создать папку {}: {e}", dir.display())))?;
    progress(0.08, "Закрытие запущенного ZeroDB…");
    win::close_running(dir);
    progress(0.10, "Копирование ZeroDB…");
    let exe = dir.join(EXE_NAME);
    replace_file(&exe, &player, "файл плеера")?;

    // Копия установщика — программа удаления.
    let me = std::env::current_exe().map_err(|e| StepError::new(e.to_string()))?;
    let un = dir.join(UNINSTALLER_NAME);
    let same = matches!((me.canonicalize(), un.canonicalize()), (Ok(a), Ok(b)) if a == b);
    if !same {
        std::fs::copy(&me, &un).map_err(|e| StepError::new(format!("не удалось записать {}: {e}", un.display())))?;
    }

    progress(0.20, "Ярлыки…");
    set_shortcut(win::desktop_dir(), opts.desktop_shortcut, opts.register, &exe, dir)?;
    set_shortcut(win::start_menu_dir(), opts.start_shortcut, opts.register, &exe, dir)?;

    let mut note = String::new();
    if opts.adapters {
        if let Err(e) = install_adapter(dir, payloads, progress) {
            note = format!(
                "ZeroDB установлен, но YouTube и SoundCloud подключить не удалось: {e}\n\nМожно запустить установщик ещё раз позже."
            );
        } else {
            note = "YouTube и SoundCloud подключены: выберите чип «YouTube» или «SoundCloud» в поиске.".to_owned();
        }
    }

    if opts.register {
        progress(0.98, "Запись в «Приложения»…");
        win::write_uninstall_entry(dir, version, dir_size(dir))
            .map_err(|e| StepError::new(format!("запись в «Приложения»: {e}")))?;
        // «Открыть с помощью ZeroDB» в Проводнике; неудача не мешает установке.
        let _ = win::register_file_types(&exe);
    }
    progress(1.0, "Готово");
    Ok(note)
}

/// Обновление поверх установленного (`/update`): ярлыки остаются там, где были, адаптер
/// обновляется, только если он уже стоит (deno не перекачивается, yt-dlp — только прежний однофайловый).
pub fn update(dir: &Path, payloads: &Payloads, version: &str) -> Result<(), StepError> {
    let has_shortcut = |d: Option<std::path::PathBuf>| {
        d.is_some_and(|d| d.join(SHORTCUT_NAME).exists() || d.join(OLD_SHORTCUT_NAME).exists())
    };
    let opts = InstallOptions {
        dir: dir.to_path_buf(),
        desktop_shortcut: has_shortcut(win::desktop_dir()),
        start_shortcut: has_shortcut(win::start_menu_dir()),
        register: true,
        adapters: false,
    };
    install(&opts, payloads, version, &|_, _| {})?;
    let adapter = adapter_dir(dir).join(ADAPTER_EXE);
    if adapter.exists() && !payloads.adapter.is_empty() {
        let bytes = unpack(payloads.adapter, "адаптер")?;
        replace_file(&adapter, &bytes, "адаптер")?;
        // Прежние установки: однофайловый yt-dlp меняем на распакованный, он запускается на секунду быстрее.
        // Без сети остаётся старый.
        if adapter_dir(dir).join(YTDLP_EXE).exists() {
            let _ = download::fetch_ytdlp(&adapter_dir(dir), &|_| {});
        }
    }
    Ok(())
}

fn install_adapter(dir: &Path, payloads: &Payloads, progress: &dyn Fn(f32, &str)) -> Result<(), String> {
    if payloads.adapter.is_empty() {
        return Err("установщик собран без адаптера".to_owned());
    }
    let adir = adapter_dir(dir);
    std::fs::create_dir_all(&adir).map_err(|e| format!("{}: {e}", adir.display()))?;
    progress(0.25, "Адаптер YouTube и SoundCloud…");
    let adapter = unpack(payloads.adapter, "адаптер").map_err(|e| e.message)?;
    replace_file(&adir.join(ADAPTER_EXE), &adapter, "адаптер").map_err(|e| e.message)?;
    download::fetch_ytdlp(&adir, &|f| progress(0.30 + 0.25 * f, "Загрузка yt-dlp с GitHub…"))?;
    download::fetch_deno(&adir, &|f| progress(0.55 + 0.40 * f, "Загрузка deno с GitHub…"))?;
    Ok(())
}

/// Удаление. Фонотеку удаляет только при `remove_data`.
pub fn uninstall(
    dir: &Path,
    local_app_data: &Path,
    integrate: bool,
    remove_data: bool,
    progress: &dyn Fn(f32, &str),
) -> Result<(), StepError> {
    progress(0.05, "Закрытие запущенного ZeroDB…");
    win::close_running(dir);
    progress(0.1, "Удаление программы…");
    let exe = dir.join(EXE_NAME);
    if exe.exists()
        && let Err(e) = std::fs::remove_file(&exe)
    {
        return Err(if busy(&e) {
            StepError { message: format!("{APP_NAME} запущен. Закройте его и нажмите «Повторить»."), retry: true }
        } else {
            StepError::new(format!("{}: {e}", exe.display()))
        });
    }
    let _ = std::fs::remove_file(dir.join(format!("{EXE_NAME}.new")));
    progress(0.4, "Удаление адаптеров…");
    let adir = adapter_dir(dir);
    if adir.exists() {
        std::fs::remove_dir_all(&adir).map_err(|e| StepError::new(format!("{}: {e}", adir.display())))?;
    }
    if let Some(parent) = adir.parent() {
        let _ = std::fs::remove_dir(parent); // `adapters`, если пустая
    }
    let _ = std::fs::remove_file(dir.join(UNINSTALLER_NAME)); // из временной копии — получится
    let _ = std::fs::remove_dir(dir); // только если пустая

    if integrate {
        progress(0.6, "Ярлыки и «Приложения»…");
        for d in [win::desktop_dir(), win::start_menu_dir()].into_iter().flatten() {
            let _ = std::fs::remove_file(d.join(SHORTCUT_NAME));
            let _ = std::fs::remove_file(d.join(OLD_SHORTCUT_NAME));
        }
        win::remove_uninstall_entry(dir);
        win::unregister_file_types();
    }
    if remove_data {
        progress(0.8, "Удаление фонотеки и настроек…");
        let data = data_dir(local_app_data);
        if data.exists() {
            std::fs::remove_dir_all(&data).map_err(|e| StepError::new(format!("не удалось удалить {}: {e}", data.display())))?;
        }
    }
    progress(1.0, "Готово");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_shortcuts_survive_without_integration() {
        let dir = std::env::temp_dir().join(format!("zerodb-shortcut-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let links = [dir.join(SHORTCUT_NAME), dir.join(OLD_SHORTCUT_NAME)];
        links.iter().for_each(|l| std::fs::write(l, "x").unwrap());
        let exe = dir.join(EXE_NAME);

        set_shortcut(Some(dir.clone()), false, false, &exe, &dir).unwrap();
        assert!(links.iter().all(|l| l.exists()), "/no-integration");
        // снятая галочка в мастере — ярлык убрать
        set_shortcut(Some(dir.clone()), false, true, &exe, &dir).unwrap();
        assert!(!links.iter().any(|l| l.exists()));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
