//! Фонотека 1.4: порядок списка «Треки», оценки, редактор тегов, проверка фонотеки,
//! резервная копия, перетаскивание файлов и открытие из Проводника.

use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use core_model::i18n::{tr, trf, trn};
use core_model::*;
use slint::{Model, ModelRc, SharedString, Timer, VecModel};

use super::Presenter;
use crate::{AppWindow, ProblemRowData, with_presenter};

/// Подписи порядков (в том же порядке, что `TrackSort::ALL`).
fn sort_labels() -> [String; 6] {
    [tr("Исполнитель"), tr("Название"), tr("Недавно добавленные"), tr("Часто слушаю"), tr("Год"), tr("Оценка")]
}

pub(super) struct ToolsState {
    pub(super) sort: TrackSort,
    /// Записи, открытые в редакторе тегов, и их теги на момент открытия.
    tag_ids: Vec<RecordingId>,
    tag_orig: TagFields,
    tag_cover: Option<String>,
    /// Перетащенные пути: winit присылает по событию на файл, собираем их коротким таймером.
    dropped: Vec<String>,
    drop_timer: Timer,
    /// Пути от Проводника: при выборе нескольких файлов он запускает программу на каждый файл.
    external: Vec<String>,
    external_timer: Timer,
    problems_model: Rc<VecModel<ProblemRowData>>,
    /// Файлы, для которых сейчас идёт перенос в корзину (повторные клики игнорируем).
    trashing: HashSet<String>,
}

impl ToolsState {
    pub(super) fn new(ui: &AppWindow) -> Self {
        let s = Self {
            sort: TrackSort::default(),
            tag_ids: Vec::new(),
            tag_orig: TagFields::default(),
            tag_cover: None,
            dropped: Vec::new(),
            drop_timer: Timer::default(),
            external: Vec::new(),
            external_timer: Timer::default(),
            problems_model: Rc::new(VecModel::default()),
            trashing: HashSet::new(),
        };
        let labels: Vec<SharedString> = sort_labels().into_iter().map(SharedString::from).collect();
        ui.set_track_sort_items(ModelRc::new(VecModel::from(labels)));
        ui.set_problem_rows(ModelRc::from(s.problems_model.clone()));
        s
    }
}

/// Порядок строк фонотеки для выбранной сортировки (устойчивый: равные остаются по исполнителю).
pub(super) fn sort_tracks(rows: &mut [LibraryTrackRow], sort: TrackSort) {
    match sort {
        TrackSort::Artist => rows.sort_by_cached_key(|t| {
            (t.artist.to_lowercase(), t.album.to_lowercase(), t.disc_no, t.track_no, t.title.to_lowercase())
        }),
        TrackSort::Title => rows.sort_by_cached_key(|t| t.title.to_lowercase()),
        TrackSort::Added => rows.sort_by_key(|t| std::cmp::Reverse(t.added_at_ms)),
        TrackSort::Plays => rows.sort_by_key(|t| std::cmp::Reverse(t.plays)),
        TrackSort::Year => rows.sort_by(|a, b| match (a.year, b.year) {
            (Some(x), Some(y)) => y.cmp(&x),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        }),
        TrackSort::Rating => rows.sort_by_key(|t| std::cmp::Reverse(t.rating)),
    }
}

fn format_size(bytes: u64) -> String {
    let mb = bytes as f64 / 1_048_576.0;
    if mb >= 1.0 { trf("{} МБ", &[&format!("{mb:.1}")]) } else { trf("{} КБ", &[&(bytes / 1024)]) }
}

impl Presenter {
    // ------------------------------------------------------------------ порядок и оценки

    pub(super) fn apply_library_prefs(&mut self, ui: &AppWindow, sort: TrackSort, watch_folders: bool) {
        ui.set_watch_folders(watch_folders);
        ui.set_track_sort_index(sort.index() as i32);
        if self.tools.sort != sort {
            self.tools.sort = sort;
            self.resort_tracks(ui);
        }
    }

    pub fn track_sort_picked(&mut self, index: usize) {
        let sort = TrackSort::from_index(index);
        self.core.send(UiCommand::Library(LibraryCommand::SetTrackSort { sort }));
        if let Some(ui) = self.ui() {
            ui.set_track_sort_index(sort.index() as i32);
            if self.tools.sort != sort {
                self.tools.sort = sort;
                self.resort_tracks(&ui);
            }
        }
    }

    fn resort_tracks(&mut self, ui: &AppWindow) {
        let rows = std::mem::take(&mut self.tracks);
        let total = u32::try_from(ui.get_track_count()).unwrap_or(0);
        self.set_tracks(ui, total, rows);
    }

    pub fn rating_of(&self, recording_id: i64) -> i32 {
        self.track_index.get(&recording_id).map_or(-1, |&i| i32::from(self.tracks[i].rating))
    }

    pub fn rate(&mut self, recording_id: i64, rating: i32) {
        let rating = u8::try_from(rating.clamp(0, 5)).unwrap_or(0);
        if let Some(&i) = self.track_index.get(&recording_id) {
            self.tracks[i].rating = rating;
            if let Some(mut row) = self.tracks_model.row_data(i) {
                row.rating = i32::from(rating);
                self.tracks_model.set_row_data(i, row);
            }
        }
        for (i, f) in self.favorites.iter_mut().enumerate() {
            if f.recording_id.0 == recording_id {
                f.rating = rating;
                if let Some(mut row) = self.favorites_model.row_data(i) {
                    row.rating = i32::from(rating);
                    self.favorites_model.set_row_data(i, row);
                }
            }
        }
        self.core.send(UiCommand::Library(LibraryCommand::SetRating { recording_id: RecordingId(recording_id), rating }));
        // В порядке «Оценка» строка переезжает.
        if self.tools.sort == TrackSort::Rating
            && let Some(ui) = self.ui()
        {
            self.resort_tracks(&ui);
        }
    }

    // ------------------------------------------------------------------ редактор тегов

    pub fn edit_tags(&mut self, recording_id: i64) {
        self.request_tags(vec![RecordingId(recording_id)]);
    }

    pub fn edit_album_tags(&mut self) {
        let Some(a) = self.open_album.and_then(|i| self.albums.get(i)) else { return };
        let ids = self.ids_from(&a.tracks);
        self.request_tags(ids);
    }

    fn request_tags(&mut self, ids: Vec<RecordingId>) {
        if ids.is_empty() {
            return;
        }
        self.tools.tag_ids = ids.clone();
        self.core.send(UiCommand::Library(LibraryCommand::GetTags { recording_ids: ids }));
    }

    pub(super) fn on_tag_info(&mut self, ui: &AppWindow, ids: Vec<RecordingId>, fields: TagFields, editable: u32) {
        if ids != self.tools.tag_ids {
            return;
        }
        if editable == 0 {
            ui.set_error_text(tr("Теги можно менять только у файлов фонотеки").into());
            return;
        }
        let multi = ids.len() > 1;
        ui.set_tag_multi(multi);
        ui.set_tag_count(editable as i32);
        ui.set_tag_title(fields.title.clone().into());
        ui.set_tag_artist(fields.artist.clone().into());
        ui.set_tag_album(fields.album.clone().into());
        ui.set_tag_album_artist(fields.album_artist.clone().into());
        ui.set_tag_year(fields.year.clone().into());
        ui.set_tag_track(fields.track_no.clone().into());
        ui.set_tag_genre(fields.genre.clone().into());
        ui.set_tag_cover_file("".into());
        ui.set_tag_error("".into());
        ui.set_tag_busy(false);
        self.tools.tag_orig = fields;
        self.tools.tag_cover = None;
        ui.set_tag_editor_open(true);
    }

    pub fn tag_cover_chosen(&mut self, path: String) {
        if let Some(ui) = self.ui() {
            let name = std::path::Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            ui.set_tag_cover_file(name.into());
        }
        self.tools.tag_cover = Some(path);
    }

    pub fn tag_save(&mut self) {
        let Some(ui) = self.ui() else { return };
        let multi = self.tools.tag_ids.len() > 1;
        let orig = &self.tools.tag_orig;
        // Одиночный трек: меняется то, что отличается от исходного (в том числе очищенное поле).
        // Несколько: пустое поле означает «не менять».
        let field = |now: SharedString, before: &str| -> Option<String> {
            let now = now.trim().to_string();
            if now == before.trim() || (multi && now.is_empty()) { None } else { Some(now) }
        };
        let edit = TagEdit {
            title: if multi { None } else { field(ui.get_tag_title(), &orig.title) },
            artist: field(ui.get_tag_artist(), &orig.artist),
            album: field(ui.get_tag_album(), &orig.album),
            album_artist: field(ui.get_tag_album_artist(), &orig.album_artist),
            year: field(ui.get_tag_year(), &orig.year),
            genre: field(ui.get_tag_genre(), &orig.genre),
            track_no: if multi { None } else { field(ui.get_tag_track(), &orig.track_no) },
            cover_path: self.tools.tag_cover.clone(),
        };
        if let Some(y) = edit.year.as_deref().filter(|y| !y.is_empty())
            && y.parse::<u16>().is_err()
        {
            ui.set_tag_error(tr("Год — это число, например 2004").into());
            return;
        }
        if let Some(n) = edit.track_no.as_deref().filter(|n| !n.is_empty())
            && n.parse::<u32>().is_err()
        {
            ui.set_tag_error(tr("Номер трека — это число").into());
            return;
        }
        if edit == TagEdit::default() {
            ui.set_tag_editor_open(false);
            return;
        }
        ui.set_tag_busy(true);
        ui.set_tag_error("".into());
        self.core.send(UiCommand::Library(LibraryCommand::EditTags { recording_ids: self.tools.tag_ids.clone(), edit }));
    }

    pub(super) fn on_tags_written(&mut self, ui: &AppWindow, written: u32, errors: Vec<String>) {
        ui.set_tag_busy(false);
        if errors.is_empty() {
            ui.set_tag_editor_open(false);
            return;
        }
        let mut text = if written > 0 {
            trf("Записано файлов: {}. Не удалось: {}. ", &[&written, &errors.len()])
        } else {
            tr("Не удалось записать теги. ")
        };
        text.push_str(&errors.iter().take(2).cloned().collect::<Vec<_>>().join("; "));
        if errors.iter().any(|e| e.contains("os error 32") || e.contains("used by another process")) {
            text.push_str(&tr(" Файл занят — возможно, он сейчас играет."));
        }
        ui.set_tag_error(text.into());
    }

    // ------------------------------------------------------------------ проверка фонотеки

    pub fn problems_refresh(&mut self) {
        if let Some(ui) = self.ui() {
            ui.set_problems_loading(true);
        }
        self.core.send(UiCommand::Library(LibraryCommand::FindProblems));
    }

    pub(super) fn on_problems(&mut self, ui: &AppWindow, duplicates: Vec<DuplicateGroup>, broken: Vec<BrokenFile>) {
        ui.set_problems_loading(false);
        let mut rows = Vec::new();
        let row = |kind: i32, title: String, detail: String, path: String| ProblemRowData {
            kind,
            title: title.into(),
            detail: detail.into(),
            path: path.into(),
        };
        if !duplicates.is_empty() {
            rows.push(row(0, trf("Дубликаты · {}", &[&duplicates.len()]), String::new(), String::new()));
            for g in &duplicates {
                rows.push(row(1, format!("{} — {}", g.title, g.artist), String::new(), String::new()));
                for f in &g.files {
                    let mut detail = Vec::new();
                    if !f.album.is_empty() {
                        detail.push(f.album.clone());
                    }
                    detail.push(super::format_duration(f.duration_ms.map(u64::from)));
                    if let Some(c) = &f.codec {
                        detail.push(c.clone());
                    }
                    if let Some(b) = f.bitrate_kbps {
                        detail.push(trf("{} кбит/с", &[&b]));
                    }
                    detail.push(format_size(f.size_bytes));
                    rows.push(row(2, String::new(), detail.join(" · "), f.path.clone()));
                }
            }
        }
        if !broken.is_empty() {
            rows.push(row(0, trf("Не удалось прочитать · {}", &[&broken.len()]), String::new(), String::new()));
            for b in &broken {
                rows.push(row(2, String::new(), b.reason.clone(), b.path.clone()));
            }
        }
        let files: usize = duplicates.iter().map(|g| g.files.len()).sum();
        let mut parts = Vec::new();
        if !duplicates.is_empty() {
            parts.push(format!(
                "{} ({})",
                trn(duplicates.len() as i64, "{n} песня с копиями", "{n} песни с копиями", "{n} песен с копиями"),
                trn(files as i64, "{n} файл", "{n} файла", "{n} файлов")
            ));
        }
        if !broken.is_empty() {
            parts.push(trn(broken.len() as i64, "{n} нечитаемый файл", "{n} нечитаемых файла", "{n} нечитаемых файлов"));
        }
        let summary = if parts.is_empty() { tr("Всё в порядке") } else { parts.join(" · ") };
        ui.set_problems_summary(summary.into());
        self.tools.problems_model.set_vec(rows);
    }

    pub fn problem_reveal(&self, path: String) {
        let mut cmd = std::process::Command::new("explorer");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // explorer разбирает командную строку сам: путь с пробелами берём в кавычки, но не весь аргумент
            cmd.raw_arg(explorer_select_arg(&path));
        }
        #[cfg(not(windows))]
        cmd.arg(explorer_select_arg(&path));
        let _ = cmd.spawn();
    }

    pub fn problem_trash(&mut self, path: String) {
        // Повторный запрос по тому же файлу игнорируем, пока перенос в корзину не завершится.
        if !self.tools.trashing.insert(path.clone()) {
            return;
        }
        let spawned = crate::shell::move_to_recycle_bin_async(path.clone(), |path, result| {
            let _ = slint::invoke_from_event_loop(move || {
                with_presenter(move |p| {
                    p.tools.trashing.remove(&path);
                    match result {
                        Ok(()) => {
                            p.core.send(UiCommand::Library(LibraryCommand::ForgetFiles { paths: vec![path] }));
                        }
                        Err(e) => {
                            if let Some(ui) = p.ui() {
                                ui.set_error_text(trf("Не удалось удалить файл: {}", &[&e]).into());
                            }
                        }
                    }
                });
            });
        });
        if let Err(e) = spawned {
            self.tools.trashing.remove(&path);
            if let Some(ui) = self.ui() {
                ui.set_error_text(trf("Не удалось удалить файл: {}", &[&e]).into());
            }
        }
    }

    // ------------------------------------------------------------------ резервная копия

    pub fn backup_export(&mut self, path: String) {
        if let Some(ui) = self.ui() {
            ui.set_backup_status(tr("Сохраняем…").into());
        }
        self.core.send(UiCommand::Library(LibraryCommand::ExportBackup { path }));
    }

    pub fn backup_import(&mut self, path: String) {
        if let Some(ui) = self.ui() {
            ui.set_backup_status(tr("Восстанавливаем…").into());
        }
        self.core.send(UiCommand::Library(LibraryCommand::ImportBackup { path }));
    }

    // ------------------------------------------------------------------ открыть снаружи

    /// Пути из командной строки или от второго запуска (Проводник → «Открыть с помощью»).
    /// Ссылка на комнату `zerodb://room/…` приходит тем же путём.
    pub fn open_external(&mut self, args: Vec<String>) {
        let (links, paths): (Vec<_>, Vec<_>) = args.into_iter().partition(|a| super::room::is_room_link(a));
        if let Some(link) = links.into_iter().next() {
            self.join_room(link);
        }
        if paths.is_empty() {
            return;
        }
        self.tools.external.extend(paths);
        self.tools.external_timer.start(slint::TimerMode::SingleShot, Duration::from_millis(400), || {
            with_presenter(|p| {
                let paths = std::mem::take(&mut p.tools.external);
                if !paths.is_empty() {
                    p.core.send(UiCommand::Library(LibraryCommand::OpenPaths { paths, play: true }));
                }
            });
        });
    }

    /// Файл или папку бросили в окно: копим пути и через миг спрашиваем, что с ними сделать.
    pub fn file_dropped(&mut self, path: String) {
        self.tools.dropped.push(path);
        self.tools.drop_timer.start(slint::TimerMode::SingleShot, Duration::from_millis(150), || {
            with_presenter(|p| p.show_drop_dialog());
        });
    }

    fn show_drop_dialog(&mut self) {
        let Some(ui) = self.ui() else { return };
        if self.tools.dropped.is_empty() {
            return;
        }
        let folders = self.tools.dropped.iter().filter(|p| std::path::Path::new(p).is_dir()).count();
        let files = self.tools.dropped.len() - folders;
        let mut parts = Vec::new();
        if files > 0 {
            parts.push(trn(files as i64, "{n} файл", "{n} файла", "{n} файлов"));
        }
        if folders > 0 {
            parts.push(trn(folders as i64, "{n} папка", "{n} папки", "{n} папок"));
        }
        ui.set_drop_summary(trf("Перетащено: {}", &[&parts.join(" и ")]).into());
        ui.set_drop_has_folders(folders > 0);
        ui.set_drop_open(true);
    }

    pub fn drop_action(&mut self, action: i32) {
        let paths = std::mem::take(&mut self.tools.dropped);
        if let Some(ui) = self.ui() {
            ui.set_drop_open(false);
        }
        match action {
            0 | 1 => self.core.send(UiCommand::Library(LibraryCommand::OpenPaths { paths, play: action == 0 })),
            2 => {
                let (folders, files): (Vec<String>, Vec<String>) =
                    paths.into_iter().partition(|p| std::path::Path::new(p).is_dir());
                for path in folders {
                    self.core.send(UiCommand::Library(LibraryCommand::AddRoot { path }));
                }
                if !files.is_empty() {
                    self.core.send(UiCommand::Library(LibraryCommand::OpenPaths { paths: files, play: false }));
                }
            }
            _ => {}
        }
    }
}

/// Аргумент `explorer /select,"путь"`: флаг без кавычек, путь — в кавычках целиком (пробелы и запятые в пути).
fn explorer_select_arg(path: &str) -> String {
    format!("/select,\"{path}\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explorer_select_keeps_flag_outside_quotes() {
        assert_eq!(explorer_select_arg(r"C:\My Music\a, b.mp3"), r#"/select,"C:\My Music\a, b.mp3""#);
    }

    #[test]
    fn russian_plurals() {
        let p = |n| trn(n, "{n} файл", "{n} файла", "{n} файлов");
        assert_eq!(p(1), "1 файл");
        assert_eq!(p(3), "3 файла");
        assert_eq!(p(11), "11 файлов");
        assert_eq!(p(22), "22 файла");
    }
}
