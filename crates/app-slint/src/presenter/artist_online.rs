//! Страница исполнителя: данные из сети (Deezer) — фото, популярные треки, последние релизы, альбомы.
//! Релиз открывается на экране «Альбом» в онлайн-режиме (`album_online`).
//!
//! Треки приходят строками поиска с временными id: играем их как обычные записи (`play_from`), ядро
//! само сохранит их в фонотеку. После `RecordingPromoted` id меняются — см. [`Presenter::online_promoted`].

use std::rc::Rc;

use core_model::i18n::{tr, trf, trn};
use core_model::*;
use slint::{Image, Model, ModelRc, SharedString, VecModel};

use super::{Presenter, ROW_COVER_PX, TILE_COVER_PX, artist_counts, format_duration, set_album_header};
use crate::artwork::Target;
use crate::{AlbumData, AppWindow, TrackRowData};

/// Плиток в разделе «Последние релизы».
const LATEST: usize = 6;

/// Состояние онлайн-раздела страницы исполнителя (одна страница за раз).
pub(super) struct OnlineArtistState {
    /// Имя, для которого запрошены данные (страница исполнителя).
    query: String,
    data: Option<ArtistOnline>,
    /// Индексы в `data.releases` для разделов «Последние релизы» и «Альбомы».
    latest: Vec<usize>,
    albums: Vec<usize>,
    top_model: Rc<VecModel<TrackRowData>>,
    latest_model: Rc<VecModel<AlbumData>>,
    albums_model: Rc<VecModel<AlbumData>>,
    /// Открытый на экране «Альбом» релиз: его треки (временные id меняются после сохранения).
    pub(super) release_tracks: Option<Vec<SearchRecordingRow>>,
    /// Релиз, треклист которого ждём (клик по плитке).
    pending_release: Option<u64>,
    /// Счётчики исполнителя в фонотеке (альбомы, треки) — для шапки вместе с онлайн-счётчиками.
    local_counts: (usize, usize),
}

impl OnlineArtistState {
    pub(super) fn new(ui: &AppWindow) -> Self {
        let s = Self {
            query: String::new(),
            data: None,
            latest: Vec::new(),
            albums: Vec::new(),
            top_model: Rc::new(VecModel::default()),
            latest_model: Rc::new(VecModel::default()),
            albums_model: Rc::new(VecModel::default()),
            release_tracks: None,
            pending_release: None,
            local_counts: (0, 0),
        };
        ui.set_artist_top(ModelRc::from(s.top_model.clone()));
        ui.set_artist_latest(ModelRc::from(s.latest_model.clone()));
        ui.set_artist_lp(ModelRc::from(s.albums_model.clone()));
        s
    }

    /// Модель популярных треков — для общих обновлений флагов «играет» и «в избранном».
    pub(super) fn top_model(&self) -> &Rc<VecModel<TrackRowData>> {
        &self.top_model
    }
}

pub(super) fn fans_text(n: u64) -> String {
    let (v, unit) = match n {
        0..=999 => return trf("{} слушателей на Deezer", &[&n]),
        1_000..=999_999 => (n as f64 / 1_000.0, tr("тыс.")),
        _ => (n as f64 / 1_000_000.0, tr("млн")),
    };
    let s = if v < 10.0 { format!("{v:.1}") } else { format!("{v:.0}") };
    trf("{} {} слушателей на Deezer", &[&s.replace('.', ","), &unit])
}

/// Строка под шапкой: слушатели и размер каталога Deezer — «1,2 тыс. слушателей на Deezer · в каталоге: 40 релизов, 90 треков».
fn online_info_text(a: &ArtistOnline) -> String {
    let mut catalog = trn(a.releases.len() as i64, "{n} релиз", "{n} релиза", "{n} релизов");
    if let Some(t) = a.track_count {
        catalog = format!("{catalog}, {}", trn(i64::from(t), "{n} трек", "{n} трека", "{n} треков"));
    }
    let catalog = trf("в каталоге: {}", &[&catalog]);
    match a.fans {
        Some(n) => format!("{} · {catalog}", fans_text(n)),
        None => catalog,
    }
}

fn release_subtitle(r: &OnlineRelease) -> String {
    match r.year() {
        "" => r.kind.label().to_owned(),
        y => trf("{} · {}", &[&y, &r.kind.label()]),
    }
}

fn release_tile(r: &OnlineRelease) -> AlbumData {
    AlbumData {
        title: r.title.clone().into(),
        artist: release_subtitle(r).into(),
        track_count: 0,
        year: r.year().into(),
        cover: Image::default(),
        has_cover: false,
    }
}

impl Presenter {
    /// Строка трека из строки поиска (популярные треки, треклист релиза).
    pub(super) fn online_track_row(&self, r: &SearchRecordingRow) -> TrackRowData {
        TrackRowData {
            recording_id: r.recording_id.0 as i32,
            title: r.title.clone().into(),
            artist: r.artist.clone().into(),
            album: r.album.clone().into(),
            duration: format_duration(r.duration_ms.map(u64::from)).into(),
            cover: Image::default(),
            has_cover: false,
            favorite: r.is_favorite || self.favorites.iter().any(|f| f.recording_id == r.recording_id),
            playing: Some(r.recording_id) == self.active_recording,
            source: "Deezer".into(),
            offline: false,
            rating: 0,
        }
    }

    /// Фото исполнителя из сети (для шапки страницы, если своей обложки нет).
    pub(super) fn online_artist_picture(&self) -> Option<CoverKey> {
        self.online_artist.data.as_ref().filter(|d| Some(&d.query) == self.artist_name.as_ref())?.picture_key.clone()
    }

    /// Шапка страницы исполнителя: счётчики фонотеки. Каталог Deezer — отдельной строкой под шапкой
    /// (`online_info_text`), чтобы «90 треков» каталога не путались с одним скачанным.
    pub(super) fn set_artist_header_counts(&mut self, ui: &AppWindow, albums: usize, tracks: usize) {
        self.online_artist.local_counts = (albums, tracks);
        self.refresh_artist_header_counts(ui);
    }

    pub(super) fn refresh_artist_header_counts(&self, ui: &AppWindow) {
        let (albums, tracks) = self.online_artist.local_counts;
        ui.set_artist_meta(artist_counts(albums, tracks).into());
        if let Some(d) = self.online_artist.data.as_ref().filter(|d| Some(&d.query) == self.artist_name.as_ref()) {
            ui.set_artist_online_text(online_info_text(d).into());
        }
    }

    /// Открыта страница исполнителя: сбросить старые данные и спросить ядро.
    pub(super) fn request_artist_online(&mut self, ui: &AppWindow, name: &str) {
        self.artwork.forget_targets(|t| matches!(t, Target::OnlineTop(_) | Target::OnlineLatest(_) | Target::OnlineAlbum(_)));
        let st = &mut self.online_artist;
        st.query = name.to_owned();
        st.data = None;
        st.latest.clear();
        st.albums.clear();
        st.top_model.set_vec(Vec::new());
        st.latest_model.set_vec(Vec::new());
        st.albums_model.set_vec(Vec::new());
        ui.set_artist_online_text(SharedString::new());
        ui.set_artist_online_playable(false);
        // Заглушку «Неизвестный исполнитель» в сети не ищем: найдётся чужой артист с таким именем.
        if !ui.get_online_metadata() || name.trim().is_empty() || name == "Неизвестный исполнитель" {
            ui.set_artist_online_state(0);
            return;
        }
        ui.set_artist_online_state(1);
        self.core.send(UiCommand::Online(OnlineCommand::Artist { name: name.to_owned() }));
    }

    pub(super) fn on_online_event(&mut self, ui: &AppWindow, e: OnlineEvent) {
        match e {
            OnlineEvent::Artist(a) => {
                // исполнитель текущего трека — для блока «Об исполнителе» на панели «Сейчас играет»
                self.now_artist_online(ui, &a);
                if a.query != self.online_artist.query {
                    return;
                }
                self.set_artist_online(ui, a);
            }
            OnlineEvent::ArtistFailed { query, message } => {
                if query == self.online_artist.query {
                    ui.set_artist_online_state(3);
                    ui.set_artist_online_text(message.into());
                }
            }
            OnlineEvent::Release(r) => {
                if self.online_artist.pending_release == Some(r.release.id) {
                    self.online_artist.pending_release = None;
                    self.show_online_release(ui, r);
                }
            }
            OnlineEvent::ReleaseFailed { release_id, message } => {
                if self.online_artist.pending_release == Some(release_id) {
                    self.online_artist.pending_release = None;
                    ui.set_album_meta(message.into());
                }
            }
            OnlineEvent::Albums { query, albums } => self.on_search_albums(query, albums),
            OnlineEvent::Playlists { query, playlists } => self.on_search_playlists(query, playlists),
            OnlineEvent::SavedReleases(list) => self.on_saved_releases(ui, list),
            OnlineEvent::ArtistTracks { query, track_count } => {
                if let Some(d) = self.online_artist.data.as_mut().filter(|d| d.query == query) {
                    d.track_count = Some(track_count);
                    self.refresh_artist_header_counts(ui);
                }
            }
        }
    }

    fn set_artist_online(&mut self, ui: &AppWindow, a: ArtistOnline) {
        let top: Vec<TrackRowData> = a.top.iter().map(|r| self.online_track_row(r)).collect();
        let latest: Vec<usize> = (0..a.releases.len()).take(LATEST).collect();
        let albums: Vec<usize> =
            a.releases.iter().enumerate().filter(|(_, r)| r.kind == ReleaseKind::Album).map(|(i, _)| i).collect();
        let st = &mut self.online_artist;
        st.top_model.set_vec(top);
        st.latest_model.set_vec(latest.iter().map(|&i| release_tile(&a.releases[i])).collect::<Vec<_>>());
        st.albums_model.set_vec(albums.iter().map(|&i| release_tile(&a.releases[i])).collect::<Vec<_>>());
        st.latest = latest;
        st.albums = albums;
        ui.set_artist_online_text(online_info_text(&a).into());
        ui.set_artist_online_playable(a.playable);
        ui.set_artist_online_state(2);
        // Своей обложки у исполнителя нет (ничего не скачано): фото из сети.
        if self.artist_cover_key.is_none() && a.picture_key.is_some() {
            self.artist_cover_key = a.picture_key.clone();
            self.online_artist.data = Some(a);
            self.request_artist_header(ui);
        } else {
            self.online_artist.data = Some(a);
        }
        self.refresh_artist_header_counts(ui);
    }

    // ================================================================= обложки

    pub(super) fn online_target_key(&self, t: Target) -> Option<CoverKey> {
        let d = self.online_artist.data.as_ref()?;
        match t {
            Target::OnlineTop(i) => d.top.get(i)?.cover_key.clone(),
            Target::OnlineLatest(i) => d.releases.get(*self.online_artist.latest.get(i)?)?.cover_key.clone(),
            Target::OnlineAlbum(i) => d.releases.get(*self.online_artist.albums.get(i)?)?.cover_key.clone(),
            _ => None,
        }
    }

    pub(super) fn set_online_image(&mut self, t: Target, img: Image, has: bool) {
        let st = &self.online_artist;
        match t {
            Target::OnlineTop(i) => {
                if let Some(mut d) = st.top_model.row_data(i) {
                    d.cover = img;
                    d.has_cover = has;
                    st.top_model.set_row_data(i, d);
                }
            }
            Target::OnlineLatest(i) | Target::OnlineAlbum(i) => {
                let m = if matches!(t, Target::OnlineLatest(_)) { &st.latest_model } else { &st.albums_model };
                if let Some(mut d) = m.row_data(i) {
                    d.cover = img;
                    d.has_cover = has;
                    m.set_row_data(i, d);
                }
            }
            _ => {}
        }
    }

    fn request_online(&mut self, t: Target, px: u16, has: Option<bool>) {
        if Self::row_has_cover(has) {
            return;
        }
        if let Some(key) = self.online_target_key(t)
            && let Some((img, _)) = self.request(&key, px, t)
        {
            self.set_target_image(t, Some(img));
        }
    }

    pub fn request_online_top_cover(&mut self, index: usize) {
        let has = self.online_artist.top_model.row_data(index).map(|d| d.has_cover);
        self.request_online(Target::OnlineTop(index), ROW_COVER_PX, has);
    }

    /// `kind`: 0 — «Последние релизы», 1 — «Альбомы».
    pub fn request_online_release_cover(&mut self, kind: i32, index: usize) {
        let (t, has) = if kind == 0 {
            (Target::OnlineLatest(index), self.online_artist.latest_model.row_data(index).map(|d| d.has_cover))
        } else {
            (Target::OnlineAlbum(index), self.online_artist.albums_model.row_data(index).map(|d| d.has_cover))
        };
        self.request_online(t, TILE_COVER_PX, has);
    }

    // ================================================================= воспроизведение

    fn online_top_ids(&self) -> Vec<RecordingId> {
        self.online_artist.data.as_ref().map(|d| d.top.iter().map(|r| r.recording_id).collect()).unwrap_or_default()
    }

    /// Популярные треки с выбранной строки (очередь — до конца списка).
    pub fn play_online_top(&self, index: usize) {
        self.play_from(self.online_top_ids(), index, false);
    }

    /// «Играть» на странице без скачанных треков: популярные треки.
    pub(super) fn play_online_top_all(&self, shuffle: bool) {
        let ids = self.online_top_ids();
        let start = if shuffle { super::pseudo_random(ids.len()) } else { 0 };
        self.play_from(ids, start, shuffle);
    }

    // ================================================================= релиз на экране «Альбом»

    /// Клик по плитке релиза: экран «Альбом» сразу (шапка из плитки), треки — когда придут.
    pub fn open_online_release(&mut self, kind: i32, index: usize) {
        let idx = if kind == 0 { self.online_artist.latest.get(index) } else { self.online_artist.albums.get(index) };
        let Some(release) = idx.and_then(|&i| self.online_artist.data.as_ref()?.releases.get(i)).cloned() else { return };
        let artist = self.online_artist.data.as_ref().map(|d| d.name.clone()).unwrap_or_default();
        self.open_release(release, artist);
    }

    /// Онлайн-релиз на экране «Альбом» (со страницы исполнителя, из поиска, из сохранённых).
    pub(super) fn open_release(&mut self, release: OnlineRelease, artist: String) {
        let Some(ui) = self.ui() else { return };
        let album = OnlineAlbum { release: release.clone(), artist: artist.clone() };
        self.sidebar_touch_release(&album);
        self.albums_online.current = Some(album);
        self.sync_album_saved(&ui);
        self.open_album = None;
        self.pin_revision_changed();
        self.online_artist.release_tracks = Some(Vec::new());
        self.online_artist.pending_release = Some(release.id);
        self.fill_online_album_header(&ui, &release, &artist);
        ui.set_album_meta(tr("Загружаем треки…").into());
        self.album_tracks_model.set_vec(Vec::new());
        ui.set_page(2);
        self.core.send(UiCommand::Online(OnlineCommand::OpenRelease { release_id: release.id }));
    }

    fn fill_online_album_header(&mut self, ui: &AppWindow, r: &OnlineRelease, artist: &str) {
        self.artwork.forget_targets(|t| matches!(t, Target::AlbumHeader));
        ui.set_album_title(r.title.clone().into());
        ui.set_album_artist(artist.into());
        self.album_cover_key = r.cover_key.clone();
        self.album_band_rgb = None;
        self.apply_album_band();
        set_album_header(&ui, Image::default(), false);
        if let Some(key) = self.album_cover_key.clone()
            && let Some((img, avg)) = self.request(&key, TILE_COVER_PX, Target::AlbumHeader)
        {
            self.album_band_rgb = Some(avg);
            self.apply_album_band();
            set_album_header(&ui, img, true);
        }
    }

    fn show_online_release(&mut self, ui: &AppWindow, d: OnlineReleaseDetail) {
        self.fill_online_album_header(ui, &d.release, &d.artist);
        // Выдача поиска альбомов приходит без даты: сохраняем релиз уже с полными данными.
        if self.albums_online.current.as_ref().is_some_and(|c| c.release.id == d.release.id) {
            self.albums_online.current = Some(OnlineAlbum { release: d.release.clone(), artist: d.artist.clone() });
        }
        let minutes = d.tracks.iter().filter_map(|t| t.duration_ms).map(u64::from).sum::<u64>() / 60_000;
        let mut meta = trf("{} · {} · {} мин", &[&release_subtitle(&d.release), &super::tracks_word(d.tracks.len()), &minutes]);
        if !d.playable {
            meta.push_str(&tr(" · чтобы слушать, установите адаптер yt-dlp"));
        }
        ui.set_album_meta(meta.into());
        let rows: Vec<TrackRowData> = d.tracks.iter().map(|r| self.online_track_row(r)).collect();
        self.album_tracks_model.set_vec(rows);
        self.online_artist.release_tracks = Some(d.tracks);
    }

    /// Экран «Альбом» показывает онлайн-релиз: его треки для воспроизведения.
    pub(super) fn online_album_ids(&self) -> Option<Vec<RecordingId>> {
        self.online_artist.release_tracks.as_ref().map(|t| t.iter().map(|r| r.recording_id).collect())
    }

    /// Обычный альбом фонотеки открыт: онлайн-режим экрана «Альбом» выключается.
    pub(super) fn leave_online_album(&mut self) {
        self.online_artist.release_tracks = None;
        self.online_artist.pending_release = None;
        self.albums_online.current = None;
        self.pin_revision_changed();
        if let Some(ui) = self.ui() {
            self.sync_album_saved(&ui);
        }
    }

    /// Временная запись сохранена: новые id в популярных треках и треклисте релиза.
    pub(super) fn online_promoted(&mut self, from: RecordingId, to: RecordingId, remap: impl Fn(CandidateId) -> CandidateId) {
        let fix = |rows: &mut Vec<SearchRecordingRow>| {
            let mut hit = Vec::new();
            for (i, r) in rows.iter_mut().enumerate().filter(|(_, r)| r.recording_id == from) {
                r.recording_id = to;
                r.preferred_candidate_id = r.preferred_candidate_id.map(&remap);
                hit.push(i);
            }
            hit
        };
        if let Some(d) = self.online_artist.data.as_mut() {
            for i in fix(&mut d.top) {
                if let Some(mut row) = self.online_artist.top_model.row_data(i) {
                    row.recording_id = to.0 as i32;
                    self.online_artist.top_model.set_row_data(i, row);
                }
            }
        }
        if let Some(t) = self.online_artist.release_tracks.as_mut() {
            for i in fix(t) {
                if let Some(mut row) = self.album_tracks_model.row_data(i) {
                    row.recording_id = to.0 as i32;
                    self.album_tracks_model.set_row_data(i, row);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fans_are_short() {
        assert_eq!(fans_text(950), "950 слушателей на Deezer");
        assert_eq!(fans_text(4_400), "4,4 тыс. слушателей на Deezer");
        assert_eq!(fans_text(4_400_000), "4,4 млн слушателей на Deezer");
        assert_eq!(fans_text(12_300_000), "12 млн слушателей на Deezer");
    }

    #[test]
    fn release_subtitle_has_year_and_kind() {
        let r = OnlineRelease { id: 1, title: "X".into(), kind: ReleaseKind::Single, release_date: "2013-04-19".into(), cover_key: None };
        assert_eq!(release_subtitle(&r), "2013 · Сингл");
        let r = OnlineRelease { release_date: String::new(), ..r };
        assert_eq!(release_subtitle(&r), "Сингл");
    }
}
