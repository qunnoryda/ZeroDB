//! Настройка «Размытие» («Оформление»): в каких частях окна видна размытая обложка играющего
//! трека — левая панель, центр, правая панель, нижняя панель, — и прозрачность и тон вуали над ней.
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
    pub left: bool,
    pub center: bool,
    pub right: bool,
    pub bottom: bool,
    /// прозрачность вуали: 0 плотнее … 1 прозрачнее
    pub clarity: f32,
    /// тон вуали: 0 темнее … 1 светлее, 0,5 — цвет темы
    pub tone: f32,
}

impl Default for BlurZones {
    fn default() -> Self {
        Self { left: true, center: true, right: true, bottom: true, clarity: 0.5, tone: 0.5 }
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

/// Сохраняет настройку. Ошибки записи только в лог.
pub fn save(path: &Path, zones: BlurZones) {
    let result = (|| -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, serde_json::to_string(&zones).map_err(std::io::Error::other)?)
    })();
    if let Err(e) = result {
        log::warn!("blur: не удалось сохранить {}: {e}", path.display());
    }
}

impl Presenter {
    /// Применяет сохранённую настройку при запуске.
    pub fn load_blur_zones(&mut self, path: PathBuf) {
        let zones = load(&path);
        if let Some(ui) = self.ui() {
            let a = ui.global::<Ambient>();
            a.set_left(zones.left);
            a.set_center(zones.center);
            a.set_right(zones.right);
            a.set_bottom(zones.bottom);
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
                left: a.get_left(),
                center: a.get_center(),
                right: a.get_right(),
                bottom: a.get_bottom(),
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
        let z = BlurZones { left: false, center: true, right: false, bottom: true, clarity: 0.25, tone: 0.75 };
        save(&path, z);
        assert_eq!(load(&path), z);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
