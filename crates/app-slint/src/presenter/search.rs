//! Экран поиска: вкладки «Всё / Треки / Исполнители», исполнители из выдачи и строка «Ищем в: …».
//!
//! Сама выдача (`rebuild_search`, `merge_search`) остаётся в `presenter.rs`; здесь — то, что
//! добавляют вкладки: сбор исполнителей из строк всех провайдеров, плитки «Всё» и их обложки.

use std::rc::Rc;

use core_model::i18n::{tr, trf};
use core_model::*;
use slint::{Image, Model, ModelRc, SharedString, VecModel};

use super::{Presenter, provider_label, tracks_word};
use crate::artwork::Target;
use crate::{AppWindow, ArtistData};

/// Плиток исполнителей на вкладке «Всё».
pub(super) const TILE_COUNT: usize = 6;
/// Обложки исполнителей запрашиваем в бакете 128 px (аватары 40 и 72).
pub(super) const ARTIST_COVER_PX: u16 = 128;
/// Строк-исполнителей на вкладке «Исполнители» (остальное — длинный хвост из одного трека).
pub(super) const MAX_ARTIST_ROWS: usize = 120;

/// Исполнитель, собранный из строк выдачи.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct SearchArtist {
    pub name: String,
    pub tracks: usize,
    /// Подписи источников в порядке появления («Локально», «YouTube»…).
    pub sources: Vec<String>,
    pub cover: Option<CoverKey>,
}

impl SearchArtist {
    /// «3 трека · Локально, YouTube».
    pub fn summary(&self) -> String {
        format!("{} · {}", tracks_word(self.tracks), self.sources.join(", "))
    }
}

/// Состояние вкладок и ожидания источников.
pub(super) struct SearchUi {
    /// 0 «Всё», 1 «Треки», 2 «Исполнители», 3 «Альбомы».
    pub tab: i32,
    /// Запрос отправлен, и не все источники ответили.
    pub searching: bool,
    /// Источники, от которых ещё ждём ответ (по последнему батчу).
    pub pending: Vec<ProviderId>,
    /// Исполнители текущей выдачи (порядок: по числу треков, затем по имени).
    pub artists: Vec<SearchArtist>,
    /// Плитки вкладки «Всё» = `artists[..TILE_COUNT]`.
    pub tiles: Rc<VecModel<ArtistData>>,
}

impl SearchUi {
    pub fn new(ui: &AppWindow) -> Self {
        let state = Self {
            tab: 0,
            searching: false,
            pending: Vec::new(),
            artists: Vec::new(),
            tiles: Rc::new(VecModel::default()),
        };
        ui.set_search_artist_tiles(ModelRc::from(state.tiles.clone()));
        state
    }

    /// Строка «Ищем в: YouTube, Jamendo…»; пусто, когда ответили все.
    pub fn pending_text(&self) -> String {
        if !self.searching {
            return String::new();
        }
        if self.pending.is_empty() {
            return tr("Ищем…");
        }
        let names: Vec<String> = self.pending.iter().map(provider_label).collect();
        trf("Ищем в: {}…", &[&names.join(", ")])
    }
}

impl Presenter {
    /// Исполнители текущей выдачи: основной исполнитель каждой строки, без учёта регистра.
    pub(super) fn collect_search_artists(&self) -> Vec<SearchArtist> {
        let mut out: Vec<SearchArtist> = Vec::new();
        for (provider, rows) in &self.search_buckets {
            let label = provider_label(provider);
            for r in rows {
                let name = main_artist(&r.artist);
                if name.is_empty() {
                    continue;
                }
                let key = name.to_lowercase();
                let pos = out.iter().position(|a| a.name.to_lowercase() == key);
                let a = match pos {
                    Some(p) => &mut out[p],
                    None => {
                        out.push(SearchArtist { name, tracks: 0, sources: Vec::new(), cover: None });
                        out.last_mut().expect("только что добавлен")
                    }
                };
                a.tracks += 1;
                if !a.sources.contains(&label) {
                    a.sources.push(label.clone());
                }
                if a.cover.is_none() {
                    a.cover = r.cover_key.clone();
                }
            }
        }
        out.sort_by(|a, b| b.tracks.cmp(&a.tracks).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
        out
    }

    /// Плитки «Всё» обновляются из `search_ui.artists`; обложки берутся из стора.
    pub(super) fn refresh_search_tiles(&mut self) {
        self.artwork.forget_targets(|t| matches!(t, Target::SearchTile(_)));
        let data: Vec<ArtistData> = self
            .search_ui
            .artists
            .iter()
            .take(TILE_COUNT)
            .map(|a| ArtistData {
                name: a.name.clone().into(),
                summary: a.summary().into(),
                cover: Image::default(),
                has_cover: false,
            })
            .collect();
        let tiles = self.search_ui.tiles.clone();
        // Тот же состав — меняем строки на месте, чтобы плитки не мигали.
        if tiles.row_count() == data.len() {
            for (i, d) in data.into_iter().enumerate() {
                tiles.set_row_data(i, d);
            }
        } else {
            tiles.set_vec(data);
        }
        for i in 0..self.search_ui.artists.len().min(TILE_COUNT) {
            if let Some(key) = self.search_ui.artists[i].cover.clone()
                && let Some((img, _)) = self.request(&key, ARTIST_COVER_PX, Target::SearchTile(i))
            {
                self.set_target_image(Target::SearchTile(i), Some(img));
            }
        }
    }

    pub(super) fn search_tile_key(&self, i: usize) -> Option<CoverKey> {
        self.search_ui.artists.get(i)?.cover.clone()
    }

    pub(super) fn set_search_tile_image(&mut self, i: usize, img: Image, has: bool) {
        let tiles = &self.search_ui.tiles;
        if let Some(mut d) = tiles.row_data(i) {
            d.cover = img;
            d.has_cover = has;
            tiles.set_row_data(i, d);
        }
    }

    /// Вкладка выдачи: 0 «Всё», 1 «Треки», 2 «Исполнители», 3 «Альбомы».
    pub fn search_tab_changed(&mut self, tab: i32) {
        self.search_ui.tab = tab.clamp(0, 3);
        self.rebuild_search();
    }

    /// Имя исполнителя в библиотеке (с её написанием) или пустая строка, если такого нет.
    pub fn search_artist_library_name(&self, name: &str) -> SharedString {
        let key = name.trim().to_lowercase();
        let from_library = self.artists.iter().find(|a| a.name.to_lowercase() == key).map(|a| a.name.clone());
        from_library
            .or_else(|| {
                self.search_buckets
                    .iter()
                    .filter(|(p, _)| *p == ProviderId::LocalLibrary)
                    .flat_map(|(_, rows)| rows.iter())
                    .map(|r| main_artist(&r.artist))
                    .find(|a| a.to_lowercase() == key)
            })
            .unwrap_or_default()
            .into()
    }

    /// Исполнителя нет в библиотеке: подставляем его имя в поиск и показываем треки.
    pub fn search_artist_pick(&mut self, name: &str) {
        self.search_query = name.to_owned();
        self.search_ui.tab = 1;
        if let Some(ui) = self.ui() {
            ui.set_search_query(name.into());
            ui.set_search_tab(1);
        }
        self.start_search(None);
    }
}

/// Основной исполнитель: «A, B», «A feat. B», «A ft. B», «A featuring B», «A; B» → «A».
pub(super) fn main_artist(artist: &str) -> String {
    const SEPARATORS: [&str; 7] = [", ", "; ", " feat. ", " feat ", " ft. ", " ft ", " featuring "];
    let artist = artist.trim();
    let bytes = artist.as_bytes();
    let mut cut = artist.len();
    for (i, _) in artist.char_indices() {
        if SEPARATORS.iter().any(|s| {
            let end = i + s.len();
            end <= bytes.len() && artist.is_char_boundary(end) && bytes[i..end].eq_ignore_ascii_case(s.as_bytes())
        }) {
            cut = i;
            break;
        }
    }
    artist[..cut].trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_artist_splits_features() {
        assert_eq!(main_artist("Skrillex, Fred again.."), "Skrillex");
        assert_eq!(main_artist("Drake feat. Rihanna"), "Drake");
        assert_eq!(main_artist("Drake FEAT. Rihanna"), "Drake");
        assert_eq!(main_artist("Дора ft. Монеточка"), "Дора");
        assert_eq!(main_artist("Simon & Garfunkel"), "Simon & Garfunkel");
        assert_eq!(main_artist("  Кино  "), "Кино");
        assert_eq!(main_artist(""), "");
    }
}
