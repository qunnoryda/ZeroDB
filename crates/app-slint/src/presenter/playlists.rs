//! Плейлисты, импорт и отчёт сопоставления. Контракт — блок «Плейлисты и импорт» в `ui/app.slint`.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;

use core_model::i18n::{tr, trf, trn};
use core_model::*;
use std::time::Duration;

use slint::{ComponentHandle, Image, Model, ModelRc, Timer, TimerMode, VecModel};

use super::{Presenter, ROW_COVER_PX, SearchMeta, TILE_COVER_PX, format_duration, tracks_word};
use crate::artwork::Target;
use crate::{AppWindow, CoverSync, MatchOptionData, MatchRowData, PlaylistTileData, PlaylistTrackData};

/// Название для «Создать» без имени и для «Добавить в плейлист» → «новый».
const DEFAULT_NAME: &str = "Новый плейлист";
/// Текст ошибки ядра при отмене импорта (не показывается как ошибка).
const IMPORT_CANCELLED: &str = "Импорт отменён";
/// Сколько различных обложек показываем мозаикой на экране «Плейлист».
const MOSAIC_SLOTS: usize = 4;
/// Сколько доступна «Отменить» после удаления строки из плейлиста.
const UNDO_REMOVE_WINDOW: Duration = Duration::from_secs(8);
/// Сколько показывается сообщение в снекбаре (результат экспорта).
const NOTICE_WINDOW: Duration = Duration::from_secs(6);
/// Сколько плейлистов в разделе «Недавние плейлисты» на «Главной».
const HOME_RECENT_SLOTS: usize = 12;

/// Состояние плейлистов и импорта. Поля видны только презентеру.
pub(super) struct PlaylistState {
    pub(super) rows: Vec<PlaylistRow>,
    tiles: Rc<VecModel<PlaylistTileData>>,
    /// Плейлисты, открытые в этом сеансе (последний — первым); для «Недавних» на «Главной».
    opened_order: Vec<PlaylistId>,
    /// Порядок, в котором список прислало ядро (недавно изменённые — первыми): `rows` стоят с закреплёнными впереди.
    recency: Vec<PlaylistId>,
    /// Открытый плейлист (экран «Плейлист»).
    opened: Option<PlaylistId>,
    detail: Option<PlaylistRow>,
    items: Vec<PlaylistTrackRow>,
    tracks: Rc<VecModel<PlaylistTrackData>>,
    /// Прошлая запись с флагом `playing` в `tracks` (для точечного обновления).
    playing_rec: Option<i64>,
    /// Ключи слотов мозаики и сами слоты (`playlist-covers`).
    cover_keys: Vec<CoverKey>,
    covers: Rc<VecModel<Image>>,
    /// Ждём `Created` от «Создать плейлист»: тогда открываем его. Импорт и «Добавить» — нет.
    create_navigate: bool,
    /// Полный путь выбранного файла импорта (в `import-file` показывается только имя файла).
    import_path: String,
    import_job: Option<ImportJobId>,
    report: Option<ImportReport>,
    report_tab: i32,
    report_rows: Rc<VecModel<MatchRowData>>,
    /// Строка с раскрытой панелью «Другая копия»/«Найти» (одна за раз).
    expanded: Option<PlaylistItemId>,
    /// Варианты раскрытой строки; порядок совпадает с `options_model`.
    options: Vec<SearchRecordingRow>,
    options_model: Rc<VecModel<MatchOptionData>>,
    /// Строка «Только метаданные», для которой запрошен отчёт: после него открыть поиск.
    pending_find: Option<PlaylistItemId>,
    /// Убранные строки, ещё не отправленные ядру (доступна «Отменить»): индекс до удаления,
    /// строка и её данные в модели. Отправляются по таймеру, перед любой другой командой
    /// плейлистов и при выходе.
    pending_remove: Vec<(usize, PlaylistTrackRow, PlaylistTrackData)>,
    pending_remove_pid: Option<PlaylistId>,
    undo_timer: Timer,
    /// Скрывает сообщение снекбара (`playlist-notice`).
    notice_timer: Timer,
    /// Прокрутка списка по плейлистам (в пикселях от начала): экран пересоздаётся после
    /// «Сейчас играет» и при каждом открытии плейлиста.
    scroll: HashMap<PlaylistId, f32>,
    /// Плейлист, для которого идёт «Обновить информацию».
    refreshing: Option<PlaylistId>,
    /// Идущее «Скачать всё»: плейлист, готово, всего.
    downloading: Option<(PlaylistId, u32, u32)>,
    /// Плейлист лайков, для которого открыто «Добавить в Избранное?».
    fav_offer: Option<PlaylistId>,
    /// Открытый просмотр (по ссылке или из файла, ещё не в фонотеке): уйдём с экрана — удалится.
    pub(super) preview: Option<PlaylistId>,
}

impl PlaylistState {
    pub(super) fn new(ui: &AppWindow) -> Self {
        let state = Self {
            rows: Vec::new(),
            tiles: Rc::new(VecModel::default()),
            opened_order: Vec::new(),
            recency: Vec::new(),
            opened: None,
            detail: None,
            items: Vec::new(),
            tracks: Rc::new(VecModel::default()),
            playing_rec: None,
            cover_keys: Vec::new(),
            covers: Rc::new(VecModel::default()),
            create_navigate: false,
            import_path: String::new(),
            import_job: None,
            report: None,
            report_tab: 1,
            report_rows: Rc::new(VecModel::default()),
            expanded: None,
            options: Vec::new(),
            options_model: Rc::new(VecModel::default()),
            pending_find: None,
            pending_remove: Vec::new(),
            pending_remove_pid: None,
            undo_timer: Timer::default(),
            notice_timer: Timer::default(),
            scroll: HashMap::new(),
            refreshing: None,
            downloading: None,
            fav_offer: None,
            preview: None,
        };
        ui.set_playlists(ModelRc::from(state.tiles.clone()));
        ui.set_playlist_tracks(ModelRc::from(state.tracks.clone()));
        ui.set_playlist_covers(ModelRc::from(state.covers.clone()));
        ui.set_report_rows(ModelRc::from(state.report_rows.clone()));
        ui.set_match_options(ModelRc::from(state.options_model.clone()));
        state
    }
}

impl Presenter {
    /// Предложить добавить импортированные лайки (`count` треков) в «Избранное».
    pub(super) fn offer_favorites(&mut self, ui: &AppWindow, playlist_id: PlaylistId, count: u32) {
        self.playlists.fav_offer = Some(playlist_id);
        let n = trn(count as i64, "{n} трек", "{n} трека", "{n} треков");
        ui.set_fav_offer_text(
            trf("Похоже, это ваши лайки из другого сервиса ({}). Добавить их в «Избранное» ZeroDB? Треки без копии для воспроизведения пропустятся.", &[&n]).into(),
        );
        ui.set_fav_offer_open(true);
    }

    /// Ответ на «Добавить в Избранное?».
    pub fn fav_offer_answer(&mut self, yes: bool) {
        let Some(playlist_id) = self.playlists.fav_offer.take() else { return };
        if yes {
            self.core.send(UiCommand::Playlist(PlaylistCommand::AddToFavorites { playlist_id }));
        }
    }

    // ================================================================= события ядра

    pub(super) fn apply_playlist(&mut self, ui: &AppWindow, event: PlaylistEvent) {
        match event {
            PlaylistEvent::List { rows } => {
                let names: Vec<String> = rows.iter().map(|r| r.name.clone()).collect();
                self.set_playlist_rows(rows);
                self.mix_saved_check(ui, &names);
            }
            PlaylistEvent::Created { playlist_id } => {
                // Импорт тоже шлёт `Created`: открываем только плейлист, созданный кнопкой «Создать».
                if std::mem::take(&mut self.playlists.create_navigate) {
                    self.select_playlist(ui, playlist_id);
                    ui.set_page(11);
                }
            }
            PlaylistEvent::PreviewOpened { playlist_id } => self.preview_opened(ui, playlist_id),
            PlaylistEvent::Detail { playlist, items } => {
                if self.playlists.opened == Some(playlist.id) {
                    self.set_playlist_detail(ui, playlist, items);
                }
            }
            PlaylistEvent::Deleted { playlist_id } => {
                if self.playlists.opened == Some(playlist_id) {
                    self.clear_playlist_detail(ui);
                }
            }
            PlaylistEvent::ImportStarted { job_id, total, .. } => {
                self.playlists.import_job = Some(job_id);
                ui.set_import_total(total as i32);
            }
            PlaylistEvent::ImportProgress { job_id, processed, total, found, doubtful, not_found } => {
                if self.playlists.import_job == Some(job_id) {
                    ui.set_import_processed(processed as i32);
                    ui.set_import_total(total as i32);
                    ui.set_import_found(found as i32);
                    ui.set_import_doubtful(doubtful as i32);
                    ui.set_import_not_found(not_found as i32);
                }
            }
            PlaylistEvent::ImportFinished { report, .. } => {
                self.playlists.import_job = None;
                ui.set_import_open(false);
                ui.set_import_step(0);
                ui.set_import_file("".into());
                let id = report.playlist_id;
                // файл лайков (Exportify «Liked Songs» и т. п.): предложить «Избранное»
                let found = report.found + report.doubtful;
                let likes = looks_like_likes(&report.playlist_name) || looks_like_likes(&self.playlists.import_path);
                let total = report.total;
                self.preview_loaded(ui, id, None);
                if self.playlists.opened == Some(id) {
                    self.show_playlist_notice(ui, trf("Найдено {} из {}", &[&found.to_string(), &total.to_string()]));
                }
                if likes && found > 0 {
                    self.offer_favorites(ui, id, found);
                }
            }
            PlaylistEvent::ImportFailed { message, .. } => {
                self.playlists.import_job = None;
                ui.set_import_step(0);
                if let Some(id) = self.playlists.preview.filter(|_| ui.get_playlist_loading()) {
                    let error = (message != IMPORT_CANCELLED).then(|| trf("Не получилось: {}", &[&message]));
                    self.preview_loaded(ui, id, error);
                }
                if message == IMPORT_CANCELLED {
                    ui.set_import_open(false);
                } else {
                    ui.set_import_error(message.into());
                }
            }
            PlaylistEvent::Report { report } => {
                let find = self.playlists.pending_find.take();
                self.show_report(ui, report, find);
                ui.set_page(12);
            }
            PlaylistEvent::ReportRowUpdated { playlist_id, row } => self.report_row_updated(ui, playlist_id, *row),
            PlaylistEvent::Exported { path, written, skipped, .. } => {
                let file = Path::new(&path).file_name().map_or(path.clone(), |f| f.to_string_lossy().into_owned());
                let mut text = trf("Сохранено в {}: {}", &[&file, &tracks_word(written as usize)]);
                if skipped > 0 {
                    text.push_str(&trf(", без локального файла пропущено: {}", &[&skipped]));
                }
                self.show_playlist_notice(ui, text);
            }
            PlaylistEvent::AddedToFavorites { added, total, .. } => {
                let text = if total == 0 {
                    tr("Нечего добавить: у треков нет копий для воспроизведения")
                } else if added == 0 {
                    tr("Эти треки уже в «Избранном»")
                } else {
                    trn(added as i64, "В «Избранное» добавлен {n} трек", "В «Избранное» добавлено {n} трека", "В «Избранное» добавлено {n} треков")
                };
                self.show_playlist_notice(ui, text);
            }
            PlaylistEvent::DownloadAllQueued { queued, already, .. } => {
                // Ход загрузки виден на кнопке; сообщение — только если качать нечего.
                let text = match (queued, already) {
                    (0, 0) => Some(tr("Нечего скачивать")),
                    (0, _) => Some(tr("Все треки уже сохранены")),
                    _ => None,
                };
                if let Some(text) = text {
                    self.show_playlist_notice(ui, text);
                }
            }
            PlaylistEvent::DownloadProgress { playlist_id, done, failed, total, running, downloaded } => {
                self.playlists.downloading = running.then_some((playlist_id, done, total));
                if self.playlists.opened == Some(playlist_id) {
                    ui.set_playlist_downloading(running);
                    ui.set_playlist_download_done(done as i32);
                    ui.set_playlist_download_total(total as i32);
                    self.mark_downloaded(&downloaded);
                    if !running && total > 0 && done == total {
                        let mut text = trf("Скачано: {}", &[&tracks_word((done - failed) as usize)]);
                        if failed > 0 {
                            text.push_str(&trf(" · не удалось: {}", &[&failed]));
                        }
                        self.show_playlist_notice(ui, text);
                    }
                }
            }
            PlaylistEvent::RefreshProgress { playlist_id, done, total, cancelled } => {
                let running = !cancelled && done < total;
                self.playlists.refreshing = running.then_some(playlist_id);
                if self.playlists.opened == Some(playlist_id) {
                    ui.set_playlist_refreshing(running);
                    ui.set_playlist_refresh_done(done as i32);
                    ui.set_playlist_refresh_total(total as i32);
                    if !running && !cancelled && total > 0 {
                        self.show_playlist_notice(ui, trf("Информация обновлена: {}", &[&tracks_word(total as usize)]));
                    }
                }
            }
            PlaylistEvent::MatchOptions { item_id, rows, done } => {
                if self.playlists.expanded == Some(item_id) {
                    // Выдача приходит порциями по провайдерам: строка с тем же recording_id заменяется.
                    for row in rows {
                        match self.playlists.options.iter().position(|r| r.recording_id == row.recording_id) {
                            Some(pos) => self.playlists.options[pos] = row,
                            None => self.playlists.options.push(row),
                        }
                    }
                    self.refresh_options();
                    ui.set_match_searching(!done);
                }
            }
        }
    }

    /// Смена текущего трека: флаг «играет» в строках открытого плейлиста.
    pub(super) fn refresh_playlist_playing(&mut self) {
        let prev = self.playlists.playing_rec;
        let curr = self.active_recording.map(|r| r.0);
        if prev == curr {
            return;
        }
        self.playlists.playing_rec = curr;
        let model = &self.playlists.tracks;
        for (i, item) in self.playlists.items.iter().enumerate() {
            let id = item.recording_id.0;
            let playing = if Some(id) == curr {
                true
            } else if Some(id) == prev {
                false
            } else {
                continue;
            };
            if let Some(mut d) = model.row_data(i)
                && d.playing != playing
            {
                d.playing = playing;
                model.set_row_data(i, d);
            }
        }
    }

    /// Ядро обновило обложку записи: строки открытого плейлиста и мозаика.
    pub(super) fn playlist_cover_updated(&mut self, recording_id: RecordingId, key: &CoverKey) {
        let changed: Vec<usize> = self
            .playlists
            .items
            .iter()
            .enumerate()
            .filter(|(_, t)| t.recording_id == recording_id)
            .map(|(i, _)| i)
            .collect();
        if changed.is_empty() {
            return;
        }
        for &i in &changed {
            self.playlists.items[i].cover_key = Some(key.clone());
            // Как в reload_cover: снять старую миниатюру и запросить новую.
            self.artwork.forget_targets(|t| *t == Target::PlaylistTrack(i));
            self.set_target_image(Target::PlaylistTrack(i), None);
            self.request_playlist_track_cover(i as i32);
        }
        self.refresh_playlist_covers();
    }

    // ================================================================= списки

    fn set_playlist_rows(&mut self, rows: Vec<PlaylistRow>) {
        self.playlists.recency = rows.iter().map(|r| r.id).collect();
        self.pins_sync(&rows);
        self.playlists.rows = rows;
        self.arrange_playlists();
        self.refresh_recent();
    }

    /// Порядок плиток: сначала закреплённые (последний закреплённый — первым), дальше — как прислало ядро.
    pub(super) fn arrange_playlists(&mut self) {
        self.artwork.forget_targets(|t| matches!(t, Target::PlaylistTile(_)));
        let mut rows = std::mem::take(&mut self.playlists.rows);
        let recency = &self.playlists.recency;
        rows.sort_by_key(|r| (self.pins.position(r.id.0), recency.iter().position(|id| *id == r.id)));
        let data: Vec<PlaylistTileData> =
            rows.iter().map(|r| PlaylistTileData { pinned: self.pins.is_pinned(r.id.0), ..playlist_tile(r) }).collect();
        self.playlists.tiles.set_vec(data);
        self.playlists.rows = rows;
    }

    /// «Недавние» на «Главной»: открытые в этом сеансе, затем недавно изменённые (порядок `List`).
    fn refresh_recent(&mut self) {
        let rows = &self.playlists.rows;
        self.playlists.opened_order.retain(|id| rows.iter().any(|r| r.id == *id));
        let mut ids: Vec<PlaylistId> = Vec::new();
        for id in self.playlists.opened_order.iter().chain(&self.playlists.recency).copied() {
            if ids.len() == HOME_RECENT_SLOTS {
                break;
            }
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        let home: Vec<(PlaylistId, String, String, Option<CoverKey>)> = ids
            .iter()
            .filter_map(|id| rows.iter().find(|r| r.id == *id))
            .map(|r| (r.id, r.name.clone(), playlist_meta(r), r.cover_key.clone()))
            .collect();
        self.set_home_playlists(home);
    }

    pub fn request_playlist_cover(&mut self, index: i32) {
        let Some(ui) = self.ui() else { return };
        if ui.get_page() != 10 {
            self.hidden_cover_asks = true;
            return;
        }
        let Ok(index) = usize::try_from(index) else { return };
        if self.playlists.tiles.row_data(index).is_some_and(|d| d.has_cover) {
            return;
        }
        if let Some(key) = self.playlists.rows.get(index).and_then(|r| r.cover_key.clone())
            && let Some((img, _)) = self.request(&key, TILE_COVER_PX, Target::PlaylistTile(index))
        {
            self.set_target_image(Target::PlaylistTile(index), Some(img));
        }
    }

    pub fn request_playlist_track_cover(&mut self, index: i32) {
        let Ok(index) = usize::try_from(index) else { return };
        if self.playlists.tracks.row_data(index).is_some_and(|d| d.has_cover) {
            return;
        }
        if let Some(key) = self.playlists.items.get(index).and_then(|t| t.cover_key.clone())
            && let Some((img, _)) = self.request(&key, ROW_COVER_PX, Target::PlaylistTrack(index))
        {
            self.set_target_image(Target::PlaylistTrack(index), Some(img));
        }
    }

    /// Ключ обложки для плитки, строки или слота мозаики (вызывается из `target_key`).
    pub(super) fn playlist_target_key(&self, t: Target) -> Option<CoverKey> {
        match t {
            Target::PlaylistTile(i) => self.playlists.rows.get(i)?.cover_key.clone(),
            Target::PlaylistTrack(i) => self.playlists.items.get(i)?.cover_key.clone(),
            Target::PlaylistCover(i) => self.playlists.cover_keys.get(i).cloned(),
            _ => None,
        }
    }

    /// Картинка плитки, строки или слота мозаики (вызывается из `set_target_image`).
    pub(super) fn set_playlist_image(&mut self, t: Target, img: Image, has: bool) {
        match t {
            Target::PlaylistTile(i) => {
                if let Some(mut d) = self.playlists.tiles.row_data(i) {
                    d.cover = img;
                    d.has_cover = has;
                    self.playlists.tiles.set_row_data(i, d);
                }
            }
            Target::PlaylistTrack(i) => {
                if let Some(mut d) = self.playlists.tracks.row_data(i) {
                    d.cover = img;
                    d.has_cover = has;
                    self.playlists.tracks.set_row_data(i, d);
                }
            }
            Target::PlaylistCover(i) if i < self.playlists.covers.row_count() => self.playlists.covers.set_row_data(i, img),
            _ => {}
        }
    }

    pub fn open_playlist(&mut self, id: i32) {
        let Some(ui) = self.ui() else { return };
        self.select_playlist(&ui, PlaylistId(i64::from(id)));
    }

    /// Открыть плейлист: сбрасывает прежнее содержимое, если открывается другой, и запрашивает `Detail`.
    fn select_playlist(&mut self, ui: &AppWindow, id: PlaylistId) {
        if self.playlists.preview.is_some_and(|p| p != id) {
            self.discard_preview(ui);
        }
        if self.playlists.opened != Some(id) {
            self.clear_playlist_detail(ui);
        }
        self.playlists.opened = Some(id);
        ui.set_playlist_scroll(self.playlists.scroll.get(&id).copied().unwrap_or(0.0));
        let refreshing = self.playlists.refreshing == Some(id);
        ui.set_playlist_refreshing(refreshing);
        if !refreshing {
            ui.set_playlist_refresh_done(0);
            ui.set_playlist_refresh_total(0);
        }
        let (downloading, done, total) = match self.playlists.downloading {
            Some((pid, done, total)) if pid == id => (true, done, total),
            _ => (false, 0, 0),
        };
        ui.set_playlist_downloading(downloading);
        ui.set_playlist_download_done(done as i32);
        ui.set_playlist_download_total(total as i32);
        // просмотр в «Недавние» не попадает (пока его не добавили в фонотеку)
        if self.playlists.preview != Some(id) {
            self.touch_recent_playlist(id);
        }
        ui.set_playlist_id(id.0 as i32);
        self.send_playlist(PlaylistCommand::Open { playlist_id: id });
    }

    fn set_playlist_detail(&mut self, ui: &AppWindow, playlist: PlaylistRow, mut items: Vec<PlaylistTrackRow>) {
        ui.set_playlist_preview(playlist.preview);
        if !playlist.preview && self.playlists.preview == Some(playlist.id) {
            self.playlists.preview = None;
        }
        if self.playlists.pending_remove_pid == Some(playlist.id) {
            let hidden: Vec<PlaylistItemId> = self.playlists.pending_remove.iter().map(|(_, r, _)| r.item_id).collect();
            items.retain(|t| !hidden.contains(&t.item_id));
        }
        ui.set_playlist_name(playlist.name.clone().into());
        ui.set_playlist_meta(playlist_meta(&playlist).into());
        ui.set_playlist_imported(playlist.kind == PlaylistKind::Imported);
        ui.set_playlist_review_count(playlist.doubtful_count as i32);
        self.artwork.forget_targets(|t| matches!(t, Target::PlaylistTrack(_)));
        let active = self.active_recording;
        let same_playlist = self.playlists.detail.as_ref().is_some_and(|d| d.id == playlist.id);
        let new_playing = active.map(|r| r.0);
        if same_playlist {
            // Тот же плейлист пришёл заново: обновляем модель поточечно без set_vec,
            // чтобы список не мигал и не дёргал скролл.
            let old_playing = self.playlists.playing_rec;
            let old_keys: Vec<(&PlaylistTrackRow, bool)> =
                self.playlists.items.iter().map(|t| (t, Some(t.recording_id.0) == old_playing)).collect();
            let new_keys: Vec<(&PlaylistTrackRow, bool)> =
                items.iter().map(|t| (t, Some(t.recording_id.0) == new_playing)).collect();
            let diff = diff_rows(&old_keys, &new_keys);
            let model_len = self.playlists.tracks.row_count();
            if !diff.update.is_empty() || diff.truncate_to < model_len || diff.push_from < items.len() {
                self.artwork.forget_targets(|t| match t {
                    Target::PlaylistTrack(i) => *i >= diff.truncate_to || diff.update.binary_search(i).is_ok(),
                    _ => false,
                });
                let mut needed: HashSet<PlaylistItemId> = HashSet::new();
                for &i in &diff.update {
                    needed.insert(items[i].item_id);
                }
                for t in &items[diff.push_from..] {
                    needed.insert(t.item_id);
                }
                let mut kept: HashMap<PlaylistItemId, (RecordingId, CoverKey, Image)> = HashMap::new();
                for (i, old) in self.playlists.items.iter().enumerate() {
                    if !needed.contains(&old.item_id) {
                        continue;
                    }
                    if let (Some(key), Some(d)) = (old.cover_key.clone(), self.playlists.tracks.row_data(i))
                        && d.has_cover
                    {
                        kept.insert(old.item_id, (old.recording_id, key, d.cover));
                    }
                }
                let mut reused: Vec<usize> = Vec::new();
                let build_row =
                    |t: &PlaylistTrackRow, kept: &mut HashMap<PlaylistItemId, (RecordingId, CoverKey, Image)>| {
                        let mut d = playlist_track_data(t, active);
                        if let Some((rec, key, img)) = kept.remove(&t.item_id)
                            && rec == t.recording_id
                            && t.cover_key.as_ref() == Some(&key)
                        {
                            d.cover = img;
                            d.has_cover = true;
                        }
                        d
                    };
                for &i in &diff.update {
                    let d = build_row(&items[i], &mut kept);
                    if d.has_cover {
                        reused.push(i);
                    }
                    self.playlists.tracks.set_row_data(i, d);
                }
                for i in (diff.truncate_to..model_len).rev() {
                    self.playlists.tracks.remove(i);
                }
                for (offset, t) in items[diff.push_from..].iter().enumerate() {
                    let d = build_row(t, &mut kept);
                    if d.has_cover {
                        reused.push(diff.push_from + offset);
                    }
                    self.playlists.tracks.push(d);
                }
                self.playlists.items = items;
                self.playlists.playing_rec = new_playing;
                self.playlists.detail = Some(playlist);
                // Оставленные миниатюры снова привязываем к кешу обложек (вытеснение, обновления).
                for i in reused {
                    if let Some(key) = self.playlists.items.get(i).and_then(|t| t.cover_key.clone()) {
                        let _ = self.request(&key, ROW_COVER_PX, Target::PlaylistTrack(i));
                    }
                }
            } else {
                self.playlists.items = items;
                self.playlists.playing_rec = new_playing;
                self.playlists.detail = Some(playlist);
            }
        } else {
            self.artwork.forget_targets(|t| matches!(t, Target::PlaylistTrack(_)));
            let data: Vec<PlaylistTrackData> = items.iter().map(|t| playlist_track_data(t, active)).collect();
            self.playlists.tracks.set_vec(data);
            self.playlists.items = items;
            self.playlists.playing_rec = new_playing;
            self.playlists.detail = Some(playlist);
        }
        self.refresh_playlist_covers();
    }

    /// Значок «скачан» у строк, чьи копии стали готовы.
    fn mark_downloaded(&mut self, candidates: &[CandidateId]) {
        if candidates.is_empty() {
            return;
        }
        let ready: HashSet<CandidateId> = candidates.iter().copied().collect();
        for (i, item) in self.playlists.items.iter_mut().enumerate() {
            let Some(c) = item.candidate_id else { continue };
            if item.source.is_none()
                || matches!(item.badge, AvailabilityBadge::CachedReady | AvailabilityBadge::PinnedOffline)
                || !ready.contains(&c)
            {
                continue;
            }
            item.badge = AvailabilityBadge::CachedReady;
            if let Some(mut d) = self.playlists.tracks.row_data(i)
                && (!d.downloaded || d.availability != 1)
            {
                d.downloaded = true;
                d.availability = 1;
                self.playlists.tracks.set_row_data(i, d);
            }
        }
    }

    /// Мозаика: до четырёх различных обложек среди строк, по порядку плейлиста.
    fn refresh_playlist_covers(&mut self) {
        let mut keys: Vec<CoverKey> = Vec::new();
        for key in self.playlists.items.iter().filter_map(|t| t.cover_key.as_ref()) {
            if keys.len() == MOSAIC_SLOTS {
                break;
            }
            if !keys.contains(key) {
                keys.push(key.clone());
            }
        }
        if keys == self.playlists.cover_keys && self.playlists.covers.row_count() == keys.len() {
            return;
        }
        self.artwork.forget_targets(|t| matches!(t, Target::PlaylistCover(_)));
        self.playlists.covers.set_vec(vec![Image::default(); keys.len()]);
        self.playlists.cover_keys = keys.clone();
        for (slot, key) in keys.iter().enumerate() {
            if let Some((img, _)) = self.request(key, TILE_COVER_PX, Target::PlaylistCover(slot)) {
                self.set_target_image(Target::PlaylistCover(slot), Some(img));
            }
        }
    }

    fn clear_playlist_detail(&mut self, ui: &AppWindow) {
        self.commit_playlist_removal();
        self.artwork.forget_targets(|t| matches!(t, Target::PlaylistTrack(_) | Target::PlaylistCover(_)));
        self.playlists.opened = None;
        self.playlists.detail = None;
        self.playlists.items.clear();
        self.playlists.tracks.set_vec(Vec::new());
        self.playlists.playing_rec = None;
        self.playlists.cover_keys.clear();
        self.playlists.covers.set_vec(Vec::new());
        self.playlists.pending_find = None;
        ui.set_playlist_id(-1);
        ui.set_playlist_name("".into());
        ui.set_playlist_meta("".into());
        ui.set_playlist_imported(false);
        ui.set_playlist_review_count(0);
    }

    pub fn create_playlist(&mut self, name: String) {
        let name = name.trim();
        let name = if name.is_empty() { DEFAULT_NAME.to_string() } else { name.to_string() };
        self.playlists.create_navigate = true;
        self.send_playlist(PlaylistCommand::Create { name, recordings: Vec::new() });
    }

    pub fn rename_playlist(&mut self, id: i32, name: String) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        self.send_playlist(PlaylistCommand::Rename { playlist_id: PlaylistId(i64::from(id)), name: name.to_string() });
    }

    pub fn delete_playlist(&mut self, id: i32) {
        self.send_playlist(PlaylistCommand::Delete { playlist_id: PlaylistId(i64::from(id)) });
    }

    pub fn play_playlist(&mut self, shuffle: bool) {
        if let Some(pid) = self.playlists.opened {
            self.send_playlist(PlaylistCommand::Play { playlist_id: pid, start_item: None, shuffle });
        }
    }

    /// «Играть» / «Перемешать» по id плейлиста (меню плитки на экранах «Плейлисты» и «Главная»).
    pub fn play_playlist_id(&mut self, id: i32, shuffle: bool) {
        self.send_playlist(PlaylistCommand::Play { playlist_id: PlaylistId(i64::from(id)), start_item: None, shuffle });
    }

    pub fn play_playlist_item(&mut self, index: i32) {
        let (Some(pid), Some(item)) = (self.playlists.opened, self.item_at(index)) else { return };
        self.send_playlist(PlaylistCommand::Play { playlist_id: pid, start_item: Some(item.item_id), shuffle: false });
    }

    /// Убрать строку: сразу из списка, ядру — через `UNDO_REMOVE_WINDOW` (пока можно «Отменить»).
    pub fn remove_playlist_item(&mut self, index: i32) {
        let Some(ui) = self.ui() else { return };
        let (Some(pid), Ok(i)) = (self.playlists.opened, usize::try_from(index)) else { return };
        if i >= self.playlists.items.len() {
            return;
        }
        if self.playlists.pending_remove_pid != Some(pid) {
            self.commit_playlist_removal();
        }
        let row = self.playlists.items.remove(i);
        let data = self.playlists.tracks.row_data(i).unwrap_or_else(|| playlist_track_data(&row, self.active_recording));
        self.playlists.tracks.remove(i);
        self.artwork.forget_targets(|t| matches!(t, Target::PlaylistTrack(_)));
        self.playlists.pending_remove.push((i, row, data));
        self.playlists.pending_remove_pid = Some(pid);
        ui.set_playlist_undo_count(self.playlists.pending_remove.len() as i32);
        self.playlists.undo_timer.start(TimerMode::SingleShot, UNDO_REMOVE_WINDOW, || {
            crate::with_presenter(|p| p.commit_playlist_removal());
        });
        self.refresh_playlist_covers();
    }

    /// «Отменить» (кнопка снекбара или Ctrl+Z): вернуть убранные строки на прежние места.
    pub fn undo_playlist_removal(&mut self) {
        self.playlists.undo_timer.stop();
        let pending = std::mem::take(&mut self.playlists.pending_remove);
        let pid = self.playlists.pending_remove_pid.take();
        if let Some(ui) = self.ui() {
            ui.set_playlist_undo_count(0);
        }
        if pending.is_empty() || pid != self.playlists.opened {
            return;
        }
        for (i, row, mut data) in pending.into_iter().rev() {
            let at = i.min(self.playlists.items.len());
            data.playing = Some(row.recording_id) == self.active_recording;
            self.playlists.items.insert(at, row);
            self.playlists.tracks.insert(at, data);
        }
        self.artwork.forget_targets(|t| matches!(t, Target::PlaylistTrack(_)));
        self.refresh_playlist_covers();
    }

    /// «Обновить информацию» открытого плейлиста; во время обновления — остановить.
    pub fn refresh_playlist(&mut self) {
        if let Some(pid) = self.playlists.opened {
            self.send_playlist(PlaylistCommand::RefreshMetadata { playlist_id: pid });
        }
    }

    /// Прокрутка списка открытого плейлиста (запоминается до следующего открытия экрана).
    pub fn playlist_scrolled(&mut self, y: f32) {
        let Some(pid) = self.playlists.opened else { return };
        let y = y.max(0.0);
        self.playlists.scroll.insert(pid, y);
        if let Some(ui) = self.ui() {
            ui.set_playlist_scroll(y);
        }
    }

    /// «Скачать всё»: закрепить офлайн сетевые копии плейлиста; итог придёт `DownloadAllQueued`.
    pub fn download_all_playlist(&mut self, id: i32) {
        self.send_playlist(PlaylistCommand::DownloadAll { playlist_id: PlaylistId(i64::from(id)) });
    }

    /// Сохранить плейлист в M3U8 (путь выбран в диалоге).
    pub fn export_playlist(&mut self, id: i32, path: String) {
        self.send_playlist(PlaylistCommand::ExportM3u { playlist_id: PlaylistId(i64::from(id)), path });
    }

    fn touch_recent_playlist(&mut self, id: PlaylistId) {
        self.playlists.opened_order.retain(|x| *x != id);
        self.playlists.opened_order.insert(0, id);
        self.refresh_recent();
    }

    // ================================================================= просмотр

    /// Ядро открыло просмотр (по ссылке или из файла): сразу на его экран, треки догрузятся.
    fn preview_opened(&mut self, ui: &AppWindow, id: PlaylistId) {
        if self.playlists.preview.is_some_and(|p| p != id) {
            self.discard_preview(ui);
        }
        self.playlists.preview = Some(id);
        ui.set_playlist_loading(true);
        ui.set_playlist_load_error("".into());
        ui.set_playlist_preview(true);
        // окна импорта (ссылка, файл) больше не нужны: ход загрузки виден на экране плейлиста
        ui.set_svc_import_open(false);
        ui.set_svc_import_link("".into());
        ui.set_import_open(false);
        ui.set_import_step(0);
        ui.set_import_file("".into());
        self.select_playlist(ui, id);
        ui.set_page(11);
    }

    /// Загрузка просмотра закончилась (`error` — не получилось).
    pub(super) fn preview_loaded(&mut self, ui: &AppWindow, id: PlaylistId, error: Option<String>) {
        if self.playlists.opened == Some(id) {
            ui.set_playlist_loading(false);
            ui.set_playlist_load_error(error.unwrap_or_default().into());
        }
    }

    /// Открытый просмотр, ждущий треков из сервиса (`AdapterImport` не знает плейлиста до `Done`).
    pub(super) fn loading_preview(&self, ui: &AppWindow) -> Option<PlaylistId> {
        self.playlists.preview.filter(|_| ui.get_playlist_loading())
    }

    /// Ушли с просмотра, не добавив его: ядро его удаляет.
    fn discard_preview(&mut self, ui: &AppWindow) {
        let Some(id) = self.playlists.preview.take() else { return };
        self.send_playlist(PlaylistCommand::DiscardPreview { playlist_id: id });
        if self.playlists.opened == Some(id) {
            self.clear_playlist_detail(ui);
        }
        self.playlists.scroll.remove(&id);
        ui.set_playlist_preview(false);
        ui.set_playlist_loading(false);
        ui.set_playlist_load_error("".into());
    }

    /// Сменился экран: с просмотра ушли (кроме «Сейчас играет», настроек и отчёта импорта) — удалить.
    pub fn page_changed(&mut self, page: i32) {
        let Some(ui) = self.ui() else { return };
        if self.playlists.preview.is_some() && !matches!(page, 4 | 5 | 11 | 12) {
            self.discard_preview(&ui);
        }
        // Скрытые экраны пропускали запросы обложек — при возврате будим таймеры один раз.
        if matches!(page, 13 | 6 | 10) && self.hidden_cover_asks {
            self.hidden_cover_asks = false;
            let epoch = ui.global::<CoverSync>().get_epoch();
            ui.global::<CoverSync>().set_epoch(epoch.wrapping_add(1));
        }
    }

    /// «Добавить в фонотеку».
    pub fn keep_preview_playlist(&mut self) {
        let Some(ui) = self.ui() else { return };
        let Some(id) = self.playlists.preview.take() else { return };
        self.send_playlist(PlaylistCommand::KeepPreview { playlist_id: id });
        ui.set_playlist_preview(false);
        self.touch_recent_playlist(id);
        let name = ui.get_playlist_name().to_string();
        self.show_playlist_notice(&ui, trf("«{}» добавлен в фонотеку", &[&name]));
    }

    /// Сообщение в снекбаре экрана «Плейлист» на несколько секунд.
    pub(super) fn show_playlist_notice(&mut self, ui: &AppWindow, text: String) {
        ui.set_playlist_notice(text.into());
        let weak = ui.as_weak();
        self.playlists.notice_timer.start(TimerMode::SingleShot, NOTICE_WINDOW, move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_playlist_notice("".into());
            }
        });
    }

    /// Отправить ядру убранные строки (окно «Отменить» закрылось).
    pub fn commit_playlist_removal(&mut self) {
        self.playlists.undo_timer.stop();
        let pending = std::mem::take(&mut self.playlists.pending_remove);
        let pid = self.playlists.pending_remove_pid.take();
        if let Some(ui) = self.ui() {
            ui.set_playlist_undo_count(0);
        }
        if let (Some(pid), false) = (pid, pending.is_empty()) {
            let item_ids = pending.into_iter().map(|(_, row, _)| row.item_id).collect();
            self.core.send(UiCommand::Playlist(PlaylistCommand::RemoveItems { playlist_id: pid, item_ids }));
        }
    }

    pub fn move_playlist_item(&mut self, from: i32, to: i32) {
        let (Some(pid), Some(item), Ok(new_index)) = (self.playlists.opened, self.item_at(from), usize::try_from(to)) else {
            return;
        };
        self.send_playlist(PlaylistCommand::MoveItem { playlist_id: pid, item_id: item.item_id, new_index });
    }

    /// Строка «Только метаданные» без копии: отчёт импорта, вкладка «Не найдено», поиск по строке.
    pub fn playlist_find(&mut self, index: i32) {
        let Some(item) = self.item_at(index) else { return };
        if item.candidate_id.is_some() {
            return;
        }
        let item_id = item.item_id;
        let Some(pid) = self.playlists.opened else { return };
        self.playlists.pending_find = Some(item_id);
        self.send_playlist(PlaylistCommand::GetImportReport { playlist_id: pid });
    }

    /// Добавление записи (меню «Добавить в плейлист»). `pid = -1` — новый плейлист, без перехода.
    pub fn add_to_playlist(&mut self, recording_id: i32, pid: i32) {
        self.add_recordings_to(RecordingId(i64::from(recording_id)), None, pid);
    }

    /// Добавление строки выдачи поиска: запись или конкретная копия (заголовки игнорируются).
    pub fn add_search_to_playlist(&mut self, index: i32, pid: i32) {
        let Ok(index) = usize::try_from(index) else { return };
        let (recording, candidate) = match self.search_meta.get(index) {
            Some(SearchMeta::Record { recording, .. }) => (*recording, None),
            Some(SearchMeta::Copy { recording, candidate }) => (*recording, Some(*candidate)),
            _ => return,
        };
        self.add_recordings_to(recording, candidate, pid);
    }

    fn add_recordings_to(&mut self, recording: RecordingId, candidate: Option<CandidateId>, pid: i32) {
        let recordings = vec![(recording, candidate)];
        let cmd = if pid >= 0 {
            PlaylistCommand::AddRecordings { playlist_id: PlaylistId(i64::from(pid)), recordings }
        } else {
            PlaylistCommand::Create { name: DEFAULT_NAME.to_string(), recordings }
        };
        self.send_playlist(cmd);
    }

    // ================================================================= импорт

    /// Файл выбран в диалоге (main.rs): путь и название по имени файла.
    pub fn import_file_chosen(&mut self, path: String) {
        let Some(ui) = self.ui() else { return };
        let name = Path::new(&path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let file_name = Path::new(&path).file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        ui.set_import_file(file_name.into());
        self.playlists.import_path = path;
        ui.set_import_name(name.into());
        ui.set_import_error("".into());
    }

    pub fn import_start(&mut self) {
        let Some(ui) = self.ui() else { return };
        let path = self.playlists.import_path.clone();
        if path.is_empty() || ui.get_import_file().is_empty() {
            return;
        }
        let name = ui.get_import_name().trim().to_string();
        ui.set_import_step(1);
        ui.set_import_error("".into());
        ui.set_import_processed(0);
        ui.set_import_total(0);
        ui.set_import_found(0);
        ui.set_import_doubtful(0);
        ui.set_import_not_found(0);
        self.playlists.import_job = None;
        let name = (!name.is_empty()).then_some(name);
        self.send_playlist(PlaylistCommand::ImportFile { path, name });
    }

    pub fn import_cancel(&mut self) {
        if let Some(job_id) = self.playlists.import_job.take() {
            self.send_playlist(PlaylistCommand::CancelImport { job_id });
        }
        if let Some(ui) = self.ui() {
            ui.set_import_open(false);
            ui.set_import_step(0);
        }
    }

    pub fn open_import_report(&mut self, id: i32) {
        self.playlists.pending_find = None;
        self.send_playlist(PlaylistCommand::GetImportReport { playlist_id: PlaylistId(i64::from(id)) });
    }

    // ================================================================= отчёт сопоставления

    /// Заполняет отчёт. `find` — строка, для которой открываем вкладку «Не найдено» и поиск (после «Найти»).
    fn show_report(&mut self, ui: &AppWindow, report: ImportReport, find: Option<PlaylistItemId>) {
        let tab = if find.is_some() { 2 } else { default_report_tab(&report) };
        ui.set_report_playlist_id(report.playlist_id.0 as i32);
        ui.set_report_name(report.playlist_name.clone().into());
        ui.set_report_skipped(report.skipped as i32);
        self.playlists.report = Some(report);
        self.playlists.expanded = None;
        self.playlists.options.clear();
        self.refresh_options();
        ui.set_match_searching(false);
        self.set_report_counters(ui);
        self.set_report_tab(ui, tab);
        if let Some(item) = find {
            self.expand_row(ui, item);
        }
    }

    fn set_report_counters(&self, ui: &AppWindow) {
        if let Some(report) = &self.playlists.report {
            ui.set_report_found(report.found as i32);
            ui.set_report_doubtful(report.doubtful as i32);
            ui.set_report_not_found(report.not_found as i32);
        }
    }

    fn set_report_tab(&mut self, ui: &AppWindow, tab: i32) {
        self.playlists.report_tab = tab;
        ui.set_report_tab(tab);
        self.refresh_report_rows();
    }

    pub fn report_tab_changed(&mut self, tab: i32) {
        let Some(ui) = self.ui() else { return };
        self.set_report_tab(&ui, tab);
    }

    /// Строки отчёта, отфильтрованные по вкладке.
    fn refresh_report_rows(&self) {
        let tab = self.playlists.report_tab;
        let rows: Vec<MatchRowData> = match &self.playlists.report {
            Some(report) => report
                .rows
                .iter()
                .filter(|r| row_tab(r.status) == tab)
                .map(|r| report_row_data(r, self.playlists.expanded == Some(r.item_id)))
                .collect(),
            None => Vec::new(),
        };
        self.playlists.report_rows.set_vec(rows);
    }

    fn refresh_options(&self) {
        let data: Vec<MatchOptionData> = self.playlists.options.iter().map(match_option_data).collect();
        self.playlists.options_model.set_vec(data);
    }

    fn report_row_updated(&mut self, ui: &AppWindow, playlist_id: PlaylistId, row: ImportReportRow) {
        if self.playlists.report.as_ref().is_none_or(|r| r.playlist_id != playlist_id) {
            return;
        }
        if let Some(report) = self.playlists.report.as_mut() {
            match report.rows.iter_mut().find(|r| r.item_id == row.item_id) {
                Some(slot) => *slot = row.clone(),
                None => report.rows.push(row.clone()),
            }
            recount_report(report);
        }
        if self.playlists.expanded == Some(row.item_id) {
            self.collapse_row(ui);
        }
        self.set_report_counters(ui);
        self.refresh_report_rows();
    }

    /// Раскрыть панель строки и запустить поиск вариантов.
    fn expand_row(&mut self, ui: &AppWindow, item: PlaylistItemId) {
        self.playlists.expanded = Some(item);
        self.playlists.options.clear();
        self.refresh_options();
        ui.set_match_searching(true);
        self.refresh_report_rows();
        self.send_playlist(PlaylistCommand::FindMatches { item_id: item });
    }

    fn collapse_row(&mut self, ui: &AppWindow) {
        self.playlists.expanded = None;
        self.playlists.options.clear();
        self.refresh_options();
        ui.set_match_searching(false);
        self.refresh_report_rows();
    }

    pub fn report_confirm(&mut self, item: i32) {
        self.send_playlist(PlaylistCommand::ConfirmMatch { item_id: PlaylistItemId(i64::from(item)) });
    }

    pub fn report_reject(&mut self, item: i32) {
        self.send_playlist(PlaylistCommand::RejectMatch { item_id: PlaylistItemId(i64::from(item)) });
    }

    pub fn report_find(&mut self, item: i32) {
        let Some(ui) = self.ui() else { return };
        self.expand_row(&ui, PlaylistItemId(i64::from(item)));
    }

    pub fn report_choose(&mut self, item: i32, index: i32) {
        let Some(option) = self.option_at(index) else { return };
        self.send_playlist(PlaylistCommand::ChooseMatch {
            item_id: PlaylistItemId(i64::from(item)),
            recording_id: option.recording_id,
            candidate_id: option.preferred_candidate_id,
        });
    }

    pub fn report_play_option(&mut self, index: i32) {
        let Some(option) = self.option_at(index) else { return };
        self.core.send(UiCommand::PlayRecording {
            recording_id: option.recording_id,
            candidate_id: option.preferred_candidate_id,
            enqueue_mode: EnqueueMode::PlayNow,
        });
    }

    pub fn report_close_panel(&mut self) {
        let Some(ui) = self.ui() else { return };
        self.collapse_row(&ui);
    }

    // ================================================================= вспомогательные

    /// Любая команда плейлистов сначала отправляет отложенное удаление: индексы UI и ядра
    /// должны совпадать.
    fn send_playlist(&mut self, cmd: PlaylistCommand) {
        self.commit_playlist_removal();
        self.core.send(UiCommand::Playlist(cmd));
    }

    fn item_at(&self, index: i32) -> Option<&PlaylistTrackRow> {
        usize::try_from(index).ok().and_then(|i| self.playlists.items.get(i))
    }

    fn option_at(&self, index: i32) -> Option<&SearchRecordingRow> {
        usize::try_from(index).ok().and_then(|i| self.playlists.options.get(i))
    }
}

/// Вкладка по умолчанию после импорта/открытия отчёта: «Проверить», иначе «Не найдено», иначе «Найдено».
fn default_report_tab(report: &ImportReport) -> i32 {
    if report.doubtful > 0 {
        1
    } else if report.not_found > 0 {
        2
    } else {
        0
    }
}

/// Вкладка отчёта для статуса строки: 0 «Найдено», 1 «Проверить», 2 «Не найдено».
fn row_tab(status: MatchStatus) -> i32 {
    match status {
        MatchStatus::Auto | MatchStatus::Confirmed => 0,
        MatchStatus::Doubtful => 1,
        MatchStatus::NotFound => 2,
    }
}

fn recount_report(report: &mut ImportReport) {
    report.found = report.rows.iter().filter(|r| r.status.is_found()).count() as u32;
    report.doubtful = report.rows.iter().filter(|r| r.status == MatchStatus::Doubtful).count() as u32;
    report.not_found = report.rows.iter().filter(|r| r.status == MatchStatus::NotFound).count() as u32;
}

fn report_row_data(r: &ImportReportRow, expanded: bool) -> MatchRowData {
    let line = &r.line;
    let mut meta: Vec<String> = Vec::new();
    if !line.album.is_empty() {
        meta.push(line.album.clone());
    }
    if let Some(ms) = line.duration_ms {
        meta.push(format_duration(Some(u64::from(ms))));
    }
    let (match_title, match_artist, match_source) = match &r.matched {
        Some(m) => {
            let source = match &m.source {
                Some(s) => s.clone(),
                None if m.candidate_id.is_some() => "Локально".to_string(),
                None => tr("Только метаданные"),
            };
            (m.title.clone(), m.artist.clone(), source)
        }
        None => (String::new(), String::new(), String::new()),
    };
    let confidence = match r.method {
        MatchMethod::LocalPath | MatchMethod::Manual => String::new(),
        _ => format!("{:.2}", r.confidence).replace('.', ","),
    };
    let method = match r.method {
        MatchMethod::LocalPath => tr("Путь"),
        MatchMethod::Isrc => "ISRC".to_string(),
        MatchMethod::FuzzyLocal | MatchMethod::FuzzyRemote => tr("Совпадение"),
        MatchMethod::Manual => tr("Выбрано вами"),
        MatchMethod::None => String::new(),
    };
    let status = row_tab(r.status);
    MatchRowData {
        item_id: r.item_id.0 as i32,
        status,
        line_title: line.title.clone().into(),
        line_artist: line.artist.clone().into(),
        line_meta: meta.join(" · ").into(),
        match_title: match_title.into(),
        match_artist: match_artist.into(),
        match_source: match_source.into(),
        confidence: confidence.into(),
        method: method.into(),
        expanded,
    }
}

/// Вариант для панели «Другая копия»/«Найти».
fn match_option_data(r: &SearchRecordingRow) -> MatchOptionData {
    let local = matches!(r.badge, AvailabilityBadge::LocalReady | AvailabilityBadge::CachedReady | AvailabilityBadge::PinnedOffline);
    // Локальная копия подписывается «Локально», как в остальных списках (а не «Теги файла»).
    let source = if local {
        "Локально".to_string()
    } else if !r.metadata_origin_label.is_empty() {
        r.metadata_origin_label.clone()
    } else {
        String::new()
    };
    MatchOptionData {
        title: r.title.clone().into(),
        artist: r.artist.clone().into(),
        album: r.album.clone().into(),
        duration: format_duration(r.duration_ms.map(u64::from)).into(),
        source: source.into(),
        can_play: !matches!(r.badge, AvailabilityBadge::MetadataOnly | AvailabilityBadge::Unavailable),
    }
}

fn playlist_tile(row: &PlaylistRow) -> PlaylistTileData {
    PlaylistTileData {
        id: row.id.0 as i32,
        name: row.name.clone().into(),
        meta: format!("{} · {}", tracks_word(row.track_count as usize), duration_text(row.duration_ms)).into(),
        imported: row.kind == PlaylistKind::Imported,
        review_count: row.doubtful_count as i32,
        cover: Image::default(),
        has_cover: false,
        pinned: false,
    }
}

/// Подпись открытого плейлиста: «Импорт из CSV · 500 треков · 31 ч» или «24 трека · 1 ч 32 мин».
fn playlist_meta(row: &PlaylistRow) -> String {
    let base = format!("{} · {}", tracks_word(row.track_count as usize), duration_text(row.duration_ms));
    match (row.kind, row.import_format) {
        (PlaylistKind::Imported, Some(format)) => trf("Импорт из {} · {}", &[&format_label(format), &base]),
        _ => base,
    }
}

fn format_label(format: PlaylistImportFormat) -> &'static str {
    match format {
        PlaylistImportFormat::M3u => "M3U",
        PlaylistImportFormat::Xspf => "XSPF",
        PlaylistImportFormat::Csv => "CSV",
        PlaylistImportFormat::Json => "JSON",
    }
}

/// Длительность плейлиста: «1 ч 32 мин», «31 ч» (без нулевых минут), «45 мин».
fn duration_text(ms: u64) -> String {
    let minutes = ms / 60_000;
    let (hours, minutes) = (minutes / 60, minutes % 60);
    match (hours, minutes) {
        (0, m) => trf("{} мин", &[&m]),
        (h, 0) => trf("{} ч", &[&h]),
        (h, m) => trf("{} ч {} мин", &[&h, &m]),
    }
}

fn playlist_track_data(t: &PlaylistTrackRow, active: Option<RecordingId>) -> PlaylistTrackData {
    // Скачанная сетевая копия показывает источник и значок «скачан», а не «Локально».
    let downloaded =
        t.source.is_some() && matches!(t.badge, AvailabilityBadge::CachedReady | AvailabilityBadge::PinnedOffline);
    let availability = match t.badge {
        AvailabilityBadge::MetadataOnly => 2,
        _ if downloaded => 1,
        AvailabilityBadge::LocalReady | AvailabilityBadge::CachedReady | AvailabilityBadge::PinnedOffline => 0,
        _ => 1,
    };
    let source = match (&t.source, availability) {
        (Some(s), _) => s.clone(),
        (None, 0) => "Локально".to_string(),
        _ => String::new(),
    };
    PlaylistTrackData {
        item_id: t.item_id.0 as i32,
        recording_id: t.recording_id.0 as i32,
        title: t.title.clone().into(),
        artist: t.artist.clone().into(),
        album: t.album.clone().into(),
        duration: format_duration(t.duration_ms.map(u64::from)).into(),
        availability,
        source: source.into(),
        downloaded,
        favorite: t.is_favorite,
        playing: Some(t.recording_id) == active,
        cover: Image::default(),
        has_cover: false,
    }
}

/// План точечного обновления модели строк по порядку.
#[derive(Debug, PartialEq, Eq)]
struct RowDiff {
    /// Индексы `i < min(old.len(), new.len())`, в которых строка отличается.
    update: Vec<usize>,
    /// До какой длины обрезать модель (удаляя лишние строки с конца).
    truncate_to: usize,
    /// С какого индекса дописывать новые строки через `push`.
    push_from: usize,
}

fn diff_rows<T: PartialEq>(old: &[T], new: &[T]) -> RowDiff {
    let common = old.len().min(new.len());
    let update = (0..common).filter(|&i| old[i] != new[i]).collect();
    RowDiff { update, truncate_to: new.len(), push_from: common }
}

/// Похоже на лайки из другого сервиса: «Лайки», «Понравившиеся», «Liked Songs», «Favorites»…
/// (по названию плейлиста или имени файла импорта).
pub(super) fn looks_like_likes(name: &str) -> bool {
    let n = name.to_lowercase();
    ["liked", "likes", "лайк", "понравивш", "favorite", "favourite", "избранное", "любимое", "loved"]
        .iter()
        .any(|w| n.contains(w))
}

#[cfg(test)]
mod likes_name_tests {
    use super::{RowDiff, diff_rows, looks_like_likes};

    #[test]
    fn likes_names() {
        for n in ["Лайки", "Понравившиеся", "Liked Songs", "C:\\Downloads\\Liked_Songs.csv", "Мои любимое", "Favorites"] {
            assert!(looks_like_likes(n), "{n}");
        }
        for n in ["киберпук", "Road Trip", "Stars Intertwined"] {
            assert!(!looks_like_likes(n), "{n}");
        }
    }

    #[test]
    fn diff_rows_plan() {
        assert_eq!(diff_rows(&[1, 2, 3], &[1, 2, 3]), RowDiff { update: vec![], truncate_to: 3, push_from: 3 });
        assert_eq!(diff_rows(&[1, 2, 3], &[1, 9, 3]), RowDiff { update: vec![1], truncate_to: 3, push_from: 3 });
        assert_eq!(diff_rows(&[1, 2, 3], &[1, 9]), RowDiff { update: vec![1], truncate_to: 2, push_from: 2 });
        assert_eq!(diff_rows(&[1, 2], &[1, 2, 3, 4]), RowDiff { update: vec![], truncate_to: 4, push_from: 2 });
        assert_eq!(diff_rows::<i32>(&[], &[1, 2]), RowDiff { update: vec![], truncate_to: 2, push_from: 0 });
        assert_eq!(diff_rows(&[1, 2], &[]), RowDiff { update: vec![], truncate_to: 0, push_from: 0 });
    }
}
