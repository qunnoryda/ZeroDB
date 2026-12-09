//! Умные плейлисты (2.0): правила, сортировка и лимит. Определения хранятся JSON в `kv_settings`
//! (ключ `smart_playlists`); SQL по правилам строит `storage::smart`, список и редактор — presenter.

use serde::{Deserialize, Serialize};

use crate::LibraryTrackRow;

/// Одно правило. `Genre` и `Artist` — подстрока без учёта регистра; пустое значение правило не ограничивает.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum SmartRule {
    /// Жанр содержит строку.
    Genre { contains: String },
    /// Год в диапазоне (границы включительно; без границы — открыт). Треки без года не попадают.
    YearRange { from: Option<i32>, to: Option<i32> },
    /// Оценка не ниже 1–5 звёзд.
    MinRating(u8),
    /// Не слушал за последние N дней (никогда не слушал — тоже подходит).
    NotPlayedForDays(u32),
    /// Слушал не меньше N раз (засчитываются прослушивания не короче 30 с).
    PlayedAtLeast(u32),
    /// Добавлен в фонотеку за последние N дней.
    AddedWithinDays(u32),
    /// Исполнитель содержит строку.
    Artist { contains: String },
}

/// Порядок треков умного плейлиста. Значения совпадают с порядками экрана «Треки», плюс «Случайно».
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SmartSort {
    /// Исполнитель → альбом → номер.
    #[default]
    Artist,
    Title,
    /// Сначала недавно добавленные.
    Added,
    /// Сначала самые прослушиваемые.
    Plays,
    /// Сначала новые по году.
    Year,
    /// Сначала с высокой оценкой.
    Rating,
    /// Случайный порядок при каждом открытии.
    Random,
}

impl SmartSort {
    /// Порядок переключателя в редакторе.
    pub const ALL: [SmartSort; 7] = [
        SmartSort::Artist,
        SmartSort::Title,
        SmartSort::Added,
        SmartSort::Plays,
        SmartSort::Year,
        SmartSort::Rating,
        SmartSort::Random,
    ];

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|s| *s == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

fn default_true() -> bool {
    true
}

/// Умный плейлист: треки не хранятся, а вычисляются по правилам при каждом открытии.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmartPlaylist {
    /// Случайный hex-идентификатор; пустой — плейлист ещё не сохранён.
    pub uid: String,
    pub name: String,
    #[serde(default)]
    pub rules: Vec<SmartRule>,
    /// true — все правила (И), false — любое правило (ИЛИ).
    #[serde(default = "default_true")]
    pub match_all: bool,
    #[serde(default)]
    pub sort: SmartSort,
    /// Сколько треков максимум; None — без ограничения.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Строка списка: плейлист и сколько в нём треков сейчас.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmartRow {
    pub playlist: SmartPlaylist,
    pub track_count: u32,
}

#[derive(Clone, Debug)]
pub enum SmartCommand {
    /// Список умных плейлистов. Если их ещё не было — создаются встроенные. Придёт `SmartEvent::List`.
    List,
    /// Открыть: треки вычисляются заново. Придёт `SmartEvent::Detail`.
    Open { uid: String },
    /// Создать (пустой `uid`) или заменить. Придут `Saved` и `List`.
    Save { playlist: SmartPlaylist },
    /// Удалить. Придут `Deleted` и `List`.
    Delete { uid: String },
}

#[derive(Clone, Debug)]
pub enum SmartEvent {
    List { rows: Vec<SmartRow> },
    /// Определение и треки на момент открытия.
    Detail { playlist: SmartPlaylist, tracks: Vec<LibraryTrackRow> },
    Saved { uid: String },
    Deleted { uid: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_serialize_as_tagged_json() {
        let pl = SmartPlaylist {
            uid: "ab".into(),
            name: "Рок".into(),
            rules: vec![
                SmartRule::Genre { contains: "rock".into() },
                SmartRule::MinRating(4),
                SmartRule::YearRange { from: Some(2000), to: None },
            ],
            match_all: true,
            sort: SmartSort::Plays,
            limit: Some(50),
        };
        let json = serde_json::to_string(&pl).unwrap();
        assert!(json.contains(r#"{"kind":"min_rating","value":4}"#), "{json}");
        let back: SmartPlaylist = serde_json::from_str(&json).unwrap();
        assert_eq!(back, pl);
    }

    #[test]
    fn missing_optional_fields_take_defaults() {
        let pl: SmartPlaylist = serde_json::from_str(r#"{"uid":"1","name":"x"}"#).unwrap();
        assert!(pl.rules.is_empty());
        assert!(pl.match_all);
        assert_eq!(pl.sort, SmartSort::Artist);
        assert_eq!(pl.limit, None);
    }

    #[test]
    fn sort_index_roundtrip() {
        for (i, s) in SmartSort::ALL.iter().enumerate() {
            assert_eq!(s.index(), i);
            assert_eq!(SmartSort::from_index(i), *s);
        }
    }
}
