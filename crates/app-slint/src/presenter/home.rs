//! Экран «Главная»: недавние плейлисты, исполнители, лайкнутые и недавние песни.
//!
//! Новых данных от ядра нет: всё собирается из избранного, истории, исполнителей и списка
//! плейлистов, которые презентер и так получает. Модели «Главной» — отдельные, со своими
//! целями обложек (`Target::Home*`), чтобы не мешать экранам «Избранное»/«История».

use std::collections::HashSet;
use std::rc::Rc;

use core_model::*;
use slint::{Image, Model, ModelRc, VecModel};

use super::{Presenter, TILE_COVER_PX, artist_counts};
use crate::artwork::Target;
use crate::{AppWindow, ArtistData, PlaylistTileData, TrackRowData};

/// Плиток песен в свёрнутом разделе.
const COLLAPSED_SONGS: usize = 5;
/// Строк в раскрытом разделе сразу и шаг «Показать ещё».
const EXPANDED_PAGE: usize = 100;
/// Исполнителей в ряду.
const HOME_ARTISTS: usize = 20;

/// Состояние «Главной». Раскрытие разделов живёт в пределах сеанса.
pub(super) struct HomeState {
    liked_open: bool,
    recent_open: bool,
    liked_limit: usize,
    recent_limit: usize,
    /// Плейлисты в плитках (порядок модели).
    playlist_ids: Vec<PlaylistId>,
    playlist_covers: Vec<Option<CoverKey>>,
    playlists: Rc<VecModel<PlaylistTileData>>,
    /// Имена и обложки исполнителей ряда.
    artist_names: Vec<String>,
    artist_covers: Vec<Option<CoverKey>>,
    artists: Rc<VecModel<ArtistData>>,
    /// Показанные лайкнутые = `favorites[..n]` (индексы совпадают с избранным).
    liked: Rc<VecModel<TrackRowData>>,
    /// Показанные недавние: индексы в `history` (свёрнуто — без повторов, раскрыто — как есть).
    recent_index: Vec<usize>,
    recent: Rc<VecModel<TrackRowData>>,
}

impl HomeState {
    pub(super) fn new(ui: &AppWindow) -> Self {
        let state = Self {
            liked_open: false,
            recent_open: false,
            liked_limit: EXPANDED_PAGE,
            recent_limit: EXPANDED_PAGE,
            playlist_ids: Vec::new(),
            playlist_covers: Vec::new(),
            playlists: Rc::new(VecModel::default()),
            artist_names: Vec::new(),
            artist_covers: Vec::new(),
            artists: Rc::new(VecModel::default()),
            liked: Rc::new(VecModel::default()),
            recent_index: Vec::new(),
            recent: Rc::new(VecModel::default()),
        };
        ui.set_home_playlists(ModelRc::from(state.playlists.clone()));
        ui.set_home_artists(ModelRc::from(state.artists.clone()));
        ui.set_home_liked(ModelRc::from(state.liked.clone()));
        ui.set_home_recent(ModelRc::from(state.recent.clone()));
        state
    }

    /// Модели песен «Главной» — для общих обновлений флагов «играет» и «в избранном».
    pub(super) fn song_models(&self) -> [&Rc<VecModel<TrackRowData>>; 2] {
        [&self.liked, &self.recent]
    }
}

impl Presenter {
    // ================================================================= сборка разделов

    /// «Недавние плейлисты»: те же плейлисты, что в блоке «Недавние» сайдбара, до 5.
    pub(super) fn set_home_playlists(&mut self, rows: Vec<(PlaylistId, String, String, Option<CoverKey>)>) {
        let same = self.home.playlist_ids.len() == rows.len()
            && rows.iter().enumerate().all(|(i, (id, name, meta, cover))| {
                self.home.playlist_ids[i] == *id
                    && self.home.playlist_covers[i] == *cover
                    && self.home.playlists.row_data(i).is_some_and(|d| d.name == name.as_str() && d.meta == meta.as_str())
            });
        if same {
            return;
        }
        self.artwork.forget_targets(|t| matches!(t, Target::HomePlaylist(_)));
        let data = rows
            .iter()
            .map(|(id, name, meta, _)| PlaylistTileData {
                id: id.0 as i32,
                name: name.clone().into(),
                meta: meta.clone().into(),
                ..Default::default()
            })
            .collect::<Vec<_>>();
        self.home.playlist_ids = rows.iter().map(|r| r.0).collect();
        self.home.playlist_covers = rows.into_iter().map(|r| r.3).collect();
        self.home.playlists.set_vec(data);
    }

    /// «Исполнители»: сначала по недавним прослушиваниям, затем по числу треков, до 20.
    pub(super) fn rebuild_home_artists(&mut self) {
        let mut order: Vec<usize> = Vec::new();
        let mut seen: HashSet<usize> = HashSet::new();
        for h in &self.history {
            let name = h.track.artist.trim();
            if name.is_empty() {
                continue;
            }
            if let Some(i) = self.artists.iter().position(|a| a.name.eq_ignore_ascii_case(name) || a.name == name)
                && seen.insert(i)
            {
                order.push(i);
            }
            if order.len() == HOME_ARTISTS {
                break;
            }
        }
        let mut rest: Vec<usize> = (0..self.artists.len()).filter(|i| !seen.contains(i)).collect();
        rest.sort_by(|a, b| self.artists[*b].track_count.cmp(&self.artists[*a].track_count));
        order.extend(rest.into_iter().take(HOME_ARTISTS.saturating_sub(order.len())));

        let names: Vec<String> = order.iter().map(|i| self.artists[*i].name.clone()).collect();
        let covers: Vec<Option<CoverKey>> = order.iter().map(|i| self.artists[*i].cover_key.clone()).collect();
        if names == self.home.artist_names && covers == self.home.artist_covers {
            return;
        }
        self.artwork.forget_targets(|t| matches!(t, Target::HomeArtist(_)));
        let data: Vec<ArtistData> = order
            .iter()
            .map(|i| {
                let a = &self.artists[*i];
                ArtistData {
                    name: a.name.clone().into(),
                    summary: artist_counts(a.album_count as usize, a.track_count as usize).into(),
                    cover: Image::default(),
                    has_cover: false,
                }
            })
            .collect();
        self.home.artist_names = names;
        self.home.artist_covers = covers;
        self.home.artists.set_vec(data);
    }

    /// «Лайкнутые песни»: последние 5 или (раскрыто) первые `liked_limit` из избранного.
    pub(super) fn rebuild_home_liked(&mut self) {
        let n = if self.home.liked_open { self.home.liked_limit } else { COLLAPSED_SONGS };
        self.artwork.forget_targets(|t| matches!(t, Target::HomeLiked(_)));
        let data: Vec<TrackRowData> = self.favorites.iter().take(n).map(|t| self.track_row(t)).collect();
        self.home.liked.set_vec(data);
        if let Some(ui) = self.ui() {
            ui.set_home_liked_total(self.favorites.len() as i32);
            ui.set_home_liked_open(self.home.liked_open);
        }
    }

    /// «Недавние песни»: свёрнуто — 5 разных песен, раскрыто — история как есть (`recent_limit`).
    pub(super) fn rebuild_home_recent(&mut self) {
        let index: Vec<usize> = if self.home.recent_open {
            (0..self.history.len().min(self.home.recent_limit)).collect()
        } else {
            let mut seen = HashSet::new();
            self.history
                .iter()
                .enumerate()
                .filter(|(_, h)| seen.insert(h.track.recording_id))
                .map(|(i, _)| i)
                .take(COLLAPSED_SONGS)
                .collect()
        };
        self.artwork.forget_targets(|t| matches!(t, Target::HomeRecent(_)));
        let data: Vec<TrackRowData> = index.iter().map(|i| self.track_row(&self.history[*i].track)).collect();
        self.home.recent_index = index;
        self.home.recent.set_vec(data);
        self.refresh_home_recent_playing();
        if let Some(ui) = self.ui() {
            ui.set_home_recent_total(self.history.len() as i32);
            ui.set_home_recent_open(self.home.recent_open);
        }
    }

    /// «Играет» в недавних — только у самой свежей записи текущей песни (как на экране «История»).
    pub(super) fn refresh_home_recent_playing(&self) {
        let active = self.active_recording.map(|r| r.0 as i32);
        let m = &self.home.recent;
        let first = (0..m.row_count()).find(|i| m.row_data(*i).is_some_and(|d| Some(d.recording_id) == active));
        for i in 0..m.row_count() {
            let mut d = m.row_data(i).unwrap();
            let playing = Some(i) == first;
            if d.playing != playing {
                d.playing = playing;
                m.set_row_data(i, d);
            }
        }
    }

    // ================================================================= действия

    pub fn home_toggle_liked(&mut self) {
        self.home.liked_open = !self.home.liked_open;
        self.home.liked_limit = EXPANDED_PAGE;
        self.rebuild_home_liked();
    }

    pub fn home_toggle_recent(&mut self) {
        self.home.recent_open = !self.home.recent_open;
        self.home.recent_limit = EXPANDED_PAGE;
        self.rebuild_home_recent();
    }

    pub fn home_more_liked(&mut self) {
        self.home.liked_limit += EXPANDED_PAGE;
        self.rebuild_home_liked();
    }

    pub fn home_more_recent(&mut self) {
        self.home.recent_limit += EXPANDED_PAGE;
        self.rebuild_home_recent();
    }

    /// Лайкнутая песня: очередь — избранное с этой песни (индексы совпадают с избранным).
    pub fn home_play_liked(&self, index: usize) {
        self.play_favorite(index);
    }

    /// Недавняя песня: играет только она (как строка «Истории»).
    pub fn home_play_recent(&self, index: usize) {
        if let Some(&h) = self.home.recent_index.get(index) {
            self.play_history_entry(h);
        }
    }

    /// «Играть» на плитке плейлиста: с начала, очередь — плейлист.
    pub fn home_play_playlist(&self, id: i32) {
        self.core.send(UiCommand::Playlist(PlaylistCommand::Play {
            playlist_id: PlaylistId(i64::from(id)),
            start_item: None,
            shuffle: false,
        }));
    }

    // ================================================================= обложки

    /// kind: 0 — плейлист, 1 — исполнитель, 2 — лайкнутая, 3 — недавняя.
    pub fn request_home_cover(&mut self, kind: i32, index: usize) {
        let (target, model_has) = match kind {
            0 => (Target::HomePlaylist(index), self.home.playlists.row_data(index).map(|d| d.has_cover)),
            1 => (Target::HomeArtist(index), self.home.artists.row_data(index).map(|d| d.has_cover)),
            2 => (Target::HomeLiked(index), self.home.liked.row_data(index).map(|d| d.has_cover)),
            _ => (Target::HomeRecent(index), self.home.recent.row_data(index).map(|d| d.has_cover)),
        };
        if Self::row_has_cover(model_has) {
            return;
        }
        if let Some(key) = self.home_target_key(target)
            && let Some((img, _)) = self.request(&key, TILE_COVER_PX, target)
        {
            self.set_home_image(target, img, true);
        }
    }

    pub(super) fn home_target_key(&self, t: Target) -> Option<CoverKey> {
        match t {
            Target::HomePlaylist(i) => self.home.playlist_covers.get(i)?.clone(),
            Target::HomeArtist(i) => self.home.artist_covers.get(i)?.clone(),
            Target::HomeLiked(i) => self.favorites.get(i)?.cover_key.clone(),
            Target::HomeRecent(i) => {
                let h = *self.home.recent_index.get(i)?;
                self.history.get(h)?.track.cover_key.clone()
            }
            _ => None,
        }
    }

    pub(super) fn set_home_image(&mut self, t: Target, img: Image, has: bool) {
        match t {
            Target::HomePlaylist(i) => {
                if let Some(mut d) = self.home.playlists.row_data(i) {
                    d.cover = img;
                    d.has_cover = has;
                    self.home.playlists.set_row_data(i, d);
                }
            }
            Target::HomeArtist(i) => {
                if let Some(mut d) = self.home.artists.row_data(i) {
                    d.cover = img;
                    d.has_cover = has;
                    self.home.artists.set_row_data(i, d);
                }
            }
            Target::HomeLiked(i) | Target::HomeRecent(i) => {
                let m = if matches!(t, Target::HomeLiked(_)) { &self.home.liked } else { &self.home.recent };
                if let Some(mut d) = m.row_data(i) {
                    d.cover = img;
                    d.has_cover = has;
                    m.set_row_data(i, d);
                }
            }
            _ => {}
        }
    }
}
