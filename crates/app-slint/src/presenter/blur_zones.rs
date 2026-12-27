//! Настройка «Обложка на фоне» («Оформление»): видна ли за страницей размытая обложка играющего
//! трека, прозрачность и тон вуали над ней.
//! Только на этом устройстве:
//! файл `blur.json` в папке данных. Состояние в UI — глобальное `Ambient`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use slint::ComponentHandle;

use super::Presenter;
use crate::Ambient;

/// Содержимое `blur.json`. Нет файла или поля — размытие включено.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BlurZones {
    pub center: bool,
    /// прозрачность вуали: 0 плотнее … 1 прозрачнее
    pub clarity: f32,
    /// тон вуали: 0 темнее … 1 светлее, 0,5 — цвет темы
    pub tone: f32,
}

impl Default for BlurZones {
    fn default() -> Self {
        Self { center: true, clarity: 0.5, tone: 0.5 }
    }
}

/// Читает настройку; при отсутствии или порче файла — всё включено (порча — в лог).
pub fn load(path: &Path) -> BlurZones {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
            log::warn!("blur: повреждённый {}: {e}", path.display());
            BlurZones::default()
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => BlurZones::default(),
        Err(e) => {
            log::warn!("blur: не удалось прочитать {}: {e}", path.display());
            BlurZones::default()
        }
    }
}

#[cfg(not(test))]
static WRITER: std::sync::OnceLock<std::sync::mpsc::Sender<(PathBuf, String)>> = std::sync::OnceLock::new();

#[cfg(not(test))]
fn writer() -> Option<&'static std::sync::mpsc::Sender<(PathBuf, String)>> {
    if let Some(tx) = WRITER.get() {
        return Some(tx);
    }
    let (tx, rx) = std::sync::mpsc::channel::<(PathBuf, String)>();
    match std::thread::Builder::new().name("blur-zones-save".into()).spawn(move || {
        while let Ok((mut path, mut text)) = rx.recv() {
            // Сливаем накопившиеся сообщения: пишем только самую свежую версию.
            while let Ok(next) = rx.try_recv() {
                (path, text) = next;
            }
            write_text(&path, text);
        }
    }) {
        Ok(_) => {
            let _ = WRITER.set(tx);
            WRITER.get()
        }
        Err(e) => {
            log::warn!("blur: не удалось запустить поток записи: {e}");
            None
        }
    }
}

fn write_text(path: &Path, text: String) {
    let result = (|| -> std::io::Result<()> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        crate::atomic_file::write(path, text)
    })();
    if let Err(e) = result {
        log::warn!("blur: не удалось сохранить {}: {e}", path.display());
    }
}

/// Сохраняет настройку в фоновом потоке. Ошибки записи только в лог.
pub fn save(path: &Path, zones: BlurZones) {
    let text = match serde_json::to_string(&zones) {
        Ok(text) => text,
        Err(e) => {
            log::warn!("blur: не удалось сохранить {}: {e}", path.display());
            return;
        }
    };
    #[cfg(test)]
    {
        write_text(path, text);
    }
    #[cfg(not(test))]
    match writer() {
        Some(tx) => {
            if let Err(err) = tx.send((path.to_path_buf(), text)) {
                let (path, text) = err.0;
                write_text(&path, text);
            }
        }
        None => write_text(path, text),
    }
}

impl Presenter {
    /// Применяет сохранённую настройку при запуске.
    pub fn load_blur_zones(&mut self, path: PathBuf) {
        let zones = load(&path);
        if let Some(ui) = self.ui() {
            let a = ui.global::<Ambient>();
            a.set_center(zones.center);
            a.set_clarity(zones.clarity.clamp(0.0, 1.0));
            a.set_tone(zones.tone.clamp(0.0, 1.0));
        }
        self.blur_zones_path = Some(path);
    }

    /// Пользователь переключил часть окна или отпустил ползунок в настройках: сохраняем.
    pub fn blur_zones_changed(&self) {
        let (Some(ui), Some(path)) = (self.ui(), &self.blur_zones_path) else { return };
        let a = ui.global::<Ambient>();
        save(
            path,
            BlurZones {
                center: a.get_center(),
                clarity: a.get_clarity(),
                tone: a.get_tone(),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_partial_file_keeps_blur_on() {
        let dir = std::env::temp_dir().join(format!("zerodb-blur-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("blur.json");
        assert_eq!(load(&path), BlurZones::default());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, r#"{"center":false}"#).unwrap();
        assert_eq!(load(&path), BlurZones { center: false, ..BlurZones::default() });
        let z = BlurZones { center: true, clarity: 0.25, tone: 0.75 };
        save(&path, z);
        assert_eq!(load(&path), z);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
