//! Умные плейлисты (2.0): список, открытие, сохранение и удаление. Определения лежат JSON в `kv_settings`
//! (ключ `smart_playlists`), треки вычисляет `storage::Db::smart_tracks` при каждом открытии.

use core_model::i18n::{tr, trf};
use std::hash::{BuildHasher, Hasher};
use std::collections::hash_map::RandomState;
use std::time::{SystemTime, UNIX_EPOCH};

use core_model::*;

use super::Core;

const KV_SMART_PLAYLISTS: &str = "smart_playlists";

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Случайный hex-идентификатор (хеш со случайным ключом от `RandomState` и временем).
fn new_uid() -> String {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_i64(now_ms());
    hasher.write_u64(std::process::id().into());
    format!("{:016x}", hasher.finish())
}

/// Встроенные плейлисты: создаются, только если ключа в настройках ещё нет.
/// Имена хранятся по-русски (без `tr`, чтобы в базе не осела английская строка); на экране их
/// переводит презентер (`preset_display_name` в app-slint).
fn presets() -> Vec<SmartPlaylist> {
    let preset = |name: &str, rules: Vec<SmartRule>, sort: SmartSort| SmartPlaylist {
        uid: new_uid(),
        name: name.into(),
        rules,
        match_all: true,
        sort,
        limit: None,
    };
    vec![
        preset("Любимые (4★ и выше)", vec![SmartRule::MinRating(4)], SmartSort::Rating),
        preset("Часто слушаю", vec![SmartRule::PlayedAtLeast(5)], SmartSort::Plays),
        preset(
            "Давно не слушал",
            vec![SmartRule::NotPlayedForDays(60), SmartRule::PlayedAtLeast(1)],
            SmartSort::Artist,
        ),
        preset("Недавно добавленные", vec![SmartRule::AddedWithinDays(30)], SmartSort::Added),
    ]
}

impl Core {
    pub(super) fn handle_smart(&mut self, cmd: SmartCommand) {
        match cmd {
            SmartCommand::List => self.send_smart_list(),
            SmartCommand::Open { uid } => self.send_smart_detail(&uid),
            SmartCommand::Save { playlist } => self.save_smart(playlist),
            SmartCommand::Delete { uid } => self.delete_smart(&uid),
        }
    }

    /// Все определения. Если ключа нет — записывает встроенные (один раз).
    fn load_smart(&self) -> Vec<SmartPlaylist> {
        match self.db.get_setting(KV_SMART_PLAYLISTS) {
            Ok(Some(json)) => serde_json::from_str(&json).unwrap_or_else(|e| {
                log::warn!("умные плейлисты не прочитаны: {e}");
                Vec::new()
            }),
            Ok(None) => {
                let list = presets();
                self.store_smart(&list);
                list
            }
            Err(e) => {
                log::warn!("умные плейлисты не прочитаны: {e}");
                Vec::new()
            }
        }
    }

    fn store_smart(&self, list: &[SmartPlaylist]) -> bool {
        let json = match serde_json::to_string(list) {
            Ok(json) => json,
            Err(e) => {
                self.error(trf("Умные плейлисты не сохранены: {}", &[&e]));
                return false;
            }
        };
        match self.db.set_setting(KV_SMART_PLAYLISTS, &json) {
            Ok(()) => true,
            Err(e) => {
                self.error(trf("Умные плейлисты не сохранены: {}", &[&e]));
                false
            }
        }
    }

    fn send_smart_list(&self) {
        let now = now_ms();
        let mut rows = Vec::new();
        for playlist in self.load_smart() {
            match self.db.smart_tracks(&playlist, now) {
                Ok(tracks) => {
                    let track_count = u32::try_from(tracks.len()).unwrap_or(u32::MAX);
                    rows.push(SmartRow { playlist, track_count });
                }
                Err(e) => log::warn!("умный плейлист «{}» не посчитан: {e}", playlist.name),
            }
        }
        self.emit(CoreEvent::Smart(SmartEvent::List { rows }));
    }

    fn send_smart_detail(&self, uid: &str) {
        let Some(playlist) = self.load_smart().into_iter().find(|p| p.uid == uid) else {
            return self.error(tr("Умный плейлист не найден"));
        };
        match self.db.smart_tracks(&playlist, now_ms()) {
            Ok(tracks) => self.emit(CoreEvent::Smart(SmartEvent::Detail { playlist, tracks })),
            Err(e) => self.error(trf("Умный плейлист не открыт: {}", &[&e])),
        }
    }

    fn save_smart(&self, mut playlist: SmartPlaylist) {
        playlist.name = playlist.name.trim().to_string();
        if playlist.name.is_empty() {
            return self.error(tr("Укажите название умного плейлиста"));
        }
        let mut list = self.load_smart();
        if playlist.uid.is_empty() {
            playlist.uid = new_uid();
            list.push(playlist.clone());
        } else if let Some(slot) = list.iter_mut().find(|p| p.uid == playlist.uid) {
            *slot = playlist.clone();
        } else {
            list.push(playlist.clone());
        }
        if !self.store_smart(&list) {
            return;
        }
        self.emit(CoreEvent::Smart(SmartEvent::Saved { uid: playlist.uid }));
        self.send_smart_list();
    }

    fn delete_smart(&self, uid: &str) {
        let mut list = self.load_smart();
        let before = list.len();
        list.retain(|p| p.uid != uid);
        if list.len() == before {
            return self.error(tr("Умный плейлист не найден"));
        }
        if !self.store_smart(&list) {
            return;
        }
        self.emit(CoreEvent::Smart(SmartEvent::Deleted { uid: uid.to_string() }));
        self.send_smart_list();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_have_distinct_uids_and_fixed_names() {
        let list = presets();
        assert_eq!(list.len(), 4);
        assert!(list.iter().all(|p| p.uid.len() == 16 && p.uid.chars().all(|c| c.is_ascii_hexdigit())));
        assert_ne!(list[0].uid, list[1].uid);
        assert_eq!(list[0].name, "Любимые (4★ и выше)");
    }
}
