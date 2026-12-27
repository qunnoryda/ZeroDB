//! Экран «Главная»: приветствие, недавние плейлисты, исполнители, лайкнутые и недавние песни.
//!
//! Новых данных от ядра нет: всё собирается из избранного, истории, исполнителей и списка
//! плейлистов, которые презентер и так получает. Модели «Главной» — отдельные, со своими
//! целями обложек (`Target::Home*`), чтобы не мешать экранам «Избранное»/«История».

use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use chrono::{Datelike, Local, Timelike};
use core_model::i18n::{tr, trf, trn};
use core_model::*;
use slint::{Image, Model, ModelRc, Timer, TimerMode, VecModel};

use super::stats::fmt_listened;
use super::{Presenter, TILE_COVER_PX, artist_counts};
use crate::artwork::Target;
use crate::{AppWindow, ArtistData, HomeSummaryData, PlaylistTileData, TrackRowData, with_presenter};

/// Плиток песен в свёрнутом разделе.
const COLLAPSED_SONGS: usize = 12;
/// Строк в раскрытом разделе сразу и шаг «Показать ещё».
const EXPANDED_PAGE: usize = 100;
/// Исполнителей в ряду.
const HOME_ARTISTS: usize = 20;
/// Основной исполнитель из строки трека: «A, B», «A feat. B» → «A».
pub(super) fn primary_artist(display: &str) -> &str {
    let s = display.trim();
    let lower = s.to_lowercase();
    let mut cut = s.len();
    for sep in [", ", " feat. ", " feat ", " ft. ", " ft ", " featuring "] {
        if let Some(i) = lower.find(sep) {
            cut = cut.min(i);
        }
    }
    // `to_lowercase` может сменить длину в байтах (редкие буквы) — тогда не режем.
    if lower.len() != s.len() || !s.is_char_boundary(cut) {
        return s;
    }
    s[..cut].trim()
}

/// Название месяца в именительном падеже (подпись итогов), индекс 0 — январь.
pub(super) fn month_nominative(m0: usize) -> String {
    match m0 {
        0 => tr("Январь"),
        1 => tr("Февраль"),
        2 => tr("Март"),
        3 => tr("Апрель"),
        4 => tr("Май"),
        5 => tr("Июнь"),
        6 => tr("Июль"),
        7 => tr("Август"),
        8 => tr("Сентябрь"),
        9 => tr("Октябрь"),
        10 => tr("Ноябрь"),
        _ => tr("Декабрь"),
    }
}

/// Сокращение месяца в родительном падеже (дата релиза), индекс 0 — январь.
pub(super) fn month_short_genitive(m0: usize) -> String {
    match m0 {
        0 => tr("янв."),
        1 => tr("февр."),
        2 => tr("мар."),
        3 => tr("апр."),
        4 => tr("мая"),
        5 => tr("июн."),
        6 => tr("июл."),
        7 => tr("авг."),
        8 => tr("сент."),
        9 => tr("окт."),
        10 => tr("нояб."),
        _ => tr("дек."),
    }
}

/// Не реже этого приветствие сверяется с часами: их могли перевести, а компьютер — усыпить.
const GREETING_RECHECK: Duration = Duration::from_secs(30 * 60);

/// Имя для приветствия: первое слово («Иван Петров» → «Иван»). Почта именем не считается.
fn first_name(display: &str) -> &str {
    if display.contains('@') { "" } else { display.split_whitespace().next().unwrap_or("") }
}

fn hello(part: DayPart) -> String {
    match part {
        DayPart::Morning => tr("Доброе утро"),
        DayPart::Day => tr("Добрый день"),
        DayPart::Evening => tr("Добрый вечер"),
        DayPart::Night => tr("Доброй ночи"),
    }
}

/// «Доброе утро» или «Доброе утро, Иван».
fn greeting(part: DayPart, name: &str) -> String {
    let hello = hello(part);
    if name.is_empty() { hello } else { format!("{hello}, {name}") }
}

/// Приветствие на экране: с именем — две строки («Доброе утро,» и имя), без него — одна.
fn show_greeting(ui: &AppWindow, part: DayPart, name: &str) {
    ui.set_home_greeting(greeting(part, name).into());
    ui.set_home_hello(if name.is_empty() { hello(part) } else { format!("{},", hello(part)) }.into());
    ui.set_home_user_name(name.into());
}

/// Сколько ждать до следующего времени суток (`secs` — секунды от полуночи); с запасом в секунду.
fn until_next_part(secs: u32) -> Duration {
    let part = DayPart::from_hour(secs / 3600);
    let hours = (1..=24).find(|h| DayPart::from_hour(secs / 3600 + h) != part).unwrap_or(24);
    Duration::from_secs(u64::from((secs / 3600 + hours) * 3600 - secs + 1))
}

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
    pub(super) artist_covers: Vec<Option<CoverKey>>,
    artists: Rc<VecModel<ArtistData>>,
    /// Показанные лайкнутые = `favorites[..n]` (индексы совпадают с избранным).
    liked: Rc<VecModel<TrackRowData>>,
    /// Показанные недавние: индексы в `history` (свёрнуто — без повторов, раскрыто — как есть).
    recent_index: Vec<usize>,
    recent: Rc<VecModel<TrackRowData>>,
    /// Прошлая «играющая» строка в `recent` (для точечного обновления флага `playing`).
    recent_playing: Option<usize>,
    /// «Новые релизы» (2.0): альбомы по позициям плиток, их обложки и модель плиток.
    release_albums: Vec<OnlineAlbum>,
    release_covers: Vec<Option<CoverKey>>,
    releases: Rc<VecModel<PlaylistTileData>>,
    /// «Давно не слушали» (2.0): записи по позициям, их обложки и модель строк.
    forgotten_ids: Vec<RecordingId>,
    forgotten_covers: Vec<Option<CoverKey>>,
    forgotten: Rc<VecModel<TrackRowData>>,
    /// Время суток в приветствии и таймер до следующей его смены.
    day_part: DayPart,
    greeting_timer: Timer,
    /// Выборка «давно не слушали» уже запрошена в этом сеансе (перевыбор — при новом запуске).
    forgotten_requested: bool,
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
            recent_playing: None,
            release_albums: Vec::new(),
            release_covers: Vec::new(),
            releases: Rc::new(VecModel::default()),
            forgotten_ids: Vec::new(),
            forgotten_covers: Vec::new(),
            forgotten: Rc::new(VecModel::default()),
            day_part: DayPart::from_hour(Local::now().hour()),
            greeting_timer: Timer::default(),
            forgotten_requested: false,
        };
        show_greeting(ui, state.day_part, "");
        ui.set_home_playlists(ModelRc::from(state.playlists.clone()));
        ui.set_home_artists(ModelRc::from(state.artists.clone()));
        ui.set_home_liked(ModelRc::from(state.liked.clone()));
        ui.set_home_recent(ModelRc::from(state.recent.clone()));
        ui.set_home_releases(ModelRc::from(state.releases.clone()));
        ui.set_home_forgotten(ModelRc::from(state.forgotten.clone()));
        state
    }

    /// Модели песен «Главной» — для общих обновлений флагов «играет» и «в избранном».
    pub(super) fn song_models(&self) -> [&Rc<VecModel<TrackRowData>>; 2] {
        [&self.liked, &self.recent]
    }
}

impl Presenter {
    // ================================================================= сборка разделов

    /// «Недавние плейлисты»: последние открытые и новые, до 12.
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

    /// «Исполнители»: сначала по недавним прослушиваниям (в том числе из сети — исполнитель
    /// появляется после первого же прослушивания), затем фонотечные по числу треков, до 20.
    pub(super) fn rebuild_home_artists(&mut self) {
        /// Исполнитель ряда: из фонотеки (индекс в `self.artists`) или только из истории.
        enum Pick {
            Library(usize),
            Heard { name: String, cover: Option<CoverKey> },
        }
        let mut order: Vec<Pick> = Vec::new();
        let mut seen: HashSet<usize> = HashSet::new();
        let mut heard: HashSet<String> = HashSet::new();
        for h in &self.history {
            if order.len() == HOME_ARTISTS {
                break;
            }
            let full = h.track.artist.trim();
            let name = primary_artist(full);
            if name.is_empty() || name == "Неизвестный исполнитель" {
                continue;
            }
            let find = |n: &str| self.artists.iter().position(|a| a.name == n || a.name.to_lowercase() == n.to_lowercase());
            let lib = find(full).or_else(|| find(name));
            match lib {
                Some(i) => {
                    if seen.insert(i) {
                        order.push(Pick::Library(i));
                    }
                }
                None => {
                    if heard.insert(name.to_lowercase()) {
                        order.push(Pick::Heard { name: name.to_string(), cover: h.track.cover_key.clone() });
                    }
                }
            }
        }
        let mut rest: Vec<usize> = (0..self.artists.len()).filter(|i| !seen.contains(i)).collect();
        rest.sort_by(|a, b| self.artists[*b].track_count.cmp(&self.artists[*a].track_count));
        order.extend(rest.into_iter().take(HOME_ARTISTS.saturating_sub(order.len())).map(Pick::Library));

        let names: Vec<String> = order
            .iter()
            .map(|p| match p {
                Pick::Library(i) => self.artists[*i].name.clone(),
                Pick::Heard { name, .. } => name.clone(),
            })
            .collect();
        let covers: Vec<Option<CoverKey>> = order
            .iter()
            .map(|p| match p {
                Pick::Library(i) => self.artists[*i].cover_key.clone(),
                Pick::Heard { cover, .. } => cover.clone(),
            })
            .collect();
        if names == self.home.artist_names && covers == self.home.artist_covers {
            return;
        }
        self.artwork.forget_targets(|t| matches!(t, Target::HomeArtist(_)));
        let data: Vec<ArtistData> = order
            .iter()
            .map(|p| match p {
                Pick::Library(i) => {
                    let a = &self.artists[*i];
                    ArtistData {
                        name: super::artist_label(&a.name).into(),
                        summary: artist_counts(a.album_count as usize, a.track_count as usize).into(),
                        cover: Image::default(),
                        has_cover: false,
                    }
                }
                Pick::Heard { name, .. } => ArtistData {
                    name: name.as_str().into(),
                    summary: tr("Из сети").into(),
                    cover: Image::default(),
                    has_cover: false,
                },
            })
            .collect();
        self.home.artist_names = names;
        self.home.artist_covers = covers;
        self.rebuild_wave_covers(&data);
        self.home.artists.set_vec(data);
    }

    /// «Избранное» (бывш. «Лайкнутые песни»): последние 12 или (раскрыто) первые `liked_limit` из избранного.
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

    /// «Недавние песни»: свёрнуто — 12 разных песен, раскрыто — история как есть (`recent_limit`).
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
        let mut first_playing = None;
        let data: Vec<TrackRowData> = index
            .iter()
            .enumerate()
            .map(|(pos, &i)| {
                let mut d = self.track_row(&self.history[i].track);
                if d.playing {
                    if first_playing.is_none() {
                        first_playing = Some(pos);
                    } else {
                        d.playing = false;
                    }
                }
                d
            })
            .collect();
        self.home.recent_index = index;
        self.home.recent.set_vec(data);
        self.home.recent_playing = first_playing;
        if let Some(ui) = self.ui() {
            ui.set_home_recent_total(self.history.len() as i32);
            ui.set_home_recent_open(self.home.recent_open);
        }
    }

    /// «Играет» в недавних — только у самой свежей записи текущей песни (как на экране «История»).
    pub(super) fn refresh_home_recent_playing(&mut self) {
        let active = self.active_recording;
        let first = active.and_then(|rec| {
            self.home
                .recent_index
                .iter()
                .position(|&h| self.history.get(h).is_some_and(|e| e.track.recording_id == rec))
        });
        let prev = self.home.recent_playing;
        if prev == first {
            return;
        }
        let m = &self.home.recent;
        if let Some(i) = prev
            && let Some(mut d) = m.row_data(i)
            && d.playing
        {
            d.playing = false;
            m.set_row_data(i, d);
        }
        if let Some(i) = first
            && let Some(mut d) = m.row_data(i)
            && !d.playing
        {
            d.playing = true;
            m.set_row_data(i, d);
        }
        self.home.recent_playing = first;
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

    // ================================================================= «Главная» 2.0

    /// Экран открыт: итоги и новые релизы запрашиваются заново (релизы — из кеша ядра);
    /// «давно не слушали» выбирается один раз за сеанс.
    pub fn home_opened(&mut self) {
        self.refresh_greeting();
        if !self.home.forgotten_requested {
            self.home.forgotten_requested = true;
            self.core.send(UiCommand::Home(HomeCommand::LoadForgotten));
        }
        self.core.send(UiCommand::Home(HomeCommand::Open { tz_offset_min: local_offset_min() }));
    }

    /// Приветствие по местному времени и имени из аккаунта; следующая проверка — на границе времени суток.
    /// Ответ — время суток сменилось.
    pub(super) fn refresh_greeting(&mut self) -> bool {
        let Some(ui) = self.ui() else { return false };
        let now = Local::now().time();
        let part = DayPart::from_hour(now.hour());
        let name = if ui.get_acc_email().is_empty() { String::new() } else { ui.get_acc_display_name().to_string() };
        show_greeting(&ui, part, first_name(&name));
        let changed = std::mem::replace(&mut self.home.day_part, part) != part;
        let wait = until_next_part(now.num_seconds_from_midnight()).min(GREETING_RECHECK);
        self.home.greeting_timer.start(TimerMode::SingleShot, wait, || with_presenter(|p| p.greeting_tick()));
        changed
    }

    /// Часы дошли до другого времени суток: приветствие и, если открыта «Главная», её данные —
    /// микс «Утренний / Дневной / …» ядро пришлёт заново. На других экранах это сделает `home_opened`.
    pub(super) fn greeting_tick(&mut self) {
        // проверка идёт не реже раза в полчаса — заодно «Профиль» узнаёт о новом дне
        self.refresh_profile();
        if self.refresh_greeting() && self.ui().is_some_and(|ui| ui.get_page() == 13) {
            self.home_opened();
        }
    }

    /// «Давно не слушали»: играет очередь из всех строк раздела, с выбранной.
    pub fn home_play_forgotten(&self, index: usize) {
        if !self.home.forgotten_ids.is_empty() {
            self.play_from(self.home.forgotten_ids.clone(), index, false);
        }
    }

    /// «Играть все» в «давно не слушали».
    pub fn home_play_forgotten_all(&self) {
        self.home_play_forgotten(0);
    }

    /// Карточка нового релиза: страница альбома, как из поиска онлайн.
    pub fn home_open_release(&mut self, index: usize) {
        let Some(album) = self.home.release_albums.get(index).cloned() else { return };
        self.open_release(album.release, album.artist);
    }

    /// Ответ ядра на «Главную».
    pub(super) fn apply_home(&mut self, ui: &AppWindow, e: HomeEvent) {
        match e {
            HomeEvent::Overview { month, year } => {
                let today = Local::now().date_naive();
                let month_caption = trf("{} {}", &[&month_nominative(today.month0() as usize), &today.year()]);
                ui.set_home_month(summary_data(month_caption, &month));
                ui.set_home_year(summary_data(trf("{} год", &[&today.year()]), &year));
            }
            HomeEvent::Forgotten { rows } => self.apply_home_forgotten(&rows),
            HomeEvent::Releases { items } => self.apply_home_releases(items),
            HomeEvent::Mixes { items } => self.apply_mixes(items),
            HomeEvent::MixOpened { mix, tracks } => self.apply_mix_opened(ui, mix, tracks),
        }
    }

    fn apply_home_forgotten(&mut self, rows: &[LibraryTrackRow]) {
        self.artwork.forget_targets(|t| matches!(t, Target::HomeForgotten(_)));
        let data: Vec<TrackRowData> = rows.iter().map(|t| self.track_row(t)).collect();
        self.home.forgotten_covers = rows.iter().map(|t| t.cover_key.clone()).collect();
        self.home.forgotten_ids = rows.iter().map(|t| t.recording_id).collect();
        self.home.forgotten.set_vec(data);
    }

    fn apply_home_releases(&mut self, items: Vec<NewRelease>) {
        // Тот же набор релизов — плитки не пересобираем (обложки уже запрошены).
        let same = self.home.release_albums.len() == items.len()
            && self.home.release_albums.iter().zip(&items).all(|(a, n)| a.release.id == n.album.release.id);
        if same {
            return;
        }
        self.artwork.forget_targets(|t| matches!(t, Target::HomeRelease(_)));
        let data: Vec<PlaylistTileData> = items
            .iter()
            .enumerate()
            .map(|(i, n)| PlaylistTileData {
                id: i as i32,
                name: n.album.release.title.clone().into(),
                meta: release_meta(&n.album.artist, &n.album.release.release_date, n.days_ago).into(),
                ..Default::default()
            })
            .collect();
        self.home.release_albums = items.iter().map(|n| n.album.clone()).collect();
        self.home.release_covers = items.iter().map(|n| n.album.release.cover_key.clone()).collect();
        self.home.releases.set_vec(data);
    }

    // ================================================================= обложки

    /// kind: 0 — плейлист, 1 — исполнитель, 2 — лайкнутая, 3 — недавняя.
    pub fn request_home_cover(&mut self, kind: i32, index: usize) {
        let Some(ui) = self.ui() else { return };
        if ui.get_page() != 13 {
            self.hidden_cover_asks = true;
            return;
        }
        let (target, model_has) = match kind {
            0 => (Target::HomePlaylist(index), self.home.playlists.row_data(index).map(|d| d.has_cover)),
            1 => (Target::HomeArtist(index), self.home.artists.row_data(index).map(|d| d.has_cover)),
            2 => (Target::HomeLiked(index), self.home.liked.row_data(index).map(|d| d.has_cover)),
            // 4 — новый релиз, 5 — «давно не слушали» (2.0)
            4 => (Target::HomeRelease(index), self.home.releases.row_data(index).map(|d| d.has_cover)),
            5 => (Target::HomeForgotten(index), self.home.forgotten.row_data(index).map(|d| d.has_cover)),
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
            Target::HomeRelease(i) => self.home.release_covers.get(i)?.clone(),
            Target::HomeForgotten(i) => self.home.forgotten_covers.get(i)?.clone(),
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
            Target::HomeRelease(i) => {
                if let Some(mut d) = self.home.releases.row_data(i) {
                    d.cover = img;
                    d.has_cover = has;
                    self.home.releases.set_row_data(i, d);
                }
            }
            Target::HomeForgotten(i) => {
                if let Some(mut d) = self.home.forgotten.row_data(i) {
                    d.cover = img;
                    d.has_cover = has;
                    self.home.forgotten.set_row_data(i, d);
                }
            }
            _ => {}
        }
    }
}

/// Локальное смещение UTC в минутах (как в статистике): ядро считает дни по нему.
fn local_offset_min() -> i32 {
    Local::now().offset().local_minus_utc() / 60
}

/// Сводка периода для карточки «Итоги».
fn summary_data(caption: String, p: &HomePeriod) -> HomeSummaryData {
    HomeSummaryData {
        caption: caption.into(),
        listened: fmt_listened(p.listened_ms).into(),
        plays: i32::try_from(p.plays).unwrap_or(i32::MAX),
        top_artist: p.top_artist.as_ref().map(|a| a.name.clone()).unwrap_or_default().into(),
        top_track: p.top_track.as_ref().map(|t| format!("{} — {}", t.title, t.artist)).unwrap_or_default().into(),
        empty: p.plays == 0,
    }
}

/// Подпись «Исполнитель · дата» на плитке релиза.
fn release_meta(artist: &str, date: &str, days_ago: i64) -> String {
    format!("{artist} · {}", release_date_label(date, days_ago))
}

/// Дата релиза: «сегодня», «вчера», «3 дня назад» (до недели), дальше — «12 нояб.».
fn release_date_label(date: &str, days_ago: i64) -> String {
    match days_ago {
        0 => tr("сегодня"),
        1 => tr("вчера"),
        2..=6 => trn(days_ago, "{n} день назад", "{n} дня назад", "{n} дней назад"),
        _ => match parse_date_days(date) {
            Some(day) => {
                let (_, m, d) = civil_from_days(day);
                trf("{} {}", &[&d, &month_short_genitive((m - 1) as usize)])
            }
            None => date.to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn primary_artist_cuts_features() {
        assert_eq!(super::primary_artist("Snow Strippers"), "Snow Strippers");
        assert_eq!(super::primary_artist("A, B"), "A");
        assert_eq!(super::primary_artist("A feat. B"), "A");
        assert_eq!(super::primary_artist(" A Ft. B "), "A");
    }

    use super::*;

    #[test]
    fn greeting_by_hour_and_name() {
        let at = |hour, name| greeting(DayPart::from_hour(hour), first_name(name));
        assert_eq!(at(5, "Иван"), "Доброе утро, Иван");
        assert_eq!(at(11, ""), "Доброе утро");
        assert_eq!(at(12, "Иван Петров"), "Добрый день, Иван");
        assert_eq!(at(18, "  qunnoryda "), "Добрый вечер, qunnoryda");
        assert_eq!(at(23, "me@example.com"), "Доброй ночи");
        assert_eq!(at(4, "   "), "Доброй ночи");
    }

    #[test]
    fn greeting_waits_for_the_next_part_of_day() {
        let hms = |h: u32, m: u32, s: u32| h * 3600 + m * 60 + s;
        assert_eq!(until_next_part(hms(11, 59, 59)), Duration::from_secs(2));
        assert_eq!(until_next_part(hms(12, 0, 0)), Duration::from_secs(6 * 3600 + 1));
        // через полночь
        assert_eq!(until_next_part(hms(23, 30, 0)), Duration::from_secs(5 * 3600 + 1800 + 1));
        assert_eq!(until_next_part(hms(0, 0, 0)), Duration::from_secs(5 * 3600 + 1));
    }

    #[test]
    fn release_dates_relative_then_absolute() {
        assert_eq!(release_date_label("2026-12-09", 0), "сегодня");
        assert_eq!(release_date_label("2026-12-08", 1), "вчера");
        assert_eq!(release_date_label("2026-12-06", 3), "3 дня назад");
        assert_eq!(release_date_label("2026-12-04", 5), "5 дней назад");
        assert_eq!(release_date_label("2026-11-12", 27), "12 нояб.");
        assert_eq!(release_date_label("не дата", 30), "не дата");
    }

    #[test]
    fn russian_day_forms() {
        assert_eq!(trn(1, "{n} день", "{n} дня", "{n} дней"), "1 день");
        assert_eq!(trn(2, "{n} день", "{n} дня", "{n} дней"), "2 дня");
        assert_eq!(trn(4, "{n} день", "{n} дня", "{n} дней"), "4 дня");
        assert_eq!(trn(5, "{n} день", "{n} дня", "{n} дней"), "5 дней");
        assert_eq!(trn(11, "{n} день", "{n} дня", "{n} дней"), "11 дней");
        assert_eq!(trn(21, "{n} день", "{n} дня", "{n} дней"), "21 день");
    }

    #[test]
    fn release_meta_joins_artist_and_date() {
        assert_eq!(release_meta("Radiohead", "2026-12-06", 3), "Radiohead · 3 дня назад");
    }
}
