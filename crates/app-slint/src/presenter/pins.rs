//! Закреплённые плейлисты: на экране «Плейлисты» они стоят первыми. Список — в `sidebar.json` папки данных
//! (имя файла осталось от прежнего сайдбара); чужие записи этого файла не трогаем.

use std::path::{Path, PathBuf};

use core_model::PlaylistRow;
use serde_json::{Map, Value, json};
use slint::ComponentHandle;

use super::Presenter;
use crate::PinActions;

#[derive(Default)]
pub(super) struct PinState {
    file: Map<String, Value>,
    path: Option<PathBuf>,
    /// id закреплённых плейлистов, последний закреплённый — первым.
    ids: Vec<i64>,
    revision: i32,
}

/// id плейлиста из записи `{"r": {"type": "playlist", "id": 7}, …}`; у альбомов и треков — `None`.
fn playlist_id(entry: &Value) -> Option<i64> {
    let r = entry.get("r")?;
    (r.get("type")?.as_str()? == "playlist").then(|| r.get("id")?.as_i64())?
}

impl PinState {
    fn load(path: &Path) -> Self {
        let file: Map<String, Value> = match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
                log::warn!("закреплённое: повреждённый {}: {e}", path.display());
                Map::new()
            }),
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    log::warn!("закреплённое: не удалось прочитать {}: {e}", path.display());
                }
                Map::new()
            }
        };
        let ids = file.get("pinned").and_then(Value::as_array).map_or_else(Vec::new, |a| a.iter().filter_map(playlist_id).collect());
        Self { file, path: Some(path.to_path_buf()), ids, revision: 0 }
    }

    pub(super) fn is_pinned(&self, id: i64) -> bool {
        self.ids.contains(&id)
    }

    /// Место среди закреплённых; у незакреплённых — после всех.
    pub(super) fn position(&self, id: i64) -> usize {
        self.ids.iter().position(|x| *x == id).unwrap_or(usize::MAX)
    }

    fn toggle(&mut self, id: i64) {
        if let Some(i) = self.ids.iter().position(|x| *x == id) {
            self.ids.remove(i);
        } else {
            self.ids.insert(0, id);
        }
    }

    fn save(&mut self) {
        let Some(path) = &self.path else { return };
        let other = self.file.get("pinned").and_then(Value::as_array).cloned().unwrap_or_default();
        let entries: Vec<Value> = self
            .ids
            .iter()
            .map(|id| json!({ "r": { "type": "playlist", "id": id }, "title": "", "subtitle": "" }))
            .chain(other.into_iter().filter(|e| playlist_id(e).is_none()))
            .collect();
        self.file.insert("pinned".into(), Value::Array(entries));
        let text = Value::Object(self.file.clone()).to_string();
        if let Err(e) = crate::atomic_file::write(path, text) {
            log::warn!("закреплённое: не удалось сохранить {}: {e}", path.display());
        }
    }
}

impl Presenter {
    /// Читает закреплённое из папки данных (сразу после создания презентера).
    pub fn load_pins(&mut self, path: PathBuf) {
        self.pins = PinState::load(&path);
    }

    /// Пришёл новый список плейлистов: удалённые больше не закреплены.
    pub(super) fn pins_sync(&mut self, rows: &[PlaylistRow]) {
        let before = self.pins.ids.len();
        self.pins.ids.retain(|id| rows.iter().any(|r| r.id.0 == *id));
        if self.pins.ids.len() != before {
            self.pins_changed();
        }
    }

    /// Закрепить или открепить плейлист: он встаёт первым на экране «Плейлисты».
    pub fn toggle_pin_playlist(&mut self, id: i64) {
        self.pins.toggle(id);
        self.pins_changed();
        self.arrange_playlists();
    }

    pub fn is_playlist_pinned(&self, id: i64) -> bool {
        self.pins.is_pinned(id)
    }

    fn pins_changed(&mut self) {
        self.pins.save();
        self.pins.revision = self.pins.revision.wrapping_add(1);
        if let Some(ui) = self.ui() {
            ui.global::<PinActions>().set_revision(self.pins.revision);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_sidebar_file_is_read_and_foreign_entries_survive() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("sidebar.json");
        std::fs::write(
            &path,
            r#"{"pinned":[{"r":{"type":"album","title":"A","artist":"B"},"title":"A","subtitle":"B"},
                {"r":{"type":"playlist","id":7},"title":"Mix","subtitle":""}],"recent":[],"library_collapsed":true}"#,
        )
        .unwrap();
        let mut p = PinState::load(&path);
        assert_eq!(p.ids, [7]);
        p.toggle(3);
        assert_eq!((p.position(3), p.position(7), p.position(1)), (0, 1, usize::MAX));
        p.toggle(7);
        p.save();
        let again = PinState::load(&path);
        assert_eq!(again.ids, [3]);
        assert_eq!(again.file["pinned"].as_array().unwrap().len(), 2, "альбом остался в файле");
        assert_eq!(again.file["library_collapsed"], true);
    }

    #[test]
    fn missing_or_broken_file_means_nothing_pinned() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(PinState::load(&tmp.path().join("нет.json")).ids.is_empty());
        let bad = tmp.path().join("bad.json");
        std::fs::write(&bad, "[1,").unwrap();
        assert!(PinState::load(&bad).ids.is_empty());
    }
}
