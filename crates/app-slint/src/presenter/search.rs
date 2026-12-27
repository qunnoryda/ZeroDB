//! Экран поиска: вкладки «Всё / Треки / Исполнители», исполнители из выдачи и строка «Ищем в: …».
//!
//! Сама выдача (`rebuild_search`, `merge_search`) остаётся в `presenter.rs`; здесь — то, что
//! добавляют вкладки: сбор исполнителей из строк всех провайдеров, плитки «Всё» и их обложки.

use std::collections::HashMap;
use std::rc::Rc;

use core_model::i18n::{tr, trf};
use core_model::*;
use slint::{Image, Model, ModelRc, SharedString, VecModel};

use super::{Presenter, TILE_COVER_PX, provider_label, tracks_word};
use crate::artwork::Target;
use crate::{AlbumData, AppWindow, ArtistData};

/// Плиток исполнителей на вкладке «Всё».
pub(super) const TILE_COUNT: usize = 6;
/// Плиток публичных плейлистов на вкладке «Всё».
pub(super) const PLAYLIST_TILES: usize = 6;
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
    /// Запрос, для которого спросили публичные плейлисты (Deezer).
    pub playlist_query: String,
    /// Публичные плейлисты текущей выдачи.
    pub playlists: Vec<OnlinePlaylist>,
    /// Плитки плейлистов вкладки «Всё» = `playlists[..PLAYLIST_TILES]`.
    pub playlist_tiles: Rc<VecModel<AlbumData>>,
}

impl SearchUi {
    pub fn new(ui: &AppWindow) -> Self {
        let state = Self {
            tab: 0,
            searching: false,
            pending: Vec::new(),
            artists: Vec::new(),
            tiles: Rc::new(VecModel::default()),
            playlist_query: String::new(),
            playlists: Vec::new(),
            playlist_tiles: Rc::new(VecModel::default()),
        };
        ui.set_search_artist_tiles(ModelRc::from(state.tiles.clone()));
        ui.set_search_playlist_tiles(ModelRc::from(state.playlist_tiles.clone()));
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
        let mut index: HashMap<String, usize> = HashMap::new();
        for (provider, rows) in &self.search_buckets {
            let label = provider_label(provider);
            for r in rows {
                let name = main_artist(&r.artist);
                if name.is_empty() {
                    continue;
                }
                let key = name.to_lowercase();
                let a = match index.get(&key).copied() {
                    Some(p) => &mut out[p],
                    None => {
                        index.insert(key, out.len());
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
        out.sort_by_cached_key(|a| (std::cmp::Reverse(a.tracks), a.name.to_lowercase()));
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

    /// Вкладка выдачи: 0 «Всё», 1 «Треки», 2 «Исполнители», 3 «Альбомы», 4 «Плейлисты».
    pub fn search_tab_changed(&mut self, tab: i32) {
        self.search_ui.tab = tab.clamp(0, 4);
        self.rebuild_search();
    }

    /// Новый запрос поиска: спросить публичные плейлисты у всех сервисов (когда сеть разрешена);
    /// чип источника только отбирает, какие из них показать (`visible_playlists`).
    pub(super) fn request_search_playlists(&mut self) {
        let query = self.search_query.trim().to_owned();
        if query == self.search_ui.playlist_query {
            return;
        }
        self.search_ui.playlist_query = query.clone();
        self.search_ui.playlists.clear();
        let online = self.ui().is_some_and(|ui| ui.get_online_metadata());
        if online && !query.is_empty() {
            self.core.send(UiCommand::Online(OnlineCommand::SearchPlaylists { query }));
        }
    }

    /// Ответ одного сервиса: дописываем к выдаче (без повторов по ссылке), если он относится к текущему запросу.
    pub(super) fn on_search_playlists(&mut self, query: String, playlists: Vec<OnlinePlaylist>) {
        if query != self.search_ui.playlist_query || playlists.is_empty() {
            return;
        }
        for p in playlists {
            if !self.search_ui.playlists.iter().any(|o| o.url == p.url) {
                self.search_ui.playlists.push(p);
            }
        }
        self.rebuild_search();
    }

    /// Плейлисты, которые показывает выбранный чип: «Все» — все, чип сервиса — только его.
    pub(super) fn visible_playlists(&self) -> Vec<&OnlinePlaylist> {
        let service = match self.search_filter {
            0 => None,
            f => match self.adapters.provider_for_filter(f) {
                Some(ProviderId::ExternalAdapter { adapter_id }) => Some(adapter_id),
                _ => return Vec::new(),
            },
        };
        self.search_ui
            .playlists
            .iter()
            .filter(|p| service.as_ref().is_none_or(|s| *s == format!("{}/{}", p.adapter_id, p.service)))
            .collect()
    }

    /// Название сервиса плейлиста для строки вкладки «Плейлисты».
    pub(super) fn playlist_source(p: &OnlinePlaylist) -> String {
        match p.service.as_str() {
            "deezer" => "Deezer".to_owned(),
            "youtube" => "YouTube".to_owned(),
            "soundcloud" => "SoundCloud".to_owned(),
            other => other.to_owned(),
        }
    }

    /// Подпись плитки: «Автор · 40 треков» (без автора — только число треков).
    pub(super) fn playlist_subtitle(p: &OnlinePlaylist) -> String {
        match (p.owner.trim(), p.track_count) {
            ("", None) => String::new(),
            ("", Some(n)) => tracks_word(n as usize),
            (owner, None) => owner.to_owned(),
            (owner, Some(n)) => format!("{owner} · {}", tracks_word(n as usize)),
        }
    }

    /// Плитки плейлистов из `search_ui.playlists`; обложки — из стора.
    pub(super) fn refresh_playlist_tiles(&mut self) {
        self.artwork.forget_targets(|t| matches!(t, Target::SearchPlaylistTile(_)));
        let visible = self.visible_playlists();
        let keys: Vec<Option<CoverKey>> = visible.iter().take(PLAYLIST_TILES).map(|p| p.cover_key.clone()).collect();
        let data: Vec<AlbumData> = visible
            .into_iter()
            .take(PLAYLIST_TILES)
            .map(|p| AlbumData { title: p.title.clone().into(), artist: Self::playlist_subtitle(p).into(), ..Default::default() })
            .collect();
        let tiles = self.search_ui.playlist_tiles.clone();
        let same = tiles.row_count() == data.len()
            && data.iter().enumerate().all(|(i, d)| tiles.row_data(i).is_some_and(|o| o.title == d.title && o.artist == d.artist));
        if !same {
            tiles.set_vec(data);
        }
        for (i, key) in keys.into_iter().enumerate() {
            if let Some(key) = key
                && let Some((img, _)) = self.request(&key, TILE_COVER_PX, Target::SearchPlaylistTile(i))
            {
                self.set_target_image(Target::SearchPlaylistTile(i), Some(img));
            }
        }
    }

    pub(super) fn playlist_tile_key(&self, i: usize) -> Option<CoverKey> {
        self.visible_playlists().get(i)?.cover_key.clone()
    }

    pub(super) fn set_playlist_tile_image(&mut self, i: usize, img: Image, has: bool) {
        let tiles = &self.search_ui.playlist_tiles;
        if let Some(mut d) = tiles.row_data(i) {
            d.cover = img;
            d.has_cover = has;
            tiles.set_row_data(i, d);
        }
    }

    /// Клик по плитке или строке плейлиста (индекс в `visible_playlists`): импорт по ссылке через
    /// сервис его адаптера. По окончании импорт откроет плейлист сам (см. `svc_import_state`).
    pub fn open_search_playlist(&mut self, index: usize) {
        let Some(p) = self.visible_playlists().get(index).map(|p| (*p).clone()) else { return };
        self.core.send(UiCommand::Adapters(AdapterCommand::ImportPlaylist {
            adapter_id: p.adapter_id,
            service: p.service,
            id_or_url: p.url,
            title: p.title,
        }));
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
        self.start_search();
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
