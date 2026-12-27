//! Альбомы в поиске (фонотека + каталог Deezer) и сохранённые («лайкнутые») релизы.
//!
//! Сетевые альбомы приходят `OnlineEvent::Albums` на запрос `OnlineCommand::SearchAlbums`; сохранённые —
//! `OnlineEvent::SavedReleases` при старте и после каждого изменения. Релиз открывается на экране
//! «Альбом» в онлайн-режиме (см. `artist_online.rs`), там же сердечко «Сохранить».

use std::collections::HashSet;
use std::rc::Rc;

use core_model::i18n::trf;
use core_model::*;
use slint::{Image, Model, ModelRc, VecModel};

use super::{Presenter, TILE_COVER_PX, tracks_word};
use crate::artwork::Target;
use crate::{AlbumData, AppWindow};

/// Плиток альбомов на вкладке «Всё».
pub(super) const ALBUM_TILES: usize = 6;
/// Альбомов фонотеки в выдаче.
const LOCAL_LIMIT: usize = 12;

/// Альбом выдачи поиска.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum AlbumHit {
    /// Индекс в `Presenter::albums`.
    Local(usize),
    Online(OnlineAlbum),
}

pub(super) struct AlbumsState {
    /// Запрос, для которого спросили каталог.
    query: String,
    online: Vec<OnlineAlbum>,
    /// Выдача: сначала фонотека, потом каталог (без повторов).
    pub hits: Vec<AlbumHit>,
    tiles: Rc<VecModel<AlbumData>>,
    saved: Vec<OnlineAlbum>,
    saved_model: Rc<VecModel<AlbumData>>,
    /// Онлайн-релиз, открытый на экране «Альбом» (для сердечка).
    pub current: Option<OnlineAlbum>,
}

impl AlbumsState {
    pub(super) fn new(ui: &AppWindow) -> Self {
        let s = Self {
            query: String::new(),
            online: Vec::new(),
            hits: Vec::new(),
            tiles: Rc::new(VecModel::default()),
            saved: Vec::new(),
            saved_model: Rc::new(VecModel::default()),
            current: None,
        };
        ui.set_search_album_tiles(ModelRc::from(s.tiles.clone()));
        ui.set_saved_albums(ModelRc::from(s.saved_model.clone()));
        s
    }
}

fn norm(s: &str) -> String {
    s.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ")
}

/// «2001 · Альбом» или «Альбом».
pub(super) fn release_line(r: &OnlineRelease) -> String {
    match r.year() {
        "" => r.kind.label().to_owned(),
        y => trf("{} · {}", &[&y, &r.kind.label()]),
    }
}

fn online_tile(a: &OnlineAlbum) -> AlbumData {
    AlbumData {
        title: a.release.title.clone().into(),
        artist: a.artist.clone().into(),
        track_count: 0,
        year: a.release.year().into(),
        cover: Image::default(),
        has_cover: false,
    }
}

impl Presenter {
    /// Новый запрос поиска: спросить каталог (только для «Все» и когда сеть разрешена).
    pub(super) fn request_search_albums(&mut self) {
        let query = self.search_query.trim().to_owned();
        if query == self.albums_online.query {
            return;
        }
        self.albums_online.query = query.clone();
        self.albums_online.online.clear();
        let online = self.ui().is_some_and(|ui| ui.get_online_metadata());
        if online && self.search_filter == 0 && !query.is_empty() {
            self.core.send(UiCommand::Online(OnlineCommand::SearchAlbums { query }));
        }
    }

    /// Запрос поменялся или сменился фильтр — сетевые альбомы надо спросить заново.
    pub(super) fn reset_search_albums(&mut self) {
        self.albums_online.query.clear();
        self.albums_online.online.clear();
    }

    /// Пересчитать выдачу альбомов (вызывается из `rebuild_search`).
    pub(super) fn collect_album_hits(&mut self) {
        let q = norm(&self.search_query);
        let mut hits: Vec<AlbumHit> = Vec::new();
        if q.chars().count() >= 2 && (self.search_filter == 0 || self.search_filter == 1) {
            let mut local: Vec<(bool, usize)> = self
                .albums
                .iter()
                .enumerate()
                .filter(|(_, a)| !a.title.is_empty())
                .filter_map(|(i, a)| {
                    let t = norm(&a.title);
                    if t.contains(&q) {
                        Some((t.starts_with(&q), i))
                    } else if norm(&a.artist).contains(&q) {
                        Some((false, i))
                    } else {
                        None
                    }
                })
                .collect();
            // Сначала названия, начинающиеся с запроса.
            local.sort_by_key(|(starts, _)| !*starts);
            hits.extend(local.into_iter().take(LOCAL_LIMIT).map(|(_, i)| AlbumHit::Local(i)));
        }
        if self.search_filter == 0 && !self.albums_online.online.is_empty() {
            let local_keys: HashSet<(String, String)> = hits
                .iter()
                .filter_map(|h| match h {
                    AlbumHit::Local(i) => self.albums.get(*i).map(|l| (norm(&l.title), norm(&l.artist))),
                    AlbumHit::Online(_) => None,
                })
                .collect();
            for a in &self.albums_online.online {
                let key = (norm(&a.release.title), norm(&a.artist));
                if !local_keys.contains(&key) {
                    hits.push(AlbumHit::Online(a.clone()));
                }
            }
        }
        self.albums_online.hits = hits;
    }

    /// Плитка/строка выдачи: название, исполнитель, вторая строка и ключ обложки.
    pub(super) fn album_hit_view(&self, h: &AlbumHit) -> (String, String, String, Option<CoverKey>) {
        match h {
            AlbumHit::Local(i) => match self.albums.get(*i) {
                Some(a) => (a.title.clone(), a.artist.clone(), trf("{} · В фонотеке", &[&tracks_word(a.tracks.len())]), a.cover_key.clone()),
                None => Default::default(),
            },
            AlbumHit::Online(a) => {
                (a.release.title.clone(), a.artist.clone(), format!("{} · Deezer", release_line(&a.release)), a.release.cover_key.clone())
            }
        }
    }

    /// Плитки «Всё» из `hits`; обложки — из стора.
    pub(super) fn refresh_album_tiles(&mut self) {
        self.artwork.forget_targets(|t| matches!(t, Target::SearchAlbumTile(_)));
        let data: Vec<AlbumData> = self
            .albums_online
            .hits
            .iter()
            .take(ALBUM_TILES)
            .map(|h| {
                let (title, artist, _, _) = self.album_hit_view(h);
                AlbumData { title: title.into(), artist: artist.into(), ..Default::default() }
            })
            .collect();
        let tiles = self.albums_online.tiles.clone();
        let same = tiles.row_count() == data.len()
            && data.iter().enumerate().all(|(i, d)| tiles.row_data(i).is_some_and(|o| o.title == d.title && o.artist == d.artist));
        if !same {
            tiles.set_vec(data);
        }
        for i in 0..self.albums_online.hits.len().min(ALBUM_TILES) {
            if let Some(key) = self.album_tile_key(i)
                && let Some((img, _)) = self.request(&key, TILE_COVER_PX, Target::SearchAlbumTile(i))
            {
                self.set_target_image(Target::SearchAlbumTile(i), Some(img));
            }
        }
    }

    pub(super) fn album_tile_key(&self, i: usize) -> Option<CoverKey> {
        self.album_hit_view(self.albums_online.hits.get(i)?).3
    }

    pub(super) fn set_album_tile_image(&mut self, i: usize, img: Image, has: bool) {
        let m = &self.albums_online.tiles;
        if let Some(mut d) = m.row_data(i) {
            d.cover = img;
            d.has_cover = has;
            m.set_row_data(i, d);
        }
    }

    /// Клик по альбому выдачи (плитка или строка вкладки «Альбомы»).
    pub fn open_search_album(&mut self, index: usize) {
        match self.albums_online.hits.get(index).cloned() {
            Some(AlbumHit::Local(i)) => self.open_album(i),
            Some(AlbumHit::Online(a)) => self.open_release(a.release, a.artist),
            None => {}
        }
    }

    pub(super) fn on_search_albums(&mut self, query: String, albums: Vec<OnlineAlbum>) {
        if query != self.albums_online.query {
            return;
        }
        self.albums_online.online = albums;
        self.rebuild_search();
    }

    // ================================================================= сохранённые релизы

    pub(super) fn on_saved_releases(&mut self, ui: &AppWindow, list: Vec<OnlineAlbum>) {
        self.artwork.forget_targets(|t| matches!(t, Target::SavedAlbum(_)));
        self.albums_online.saved_model.set_vec(list.iter().map(online_tile).collect::<Vec<_>>());
        self.albums_online.saved = list;
        self.sync_album_saved(ui);
    }

    /// Сердечко экрана «Альбом» по открытому онлайн-релизу.
    pub(super) fn sync_album_saved(&self, ui: &AppWindow) {
        let cur = self.albums_online.current.as_ref();
        ui.set_album_online(cur.is_some());
        ui.set_album_saved(cur.is_some_and(|c| self.albums_online.saved.iter().any(|s| s.release.id == c.release.id)));
    }

    /// Сердечко на экране «Альбом»: сохранить онлайн-релиз или убрать из сохранённых.
    pub fn toggle_album_saved(&mut self) {
        let Some(ui) = self.ui() else { return };
        let Some(cur) = self.albums_online.current.clone() else { return };
        let saved = self.albums_online.saved.iter().any(|s| s.release.id == cur.release.id);
        // Сразу показываем новое состояние: ядро ответит списком через мгновение.
        ui.set_album_saved(!saved);
        let cmd = if saved {
            OnlineCommand::ForgetRelease { release_id: cur.release.id }
        } else {
            OnlineCommand::SaveRelease(cur)
        };
        self.core.send(UiCommand::Online(cmd));
    }

    /// Плитка сохранённого релиза в «Избранном».
    pub fn open_saved_album(&mut self, index: usize) {
        if let Some(a) = self.albums_online.saved.get(index).cloned() {
            self.open_release(a.release, a.artist);
        }
    }

    pub fn request_saved_album_cover(&mut self, index: usize) {
        let has = self.albums_online.saved_model.row_data(index).map(|d| d.has_cover);
        if Self::row_has_cover(has) {
            return;
        }
        if let Some(key) = self.saved_album_key(index)
            && let Some((img, _)) = self.request(&key, TILE_COVER_PX, Target::SavedAlbum(index))
        {
            self.set_target_image(Target::SavedAlbum(index), Some(img));
        }
    }

    pub(super) fn saved_album_key(&self, i: usize) -> Option<CoverKey> {
        self.albums_online.saved.get(i)?.release.cover_key.clone()
    }

    pub(super) fn set_saved_album_image(&mut self, i: usize, img: Image, has: bool) {
        let m = &self.albums_online.saved_model;
        if let Some(mut d) = m.row_data(i) {
            d.cover = img;
            d.has_cover = has;
            m.set_row_data(i, d);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_line_has_year_and_kind() {
        let r = OnlineRelease { id: 1, title: "X".into(), kind: ReleaseKind::Album, release_date: "2001-03-07".into(), cover_key: None };
        assert_eq!(release_line(&r), "2001 · Альбом");
        let r = OnlineRelease { release_date: String::new(), ..r };
        assert_eq!(release_line(&r), "Альбом");
    }
}
