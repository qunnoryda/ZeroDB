//! Фонотека 1.4: слежение за папками, оценки и порядок списка, редактор тегов, проверка
//! дубликатов и нечитаемых файлов, резервная копия, открытие файлов снаружи.

use core_model::i18n::{tr, trf};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use core_model::*;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use providers::covers::CoverStore;
use providers::local::AUDIO_EXTENSIONS;
use storage::{HistoryDump, TrackRef};

use super::{Core, Msg, HISTORY_LIMIT, PAGE_LIMIT_MAX};

const KV_TRACK_SORT: &str = "library.track_sort";
const KV_WATCH_FOLDERS: &str = "library.watch_folders";
/// После последнего изменения в папке ждём столько, прежде чем пересканировать (копирование
/// альбома даёт десятки событий подряд).
const FS_DEBOUNCE: Duration = Duration::from_secs(3);
/// Длительности одной песни в разных файлах различаются не больше чем на столько.
const DUPLICATE_DURATION_TOLERANCE_MS: u32 = 3_000;
/// Сколько файлов можно открыть за раз (перетащили диск целиком).
const OPEN_PATHS_LIMIT: usize = 5_000;
/// Настройки, которые переносятся резервной копией (источники и адаптеры привязаны к компьютеру).
const BACKUP_SETTING_PREFIXES: &[&str] = &["ui.", "playback.", "metadata.", "library.", "cache.", "lyrics.", "online.saved_releases"];
const BACKUP_FORMAT: &str = "zerodb-backup";

#[derive(Default)]
pub(super) struct LibraryState {
    pub(super) watch_folders: bool,
    watcher: Option<RecommendedWatcher>,
    fs_dirty_at: Option<Instant>,
    /// Файлы, которые не удалось прочитать при последнем сканировании (путь, причина).
    pub(super) broken: Vec<(String, String)>,
}

impl Core {
    /// Настройки фонотеки при запуске: порядок списка и слежение за папками.
    pub(super) fn library_init(&mut self) {
        self.library.watch_folders = self
            .db
            .get_setting(KV_WATCH_FOLDERS)
            .ok()
            .flatten()
            .and_then(|v| super::parse_flag(&v))
            .unwrap_or(true);
        self.update_watcher();
        self.emit_library_prefs();
    }

    fn track_sort(&self) -> TrackSort {
        self.db
            .get_setting(KV_TRACK_SORT)
            .ok()
            .flatten()
            .and_then(|v| v.parse::<usize>().ok())
            .map(TrackSort::from_index)
            .unwrap_or_default()
    }

    fn emit_library_prefs(&self) {
        self.emit(CoreEvent::Library(LibraryEvent::LibraryPrefs {
            sort: self.track_sort(),
            watch_folders: self.library.watch_folders,
        }));
    }

    /// Пересоздаёт наблюдатель под текущий список папок (или выключает его).
    pub(super) fn update_watcher(&mut self) {
        self.library.watcher = None;
        if !self.library.watch_folders {
            return;
        }
        let roots = self.db.list_roots().unwrap_or_default();
        if roots.is_empty() {
            return;
        }
        let tx = self.self_tx.clone();
        let handler = move |res: notify::Result<notify::Event>| {
            let Ok(event) = res else { return };
            if matches!(event.kind, notify::EventKind::Access(_)) {
                return;
            }
            if event.paths.iter().any(|p| is_relevant_path(p)) {
                let _ = tx.send(Msg::FsChanged);
            }
        };
        let mut watcher = match notify::recommended_watcher(handler) {
            Ok(w) => w,
            Err(e) => {
                log::warn!("слежение за папками недоступно: {e}");
                return;
            }
        };
        for root in &roots {
            if let Err(e) = watcher.watch(Path::new(root), RecursiveMode::Recursive) {
                log::warn!("не удалось следить за «{root}»: {e}");
            }
        }
        self.library.watcher = Some(watcher);
    }

    pub(super) fn on_fs_changed(&mut self) {
        self.library.fs_dirty_at = Some(Instant::now());
    }

    /// Вызывается из цикла ядра: изменения в папках улеглись — запускаем инкрементальное сканирование.
    pub(super) fn library_tick(&mut self) {
        let Some(at) = self.library.fs_dirty_at else { return };
        if at.elapsed() < FS_DEBOUNCE || self.scan_cancel.is_some() {
            return;
        }
        self.library.fs_dirty_at = None;
        log::info!("изменились файлы в папках фонотеки: пересканирование");
        self.start_scan();
    }

    /// Команды фонотеки 1.4.
    pub(super) fn handle_library_extra(&mut self, cmd: LibraryCommand) {
        match cmd {
            LibraryCommand::SetRating { recording_id, rating } => {
                if let Err(e) = self.db.set_rating(recording_id, rating) {
                    self.error(trf("Не удалось сохранить оценку: {}", &[&e]));
                }
            }
            LibraryCommand::SetTrackSort { sort } => {
                self.save_setting(KV_TRACK_SORT, &sort.index().to_string());
                self.emit_library_prefs();
            }
            LibraryCommand::SetWatchFolders { enabled } => {
                self.library.watch_folders = enabled;
                self.save_setting(KV_WATCH_FOLDERS, if enabled { "1" } else { "0" });
                self.update_watcher();
                self.emit_library_prefs();
                if enabled {
                    // Пока слежение было выключено, могли появиться файлы.
                    self.start_scan();
                }
            }
            LibraryCommand::GetTags { recording_ids } => self.send_tag_info(recording_ids),
            LibraryCommand::EditTags { recording_ids, edit } => self.edit_tags(&recording_ids, &edit),
            LibraryCommand::FindProblems => self.send_problems(),
            LibraryCommand::ForgetFiles { paths } => {
                let mut removed = 0;
                for p in &paths {
                    match self.db.forget_local_file(p) {
                        Ok(true) => removed += 1,
                        Ok(false) => {}
                        Err(e) => self.error(trf("Не удалось убрать «{}» из фонотеки: {}", &[&p, &e])),
                    }
                }
                self.library.broken.retain(|(p, _)| !paths.contains(p));
                if removed > 0 {
                    self.refresh_library_lists();
                }
                self.send_problems();
            }
            LibraryCommand::ExportBackup { path } => {
                let message = match self.export_backup(Path::new(&path)) {
                    Ok(m) => m,
                    Err(e) => trf("Резервная копия не сохранена: {}", &[&e]),
                };
                self.emit(CoreEvent::Library(LibraryEvent::BackupDone { message }));
            }
            LibraryCommand::ImportBackup { path } => {
                let message = match self.import_backup(Path::new(&path)) {
                    Ok(m) => m,
                    Err(e) => trf("Не удалось восстановить: {}", &[&e]),
                };
                self.refresh_library_lists();
                self.send_playlists();
                self.emit_saved_releases();
                self.emit(CoreEvent::Library(LibraryEvent::BackupDone { message }));
            }
            LibraryCommand::OpenPaths { paths, play } => self.open_paths(&paths, play),
            _ => {}
        }
    }

    fn refresh_library_lists(&mut self) {
        self.send_tracks(0, PAGE_LIMIT_MAX);
        self.send_favorites();
        self.send_history(HISTORY_LIMIT);
        self.send_artists();
        self.queue_reset();
    }

    // ------------------------------------------------------------------ теги

    fn send_tag_info(&self, recording_ids: Vec<RecordingId>) {
        let paths = self.db.local_paths_for_recordings(&recording_ids).unwrap_or_default();
        let mut merged: Option<TagFields> = None;
        for (_, path) in &paths {
            let f = match providers::local::read_tag_fields(Path::new(path)) {
                Ok(f) => f,
                Err(e) => {
                    log::warn!("теги {path}: {e:#}");
                    TagFields::default()
                }
            };
            merged = Some(match merged {
                None => f,
                Some(m) => merge_fields(m, &f),
            });
        }
        self.emit(CoreEvent::Library(LibraryEvent::TagInfo {
            recording_ids,
            fields: merged.unwrap_or_default(),
            editable: u32::try_from(paths.len()).unwrap_or(u32::MAX),
        }));
    }

    fn edit_tags(&mut self, recording_ids: &[RecordingId], edit: &TagEdit) {
        let paths = self.db.local_paths_for_recordings(recording_ids).unwrap_or_default();
        let covers = match CoverStore::new(&self.covers_dir) {
            Ok(c) => c,
            Err(e) => return self.error(trf("Теги не записаны: {}", &[&e])),
        };
        let mut written = 0u32;
        let mut errors = Vec::new();
        let mut by_root: HashMap<String, Vec<ScannedTrack>> = HashMap::new();
        for (_, path) in &paths {
            if let Err(e) = providers::local::write_tags(Path::new(path), edit) {
                errors.push(format!("{path}: {e:#}"));
                continue;
            }
            written += 1;
            match providers::local::read_track(Path::new(path), &covers) {
                Ok(track) => {
                    if let Ok(Some(root)) = self.db.root_of_file(path) {
                        by_root.entry(root).or_default().push(track);
                    }
                }
                Err(e) => errors.push(format!("{path}: {e:#}")),
            }
        }
        for (root, tracks) in by_root {
            if let Err(e) = self.db.upsert_local_tracks(&root, &tracks) {
                errors.push(trf("фонотека: {}", &[&e]));
            }
        }
        if written > 0 {
            self.refresh_library_lists();
        }
        self.emit(CoreEvent::Library(LibraryEvent::TagsWritten { written, errors }));
    }

    // ------------------------------------------------------------------ проверка фонотеки

    fn send_problems(&self) {
        let duplicates = match self.db.duplicate_candidates() {
            Ok(rows) => group_duplicates(rows),
            Err(e) => {
                self.error(trf("Не удалось проверить дубликаты: {}", &[&e]));
                Vec::new()
            }
        };
        let mut broken: Vec<BrokenFile> = self
            .library
            .broken
            .iter()
            .map(|(path, reason)| BrokenFile { path: path.clone(), reason: reason.clone() })
            .collect();
        for path in self.db.local_files_without_duration().unwrap_or_default() {
            broken.push(BrokenFile { path, reason: tr("не удалось определить длительность") });
        }
        broken.sort_by(|a, b| a.path.cmp(&b.path));
        self.emit(CoreEvent::Library(LibraryEvent::Problems { duplicates, broken }));
    }

    // ------------------------------------------------------------------ открыть снаружи

    fn open_paths(&mut self, paths: &[String], play: bool) {
        let mut files = Vec::new();
        for p in paths {
            collect_audio(Path::new(p), &mut files);
            if files.len() >= OPEN_PATHS_LIMIT {
                files.truncate(OPEN_PATHS_LIMIT);
                break;
            }
        }
        if files.is_empty() {
            return self.error(tr("Среди открытых файлов нет музыки"));
        }
        let covers = match CoverStore::new(&self.covers_dir) {
            Ok(c) => c,
            Err(e) => return self.error(trf("Не удалось открыть файлы: {}", &[&e])),
        };
        let mut ids = Vec::new();
        let mut failed = 0;
        for f in &files {
            let path = f.to_string_lossy();
            // Файл из фонотеки уже есть в базе: теги не перечитываем.
            if let Ok(Some((rec, _))) = self.db.local_candidate_by_path(&path) {
                ids.push(rec);
                continue;
            }
            match providers::local::read_track(f, &covers).and_then(|t| Ok(self.db.upsert_opened_file(&t)?)) {
                Ok((rec, _)) => ids.push(rec),
                Err(e) => {
                    log::warn!("не удалось открыть {path}: {e:#}");
                    failed += 1;
                }
            }
        }
        if failed > 0 {
            self.error(trf("Не удалось открыть файлов: {}", &[&failed]));
        }
        let mut rest = ids.into_iter();
        if play {
            let Some(first) = rest.next() else { return };
            self.handle_ui(UiCommand::ClearQueue { keep_active: false });
            self.handle_ui(UiCommand::PlayRecording {
                recording_id: first,
                candidate_id: None,
                enqueue_mode: EnqueueMode::PlayNow,
            });
        }
        let rest: Vec<RecordingId> = rest.collect();
        if !rest.is_empty() {
            self.handle_ui(UiCommand::EnqueueRecordings { recording_ids: rest, mode: EnqueueMode::AppendEnd });
        }
    }

    // ------------------------------------------------------------------ резервная копия

    fn export_backup(&self, path: &Path) -> anyhow::Result<String> {
        let mut tracks: Vec<BackupTrack> = Vec::new();
        let mut index: HashMap<RecordingId, usize> = HashMap::new();
        let mut track_idx = |id: RecordingId, tracks: &mut Vec<BackupTrack>| -> anyhow::Result<Option<usize>> {
            if let Some(&i) = index.get(&id) {
                return Ok(Some(i));
            }
            let Some(t) = self.db.track_ref(id)? else { return Ok(None) };
            tracks.push(BackupTrack::from(t));
            index.insert(id, tracks.len() - 1);
            Ok(Some(tracks.len() - 1))
        };

        let mut favorites = Vec::new();
        for (id, added_at) in self.db.favorites_dump()? {
            if let Some(t) = track_idx(id, &mut tracks)? {
                favorites.push(BackupFavorite { t, added_at });
            }
        }
        let mut ratings = Vec::new();
        for (id, rating) in self.db.all_ratings()? {
            if let Some(t) = track_idx(id, &mut tracks)? {
                ratings.push(BackupRating { t, rating });
            }
        }
        let mut history = Vec::new();
        for h in self.db.history_dump()? {
            if let Some(t) = track_idx(h.recording_id, &mut tracks)? {
                history.push(BackupHistory { t, at: h.played_at_ms, ms: h.listened_ms, done: h.completed });
            }
        }
        let mut playlists = Vec::new();
        for p in self.db.list_playlists()? {
            let mut items = Vec::new();
            for row in self.db.playlist_tracks(p.id)? {
                if let Some(t) = track_idx(row.recording_id, &mut tracks)? {
                    items.push(t);
                }
            }
            playlists.push(BackupPlaylist { name: p.name, items });
        }
        let settings = self
            .db
            .settings_dump()?
            .into_iter()
            .filter(|(k, _)| BACKUP_SETTING_PREFIXES.iter().any(|p| k.starts_with(p)))
            .collect();
        let backup = Backup {
            format: BACKUP_FORMAT.into(),
            version: 1,
            app_version: env!("CARGO_PKG_VERSION").into(),
            created_at_ms: super::unix_ms(),
            tracks,
            favorites,
            ratings,
            history,
            playlists,
            settings,
        };
        let json = serde_json::to_vec_pretty(&backup)?;
        std::fs::write(path, json)?;
        Ok(trf(
            "Резервная копия сохранена: избранное — {}, плейлистов — {}, прослушиваний — {}",
            &[&backup.favorites.len(), &backup.playlists.len(), &backup.history.len()],
        ))
    }

    fn import_backup(&mut self, path: &Path) -> anyhow::Result<String> {
        let data = std::fs::read(path)?;
        let backup: Backup = serde_json::from_slice(&data).map_err(|e| anyhow::anyhow!(trf("файл повреждён или не тот: {}", &[&e])))?;
        if backup.format != BACKUP_FORMAT {
            anyhow::bail!(tr("это не резервная копия ZeroDB"));
        }
        let mut ids: Vec<Option<RecordingId>> = vec![None; backup.tracks.len()];
        let mut resolve = |core: &mut Core, i: usize| -> Option<RecordingId> {
            if let Some(id) = ids.get(i).copied().flatten() {
                return Some(id);
            }
            let t = backup.tracks.get(i)?;
            match core.db.resolve_track_ref(&t.clone().into()) {
                Ok(id) => {
                    ids[i] = Some(id);
                    Some(id)
                }
                Err(e) => {
                    log::warn!("резервная копия: трек «{}»: {e}", t.title);
                    None
                }
            }
        };
        let mut fav = 0;
        for f in &backup.favorites {
            if let Some(id) = resolve(self, f.t) {
                self.db.restore_favorite(id, f.added_at)?;
                fav += 1;
            }
        }
        for r in &backup.ratings {
            if let Some(id) = resolve(self, r.t) {
                self.db.set_rating(id, r.rating)?;
            }
        }
        let mut hist = 0;
        for h in &backup.history {
            if let Some(id) = resolve(self, h.t) {
                let dump = HistoryDump { recording_id: id, played_at_ms: h.at, listened_ms: h.ms, completed: h.done };
                if self.db.restore_history(&dump)? {
                    hist += 1;
                }
            }
        }
        let existing: Vec<(String, u32)> =
            self.db.list_playlists()?.into_iter().map(|p| (p.name, p.track_count)).collect();
        let mut pls = 0;
        for p in &backup.playlists {
            // Повторное восстановление той же копии не плодит одинаковые плейлисты.
            let count = u32::try_from(p.items.len()).unwrap_or(u32::MAX);
            if existing.iter().any(|(n, c)| *n == p.name && *c == count) {
                continue;
            }
            let items: Vec<storage::NewPlaylistItem> = p
                .items
                .iter()
                .filter_map(|&i| resolve(self, i))
                .map(|recording_id| storage::NewPlaylistItem {
                    recording_id,
                    preferred_candidate_id: None,
                    source_key: None,
                    raw_import_ref: None,
                })
                .collect();
            let id = self.db.create_playlist(&p.name, PlaylistKind::Manual, None)?;
            self.db.add_playlist_items(id, &items)?;
            pls += 1;
        }
        let mut settings = 0;
        for (k, v) in &backup.settings {
            if BACKUP_SETTING_PREFIXES.iter().any(|p| k.starts_with(p)) {
                self.db.set_setting(k, v)?;
                settings += 1;
            }
        }
        let mut msg = trf("Восстановлено: избранное — {}, плейлистов — {}, прослушиваний — {}", &[&fav, &pls, &hist]);
        if settings > 0 {
            msg.push_str(&tr(". Настройки применятся после перезапуска"));
        }
        Ok(msg)
    }
}

/// Событие касается фонотеки: аудиофайл или путь без расширения (папка).
fn is_relevant_path(p: &Path) -> bool {
    match p.extension().and_then(|e| e.to_str()) {
        None => true,
        Some(ext) => AUDIO_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()),
    }
}

fn is_audio_file(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| AUDIO_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
}

/// Аудиофайлы по пути: сам файл или содержимое папки (с подпапками), по алфавиту.
fn collect_audio(p: &Path, out: &mut Vec<PathBuf>) {
    if out.len() >= OPEN_PATHS_LIMIT {
        return;
    }
    if p.is_dir() {
        let Ok(rd) = std::fs::read_dir(p) else { return };
        let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
        entries.sort();
        for e in entries {
            collect_audio(&e, out);
        }
    } else if is_audio_file(p) {
        out.push(p.to_path_buf());
    }
}

/// Совмещает теги нескольких файлов: расходящееся поле становится пустым.
fn merge_fields(mut a: TagFields, b: &TagFields) -> TagFields {
    fn keep(x: &mut String, y: &str) {
        if x != y {
            x.clear();
        }
    }
    keep(&mut a.title, &b.title);
    keep(&mut a.artist, &b.artist);
    keep(&mut a.album, &b.album);
    keep(&mut a.album_artist, &b.album_artist);
    keep(&mut a.year, &b.year);
    keep(&mut a.genre, &b.genre);
    keep(&mut a.track_no, &b.track_no);
    a
}

/// Делит строки с одинаковыми названием и исполнителем на группы с близкой длительностью.
fn group_duplicates(rows: Vec<storage::LocalFileInfo>) -> Vec<DuplicateGroup> {
    let mut groups = Vec::new();
    let mut i = 0;
    while i < rows.len() {
        let mut j = i + 1;
        while j < rows.len() && rows[j].title_norm == rows[i].title_norm && rows[j].artist_norm == rows[i].artist_norm {
            j += 1;
        }
        // Строки одной песни отсортированы по длительности: режем там, где разрыв больше допуска.
        let mut start = i;
        for k in i + 1..=j {
            let split = k == j || {
                let prev = rows[k - 1].duration_ms.unwrap_or(0);
                let cur = rows[k].duration_ms.unwrap_or(0);
                cur.abs_diff(prev) > DUPLICATE_DURATION_TOLERANCE_MS
            };
            if split {
                if k - start >= 2 {
                    groups.push(DuplicateGroup {
                        title: rows[start].title.clone(),
                        artist: rows[start].artist.clone(),
                        files: rows[start..k]
                            .iter()
                            .map(|r| DuplicateFile {
                                recording_id: r.recording_id,
                                path: r.path.clone(),
                                album: r.album.clone(),
                                duration_ms: r.duration_ms,
                                size_bytes: r.size_bytes,
                                codec: r.codec.clone(),
                                bitrate_kbps: r.bitrate_kbps,
                            })
                            .collect(),
                    });
                }
                start = k;
            }
        }
        i = j;
    }
    groups
}

// ------------------------------------------------------------------ формат резервной копии
// Короткие имена полей: история может насчитывать десятки тысяч строк.

#[derive(serde::Serialize, serde::Deserialize)]
struct Backup {
    format: String,
    version: u32,
    app_version: String,
    created_at_ms: i64,
    tracks: Vec<BackupTrack>,
    #[serde(default)]
    favorites: Vec<BackupFavorite>,
    #[serde(default)]
    ratings: Vec<BackupRating>,
    #[serde(default)]
    history: Vec<BackupHistory>,
    #[serde(default)]
    playlists: Vec<BackupPlaylist>,
    #[serde(default)]
    settings: Vec<(String, String)>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct BackupTrack {
    title: String,
    artist: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    album: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    duration_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    isrc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    external_id: Option<String>,
}

impl From<TrackRef> for BackupTrack {
    fn from(t: TrackRef) -> Self {
        Self {
            title: t.title,
            artist: t.artist,
            album: t.album,
            duration_ms: t.duration_ms,
            isrc: t.isrc,
            path: t.path,
            provider: t.provider,
            external_id: t.external_id,
        }
    }
}

impl From<BackupTrack> for TrackRef {
    fn from(t: BackupTrack) -> Self {
        Self {
            title: t.title,
            artist: t.artist,
            album: t.album,
            duration_ms: t.duration_ms,
            isrc: t.isrc,
            path: t.path,
            provider: t.provider,
            external_id: t.external_id,
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct BackupFavorite {
    t: usize,
    added_at: i64,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct BackupRating {
    t: usize,
    rating: u8,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct BackupHistory {
    t: usize,
    at: i64,
    ms: i64,
    done: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct BackupPlaylist {
    name: String,
    items: Vec<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(title: &str, dur: u32, path: &str) -> storage::LocalFileInfo {
        storage::LocalFileInfo {
            recording_id: RecordingId(1),
            title: title.into(),
            title_norm: title.to_lowercase(),
            artist: "A".into(),
            artist_norm: "a".into(),
            album: String::new(),
            duration_ms: Some(dur),
            path: path.into(),
            size_bytes: 1,
            codec: None,
            bitrate_kbps: None,
        }
    }

    #[test]
    fn duplicates_split_by_duration() {
        let rows = vec![
            row("Song", 180_000, "a"),
            row("Song", 181_000, "b"),
            row("Song", 300_000, "c"), // другая версия (длинная), не дубликат
            row("Other", 200_000, "d"),
            row("Other", 200_500, "e"),
        ];
        let g = group_duplicates(rows);
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].files.len(), 2);
        assert_eq!(g[1].title, "Other");
    }

    #[test]
    fn merge_clears_differing_fields() {
        let a = TagFields { album: "X".into(), year: "2000".into(), ..TagFields::default() };
        let b = TagFields { album: "X".into(), year: "2001".into(), ..TagFields::default() };
        let m = merge_fields(a, &b);
        assert_eq!(m.album, "X");
        assert_eq!(m.year, "");
    }
}
