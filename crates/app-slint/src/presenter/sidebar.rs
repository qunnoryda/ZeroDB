//! Сайдбар: блоки «Закреплённое» и «Недавние». Данные — в `sidebar.json` в папке данных;
//! модели — `pinned-items` и `recent-items`. Логика списков (`SidebarData`) — чистые функции
//! без UI, покрыта тестами внизу файла.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use core_model::{CoverKey, EnqueueMode, OnlineAlbum, OnlineRelease, PlaylistId, RecordingId, ReleaseKind, UiCommand};
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use super::{Presenter, ROW_COVER_PX};
use crate::artwork::Target;
use crate::{AppWindow, PinActions, SidebarItemData};

/// Сколько последних открытых плейлистов и альбомов хранится и показывается в «Недавних».
const RECENT_MAX: usize = 3;

/// Что закреплено или открыто недавно. Заголовок и подпись в `Entry` — снимок для показа.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SidebarRef {
    Playlist { id: i64 },
    Album { title: String, artist: String },
    Release {
        id: u64,
        title: String,
        artist: String,
        /// Код типа релиза (`album`, `single`, `ep`, `compile`) — см. `kind_code`.
        kind: String,
        date: String,
        #[serde(default)]
        cover: Option<String>,
    },
    Track { recording_id: i64 },
}

/// Запись сайдбара: ссылка и снимок заголовка/подписи.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub r: SidebarRef,
    pub title: String,
    pub subtitle: String,
}

/// Содержимое `sidebar.json`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SidebarData {
    #[serde(default)]
    pub pinned: Vec<Entry>,
    #[serde(default)]
    pub recent: Vec<Entry>,
    /// Свёрнутые разделы сайдбара: «Фонотека» и «Закреплённое».
    #[serde(default)]
    pub library_collapsed: bool,
    #[serde(default)]
    pub pinned_collapsed: bool,
}

impl SidebarRef {
    /// Совпадение по сути записи: плейлист — по id, альбом — по названию и исполнителю,
    /// сетевой релиз — по id, трек — по id записи.
    pub fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Playlist { id: a }, Self::Playlist { id: b }) => a == b,
            (Self::Album { title: t1, artist: a1 }, Self::Album { title: t2, artist: a2 }) => t1 == t2 && a1 == a2,
            (Self::Release { id: a, .. }, Self::Release { id: b, .. }) => a == b,
            (Self::Track { recording_id: a }, Self::Track { recording_id: b }) => a == b,
            _ => false,
        }
    }

    /// Ссылка на сетевой релиз со страницы «Альбом».
    pub fn release(album: &OnlineAlbum) -> Self {
        Self::Release {
            id: album.release.id,
            title: album.release.title.clone(),
            artist: album.artist.clone(),
            kind: kind_code(album.release.kind).to_string(),
            date: album.release.release_date.clone(),
            cover: album.release.cover_key.as_ref().map(|k| k.0.clone()),
        }
    }

    /// Обратно в релиз со страницы «Альбом» (только для `Release`).
    pub fn to_online(&self) -> Option<OnlineAlbum> {
        let Self::Release { id, title, artist, kind, date, cover } = self else { return None };
        Some(OnlineAlbum {
            release: OnlineRelease {
                id: *id,
                title: title.clone(),
                kind: ReleaseKind::from_deezer(kind),
                release_date: date.clone(),
                cover_key: cover.clone().map(CoverKey),
            },
            artist: artist.clone(),
        })
    }
}

/// Код типа релиза для хранения. Обратное преобразование — `ReleaseKind::from_deezer`.
fn kind_code(kind: ReleaseKind) -> &'static str {
    match kind {
        ReleaseKind::Album => "album",
        ReleaseKind::Single => "single",
        ReleaseKind::Ep => "ep",
        ReleaseKind::Compilation => "compile",
    }
}

/// Запись «Недавних» для сетевого релиза.
pub fn release_entry(album: &OnlineAlbum) -> Entry {
    Entry { r: SidebarRef::release(album), title: album.release.title.clone(), subtitle: album.artist.clone() }
}

impl SidebarData {
    /// Закрепляет запись (в начало) или снимает закрепление, если она уже есть. `true` — закреплена.
    pub fn toggle_pin(&mut self, entry: Entry) -> bool {
        if let Some(i) = self.pinned.iter().position(|e| e.r.same(&entry.r)) {
            self.pinned.remove(i);
            false
        } else {
            self.pinned.insert(0, entry);
            true
        }
    }

    /// Снимает закрепление по индексу в `pinned` (неверный индекс — ничего).
    pub fn unpin(&mut self, index: usize) {
        if index < self.pinned.len() {
            self.pinned.remove(index);
        }
    }

    pub fn is_pinned(&self, r: &SidebarRef) -> bool {
        self.pinned.iter().any(|e| e.r.same(r))
    }

    /// Ставит запись в начало «Недавних» без повторов; лишние (больше `RECENT_MAX`) отбрасывает.
    pub fn touch_recent(&mut self, entry: Entry) {
        self.recent.retain(|e| !e.r.same(&entry.r));
        self.recent.insert(0, entry);
        self.recent.truncate(RECENT_MAX);
    }

    /// Убирает плейлисты, которых больше нет. `true`, если что-то убрано.
    pub fn retain_playlists(&mut self, exists: impl Fn(i64) -> bool) -> bool {
        let keep = |e: &Entry| match e.r {
            SidebarRef::Playlist { id } => exists(id),
            _ => true,
        };
        let before = (self.pinned.len(), self.recent.len());
        self.pinned.retain(keep);
        self.recent.retain(keep);
        before != (self.pinned.len(), self.recent.len())
    }

    /// Обновляет названия плейлистов по актуальному списку (переименование).
    pub fn sync_playlist_titles(&mut self, title_of: impl Fn(i64) -> Option<String>) {
        for e in self.pinned.iter_mut().chain(self.recent.iter_mut()) {
            if let SidebarRef::Playlist { id } = e.r
                && let Some(title) = title_of(id)
            {
                e.title = title;
            }
        }
    }
}

/// «Недавние» для показа: сохранённые, а если их меньше `RECENT_MAX` — недавно изменённые
/// плейлисты (в порядке `playlists_by_recency`), без повторов. Сохранённый список не меняется.
pub fn shown_recent(saved: &[Entry], playlists_by_recency: impl Iterator<Item = Entry>) -> Vec<Entry> {
    let mut out: Vec<Entry> = saved.iter().take(RECENT_MAX).cloned().collect();
    for e in playlists_by_recency {
        if out.len() >= RECENT_MAX {
            break;
        }
        if !out.iter().any(|o| o.r.same(&e.r)) {
            out.push(e);
        }
    }
    out
}

/// Читает `sidebar.json`. Нет файла или он испорчен — пустые списки.
pub fn load(path: &Path) -> SidebarData {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
            log::warn!("sidebar: повреждённый {}: {e}", path.display());
            SidebarData::default()
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => SidebarData::default(),
        Err(e) => {
            log::warn!("sidebar: не удалось прочитать {}: {e}", path.display());
            SidebarData::default()
        }
    }
}

/// Пишет `sidebar.json` (папку создаёт при необходимости). Ошибки только в лог.
pub fn save(path: &Path, data: &SidebarData) {
    let result = (|| -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string_pretty(data).map_err(std::io::Error::other)?;
        std::fs::write(path, text)
    })();
    if let Err(e) = result {
        log::warn!("sidebar: не удалось сохранить {}: {e}", path.display());
    }
}

fn item(e: &Entry) -> SidebarItemData {
    let (kind, id) = match e.r {
        SidebarRef::Playlist { id } => (0, id as i32),
        SidebarRef::Album { .. } => (1, -1),
        SidebarRef::Release { .. } => (2, -1),
        SidebarRef::Track { .. } => (3, -1),
    };
    SidebarItemData {
        kind,
        id,
        title: e.title.clone().into(),
        subtitle: e.subtitle.clone().into(),
        cover: Default::default(),
        has_cover: false,
    }
}

/// Состояние сайдбара (presenter/sidebar.rs).
pub(super) struct SidebarState {
    data: SidebarData,
    path: Option<PathBuf>,
    /// «Недавние» как показаны: индекс `open-recent` — позиция в этом списке.
    shown_recent: Vec<Entry>,
    pinned_model: Rc<VecModel<SidebarItemData>>,
    recent_model: Rc<VecModel<SidebarItemData>>,
    /// Меняется при каждом изменении закреплённого и при смене открытого альбома.
    revision: i32,
}

impl SidebarState {
    pub(super) fn new(ui: &AppWindow) -> Self {
        let state = Self {
            data: SidebarData::default(),
            path: None,
            shown_recent: Vec::new(),
            pinned_model: Rc::new(VecModel::default()),
            recent_model: Rc::new(VecModel::default()),
            revision: 0,
        };
        ui.set_pinned_items(ModelRc::from(state.pinned_model.clone()));
        ui.set_recent_items(ModelRc::from(state.recent_model.clone()));
        state
    }
}

/// Заменяет содержимое модели, если изменились сами записи (обложки не сравниваются: их
/// подставляет `sidebar_request_covers`). Возвращает true, если модель заменена.
fn set_items(model: &VecModel<SidebarItemData>, items: Vec<SidebarItemData>) -> bool {
    let same = |a: &SidebarItemData, b: &SidebarItemData| {
        a.kind == b.kind && a.id == b.id && a.title == b.title && a.subtitle == b.subtitle
    };
    let unchanged = model.row_count() == items.len() && model.iter().zip(items.iter()).all(|(a, b)| same(&a, b));
    if !unchanged {
        model.set_vec(items);
    }
    !unchanged
}

impl Presenter {
    /// Загружает `sidebar.json` из папки данных (вызывается сразу после создания презентера).
    pub fn load_sidebar(&mut self, path: PathBuf) {
        self.sidebar.data = load(&path);
        self.sidebar.path = Some(path);
        if let Some(ui) = self.ui() {
            ui.set_sidebar_library_collapsed(self.sidebar.data.library_collapsed);
            ui.set_sidebar_pinned_collapsed(self.sidebar.data.pinned_collapsed);
        }
        self.sidebar_rebuild();
    }

    /// Раздел сайдбара свёрнут или развёрнут (0 — «Фонотека», 1 — «Закреплённое»): запомнить.
    pub fn sidebar_section_collapsed(&mut self, section: i32, collapsed: bool) {
        match section {
            0 => self.sidebar.data.library_collapsed = collapsed,
            _ => self.sidebar.data.pinned_collapsed = collapsed,
        }
        if let Some(path) = &self.sidebar.path {
            save(path, &self.sidebar.data);
        }
    }

    /// Сохранить, пересобрать модели и сообщить экрану «Альбом» о новом составе закреплённого.
    fn sidebar_commit(&mut self) {
        if let Some(path) = &self.sidebar.path {
            save(path, &self.sidebar.data);
        }
        self.sidebar_rebuild();
        self.pin_revision_changed();
    }

    /// Пересобирает модели `pinned-items` и `recent-items`.
    fn sidebar_rebuild(&mut self) {
        let rows = &self.playlists.rows;
        let fallback = rows.iter().map(|r| Entry {
            r: SidebarRef::Playlist { id: r.id.0 },
            title: r.name.clone(),
            subtitle: String::new(),
        });
        self.sidebar.shown_recent = shown_recent(&self.sidebar.data.recent, fallback);
        let pinned: Vec<SidebarItemData> = self.sidebar.data.pinned.iter().map(item).collect();
        let recent: Vec<SidebarItemData> = self.sidebar.shown_recent.iter().map(item).collect();
        let pinned_changed = set_items(&self.sidebar.pinned_model, pinned);
        let recent_changed = set_items(&self.sidebar.recent_model, recent);
        if pinned_changed {
            self.artwork.forget_targets(|t| matches!(t, Target::SidebarPinned(_)));
        }
        if recent_changed {
            self.artwork.forget_targets(|t| matches!(t, Target::SidebarRecent(_)));
        }
        self.sidebar_request_covers();
    }

    /// Ключ обложки записи: плейлист — его обложка, альбом фонотеки — по названию и исполнителю,
    /// сетевой релиз — сохранённый ключ, трек — обложка записи в фонотеке.
    fn entry_cover_key(&self, e: &Entry) -> Option<CoverKey> {
        match &e.r {
            SidebarRef::Playlist { id } => self.playlists.rows.iter().find(|r| r.id.0 == *id)?.cover_key.clone(),
            SidebarRef::Album { title, artist } => {
                self.albums.iter().find(|a| &a.title == title && &a.artist == artist)?.cover_key.clone()
            }
            SidebarRef::Release { cover, .. } => cover.clone().map(CoverKey),
            SidebarRef::Track { recording_id } => {
                let &i = self.track_index.get(recording_id)?;
                self.tracks.get(i)?.cover_key.clone()
            }
        }
    }

    /// Ключ обложки для цели сайдбара (вызывается из `target_key`).
    pub(super) fn sidebar_target_key(&self, t: Target) -> Option<CoverKey> {
        match t {
            Target::SidebarPinned(i) => self.entry_cover_key(self.sidebar.data.pinned.get(i)?),
            Target::SidebarRecent(i) => self.entry_cover_key(self.sidebar.shown_recent.get(i)?),
            _ => None,
        }
    }

    /// Запросить обложки пунктов, у которых их ещё нет (из кеша — сразу, иначе после декодирования).
    /// Вызывается при пересборке сайдбара и когда пришли треки или плейлисты.
    pub(super) fn sidebar_request_covers(&mut self) {
        self.sidebar_request_covers_all(false);
    }

    /// `all` — запросить и те пункты, у которых обложка уже есть (её ключ мог смениться).
    fn sidebar_request_covers_all(&mut self, all: bool) {
        if all {
            self.artwork.forget_targets(|t| matches!(t, Target::SidebarPinned(_) | Target::SidebarRecent(_)));
        }
        let mut targets = Vec::new();
        for i in 0..self.sidebar.pinned_model.row_count() {
            if all || !self.sidebar.pinned_model.row_data(i).is_some_and(|d| d.has_cover) {
                targets.push(Target::SidebarPinned(i));
            }
        }
        for i in 0..self.sidebar.recent_model.row_count() {
            if all || !self.sidebar.recent_model.row_data(i).is_some_and(|d| d.has_cover) {
                targets.push(Target::SidebarRecent(i));
            }
        }
        for t in targets {
            if let Some(key) = self.sidebar_target_key(t)
                && let Some((img, _)) = self.request(&key, ROW_COVER_PX, t)
            {
                self.set_sidebar_image(t, img, true);
            }
        }
    }

    /// Поставить (или убрать) обложку пункта сайдбара.
    pub(super) fn set_sidebar_image(&mut self, t: Target, img: slint::Image, has: bool) {
        let (model, i) = match t {
            Target::SidebarPinned(i) => (&self.sidebar.pinned_model, i),
            Target::SidebarRecent(i) => (&self.sidebar.recent_model, i),
            _ => return,
        };
        if let Some(mut d) = model.row_data(i) {
            d.cover = img;
            d.has_cover = has;
            model.set_row_data(i, d);
        }
    }

    /// Меняет `PinActions.revision`: кнопки «Закрепить» пересчитываются.
    pub(super) fn pin_revision_changed(&mut self) {
        self.sidebar.revision = self.sidebar.revision.wrapping_add(1);
        if let Some(ui) = self.ui() {
            ui.global::<PinActions>().set_revision(self.sidebar.revision);
        }
    }

    /// Список плейлистов пришёл заново: убрать удалённые, обновить названия, пересобрать «Недавние».
    pub(super) fn sidebar_sync_playlists(&mut self) {
        let rows = &self.playlists.rows;
        let changed = self.sidebar.data.retain_playlists(|id| rows.iter().any(|r| r.id.0 == id));
        self.sidebar.data.sync_playlist_titles(|id| rows.iter().find(|r| r.id.0 == id).map(|r| r.name.clone()));
        if changed {
            if let Some(path) = &self.sidebar.path {
                save(path, &self.sidebar.data);
            }
            self.pin_revision_changed();
        }
        self.sidebar_rebuild();
        // обложка плейлиста могла смениться: запросить заново все (старая видна до новой)
        self.sidebar_request_covers_all(true);
    }

    /// Плейлист открыт: он становится первым в «Недавних».
    pub(super) fn sidebar_touch_playlist(&mut self, id: PlaylistId) {
        let Some(row) = self.playlists.rows.iter().find(|r| r.id == id) else { return };
        let entry = Entry { r: SidebarRef::Playlist { id: id.0 }, title: row.name.clone(), subtitle: String::new() };
        self.sidebar.data.touch_recent(entry);
        self.sidebar_commit();
    }

    /// Библиотечный альбом открыт (индекс в `albums`): в «Недавние».
    pub(super) fn sidebar_touch_album(&mut self, index: usize) {
        let Some(entry) = self.album_entry(index) else { return };
        self.sidebar.data.touch_recent(entry);
        self.sidebar_commit();
    }

    /// Сетевой релиз открыт: в «Недавние».
    pub(super) fn sidebar_touch_release(&mut self, album: &OnlineAlbum) {
        self.sidebar.data.touch_recent(release_entry(album));
        self.sidebar_commit();
    }

    /// Запись библиотечного альбома; у альбома без названия (треки без альбома) — `None`.
    fn album_entry(&self, index: usize) -> Option<Entry> {
        let a = self.albums.get(index)?;
        if a.title.trim().is_empty() {
            return None;
        }
        Some(Entry {
            r: SidebarRef::Album { title: a.title.clone(), artist: a.artist.clone() },
            title: a.title.clone(),
            subtitle: a.artist.clone(),
        })
    }

    /// Альбом, открытый на экране «Альбом»: библиотечный или сетевой.
    fn open_album_entry(&self) -> Option<Entry> {
        if let Some(i) = self.open_album {
            return self.album_entry(i);
        }
        self.albums_online.current.as_ref().map(release_entry)
    }

    // ----------------------------------------------------------- вызовы из интерфейса

    /// Закрепить/открепить трек фонотеки (`recording_id`).
    pub fn toggle_pin_track(&mut self, recording_id: i64) {
        let Some(&i) = self.track_index.get(&recording_id) else { return };
        let t = &self.tracks[i];
        let entry = Entry { r: SidebarRef::Track { recording_id }, title: t.title.clone(), subtitle: t.artist.clone() };
        self.sidebar.data.toggle_pin(entry);
        self.sidebar_commit();
    }

    /// Закрепить/открепить плейлист.
    pub fn toggle_pin_playlist(&mut self, id: i64) {
        let Some(row) = self.playlists.rows.iter().find(|r| r.id.0 == id) else { return };
        let entry = Entry { r: SidebarRef::Playlist { id }, title: row.name.clone(), subtitle: String::new() };
        self.sidebar.data.toggle_pin(entry);
        self.sidebar_commit();
    }

    /// Закрепить/открепить альбом, открытый на экране «Альбом».
    pub fn toggle_pin_album(&mut self) {
        let Some(entry) = self.open_album_entry() else { return };
        self.sidebar.data.toggle_pin(entry);
        self.sidebar_commit();
    }

    /// Закрепить/открепить альбом фонотеки по индексу в `albums` (меню альбома на плитке).
    pub fn toggle_pin_album_at(&mut self, index: usize) {
        let Some(entry) = self.album_entry(index) else { return };
        self.sidebar.data.toggle_pin(entry);
        self.sidebar_commit();
    }

    pub fn is_album_pinned_at(&self, index: usize) -> bool {
        self.album_entry(index).is_some_and(|e| self.sidebar.data.is_pinned(&e.r))
    }

    pub fn is_track_pinned(&self, recording_id: i64) -> bool {
        self.sidebar.data.is_pinned(&SidebarRef::Track { recording_id })
    }

    pub fn is_playlist_pinned(&self, id: i64) -> bool {
        self.sidebar.data.is_pinned(&SidebarRef::Playlist { id })
    }

    pub fn is_album_pinned(&self) -> bool {
        self.open_album_entry().is_some_and(|e| self.sidebar.data.is_pinned(&e.r))
    }

    /// Открыть закреплённое по индексу в `pinned-items`.
    pub fn open_pinned(&mut self, index: usize) {
        let Some(e) = self.sidebar.data.pinned.get(index).cloned() else { return };
        self.open_entry(e);
    }

    /// Открыть «Недавнее» по индексу в `recent-items`.
    pub fn open_recent(&mut self, index: usize) {
        let Some(e) = self.sidebar.shown_recent.get(index).cloned() else { return };
        self.open_entry(e);
    }

    /// Снять закрепление по индексу в `pinned-items`.
    pub fn unpin(&mut self, index: usize) {
        self.sidebar.data.unpin(index);
        self.sidebar_commit();
    }

    fn open_entry(&mut self, e: Entry) {
        match e.r.clone() {
            SidebarRef::Playlist { id } => {
                let Ok(id) = i32::try_from(id) else { return };
                self.open_playlist(id);
                if let Some(ui) = self.ui() {
                    ui.set_page(11);
                }
            }
            SidebarRef::Album { title, artist } => {
                if let Some(index) = self.albums.iter().position(|a| a.title == title && a.artist == artist) {
                    self.open_album(index);
                }
            }
            SidebarRef::Release { .. } => {
                if let Some(album) = e.r.to_online() {
                    self.open_release(album.release, album.artist);
                }
            }
            SidebarRef::Track { recording_id } => {
                self.core.send(UiCommand::PlayRecording {
                    recording_id: RecordingId(recording_id),
                    candidate_id: None,
                    enqueue_mode: EnqueueMode::PlayNow,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pl(id: i64, title: &str) -> Entry {
        Entry { r: SidebarRef::Playlist { id }, title: title.into(), subtitle: String::new() }
    }

    fn album(title: &str, artist: &str) -> Entry {
        Entry {
            r: SidebarRef::Album { title: title.into(), artist: artist.into() },
            title: title.into(),
            subtitle: artist.into(),
        }
    }

    fn track(recording_id: i64) -> Entry {
        Entry { r: SidebarRef::Track { recording_id }, title: format!("t{recording_id}"), subtitle: "a".into() }
    }

    fn release(id: u64, kind: ReleaseKind, cover: Option<&str>) -> OnlineAlbum {
        OnlineAlbum {
            release: OnlineRelease {
                id,
                title: format!("r{id}"),
                kind,
                release_date: "2024-05-01".into(),
                cover_key: cover.map(|c| CoverKey(c.into())),
            },
            artist: "Artist".into(),
        }
    }

    #[test]
    fn json_round_trip_all_variants() {
        let rel = release(42, ReleaseKind::Compilation, Some("cover-key"));
        let data = SidebarData {
            pinned: vec![
                pl(7, "Mix"),
                album("Album", "Band"),
                Entry { r: SidebarRef::release(&rel), title: rel.release.title.clone(), subtitle: rel.artist.clone() },
                track(99),
            ],
            recent: vec![pl(3, "Old")],
            library_collapsed: true,
            pinned_collapsed: false,
        };
        let text = serde_json::to_string(&data).unwrap();
        let back: SidebarData = serde_json::from_str(&text).unwrap();
        assert_eq!(back, data);
        // Релиз восстанавливается полностью, включая тип и обложку.
        let restored = back.pinned[2].r.to_online().unwrap();
        assert_eq!(restored, rel);
    }

    #[test]
    fn release_kind_codes_round_trip() {
        for kind in [ReleaseKind::Album, ReleaseKind::Single, ReleaseKind::Ep, ReleaseKind::Compilation] {
            let album = release(1, kind, None);
            let back = SidebarRef::release(&album).to_online().unwrap();
            assert_eq!(back.release.kind, kind);
        }
    }

    #[test]
    fn missing_or_empty_json_gives_empty_lists() {
        let data: SidebarData = serde_json::from_str("{}").unwrap();
        assert_eq!(data, SidebarData::default());
        assert_eq!(load(Path::new("definitely/not/here/sidebar.json")), SidebarData::default());
    }

    #[test]
    fn toggle_pin_adds_then_removes() {
        let mut d = SidebarData::default();
        assert!(d.toggle_pin(pl(1, "A")));
        assert!(d.toggle_pin(pl(2, "B")));
        assert_eq!(d.pinned[0].r.same(&SidebarRef::Playlist { id: 2 }), true, "новое — в начале");
        assert!(d.is_pinned(&SidebarRef::Playlist { id: 1 }));
        assert!(!d.toggle_pin(pl(1, "A")));
        assert!(!d.is_pinned(&SidebarRef::Playlist { id: 1 }));
        assert_eq!(d.pinned.len(), 1);
        d.unpin(5);
        assert_eq!(d.pinned.len(), 1);
        d.unpin(0);
        assert!(d.pinned.is_empty());
    }

    #[test]
    fn release_pin_matches_by_id_not_by_title() {
        let mut d = SidebarData::default();
        let a = release(5, ReleaseKind::Album, None);
        d.toggle_pin(Entry { r: SidebarRef::release(&a), title: "x".into(), subtitle: String::new() });
        assert!(d.is_pinned(&SidebarRef::release(&release(5, ReleaseKind::Single, Some("c")))));
        assert!(!d.is_pinned(&SidebarRef::release(&release(6, ReleaseKind::Album, None))));
    }

    #[test]
    fn recent_dedupes_and_caps_at_three() {
        let mut d = SidebarData::default();
        d.touch_recent(pl(1, "A"));
        d.touch_recent(album("B", "x"));
        d.touch_recent(pl(2, "C"));
        d.touch_recent(pl(3, "D"));
        assert_eq!(d.recent.len(), 3);
        assert!(d.recent[0].r.same(&SidebarRef::Playlist { id: 3 }));
        // Повторное открытие переносит в начало, без дубля.
        d.touch_recent(album("B", "x"));
        assert_eq!(d.recent.len(), 3);
        assert!(d.recent[0].r.same(&SidebarRef::Album { title: "B".into(), artist: "x".into() }));
        assert!(!d.recent.iter().any(|e| e.r.same(&SidebarRef::Playlist { id: 1 })), "самый старый выпал");
    }

    #[test]
    fn shown_recent_fills_from_playlists() {
        let saved = vec![pl(1, "A")];
        let fallback = vec![pl(1, "A"), pl(2, "B"), pl(3, "C"), pl(4, "D")];
        let shown = shown_recent(&saved, fallback.into_iter());
        assert_eq!(shown.len(), 3);
        assert!(shown[0].r.same(&SidebarRef::Playlist { id: 1 }));
        assert!(shown[1].r.same(&SidebarRef::Playlist { id: 2 }));
        assert!(shown[2].r.same(&SidebarRef::Playlist { id: 3 }));
        // Сохранённые не трогаются: их не больше трёх, и они идут первыми.
        let saved = vec![pl(9, "Z"), pl(8, "Y"), pl(7, "X"), pl(6, "W")];
        assert_eq!(shown_recent(&saved, std::iter::empty()).len(), 3);
    }

    #[test]
    fn deleted_playlists_are_dropped_and_titles_synced() {
        let mut d = SidebarData {
            pinned: vec![pl(1, "Old name"), pl(2, "Gone")],
            recent: vec![pl(2, "Gone"), album("A", "B")],
            ..Default::default()
        };
        let changed = d.retain_playlists(|id| id != 2);
        assert!(changed);
        assert_eq!(d.pinned.len(), 1);
        assert_eq!(d.recent.len(), 1);
        d.sync_playlist_titles(|id| (id == 1).then(|| "New name".to_string()));
        assert_eq!(d.pinned[0].title, "New name");
        assert!(!d.retain_playlists(|_| true));
    }
}
