//! Первоначальная настройка (онбординг): показывается один раз — и новым пользователям, и тем,
//! кто обновился с прошлых версий (у них флага ещё нет). Флаг — файл `onboarding.json`
//! в папке данных с версией пройденного экрана.

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::Presenter;

/// Версия экрана. Поднимается, когда онбординг нужно показать всем заново.
pub const ONBOARDING_VERSION: u32 = 1;

/// Содержимое `onboarding.json`.
#[derive(Serialize, Deserialize)]
struct Flag {
    version: u32,
}

/// Нужно ли показать онбординг: нет файла, он не читается или его версия меньше текущей.
pub fn needs_onboarding(path: &Path) -> bool {
    match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<Flag>(&text) {
            Ok(flag) => flag.version < ONBOARDING_VERSION,
            Err(e) => {
                log::warn!("onboarding: повреждённый {}: {e}", path.display());
                true
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => {
            log::warn!("onboarding: не удалось прочитать {}: {e}", path.display());
            true
        }
    }
}

/// Запоминает, что онбординг пройден. Ошибки записи только в лог.
pub fn mark_done(path: &Path) {
    let result = (|| -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string(&Flag { version: ONBOARDING_VERSION }).map_err(std::io::Error::other)?;
        crate::atomic_file::write(path, text)
    })();
    if let Err(e) = result {
        log::warn!("onboarding: не удалось сохранить {}: {e}", path.display());
    }
}

impl Presenter {
    /// Открывает онбординг, если он ещё не пройден. Вызывается сразу после создания презентера.
    pub fn start_onboarding(&mut self, path: std::path::PathBuf) {
        if needs_onboarding(&path)
            && let Some(ui) = self.ui()
        {
            ui.set_onboarding_open(true);
        }
        self.onboarding_path = Some(path);
    }

    /// Пользователь прошёл или пропустил онбординг: запоминаем и закрываем экран.
    pub fn finish_onboarding(&mut self) {
        if let Some(path) = &self.onboarding_path {
            mark_done(path);
        }
        if let Some(ui) = self.ui() {
            ui.set_onboarding_open(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Отдельная папка для теста; старые остатки удаляются.
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("zerodb-onboarding-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("создание папки теста");
        dir
    }

    #[test]
    fn нет_файла_значит_показать() {
        let dir = scratch("missing");
        assert!(needs_onboarding(&dir.join("onboarding.json")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn после_mark_done_не_показываем() {
        let dir = scratch("done");
        let path = dir.join("onboarding.json");
        mark_done(&path);
        assert!(!needs_onboarding(&path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn мусор_в_файле_значит_показать() {
        let dir = scratch("garbage");
        let path = dir.join("onboarding.json");
        std::fs::write(&path, "не json {{{").expect("запись мусора");
        assert!(needs_onboarding(&path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn старая_версия_значит_показать() {
        let dir = scratch("old");
        let path = dir.join("onboarding.json");
        std::fs::write(&path, r#"{"version":0}"#).expect("запись старой версии");
        assert!(needs_onboarding(&path));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
