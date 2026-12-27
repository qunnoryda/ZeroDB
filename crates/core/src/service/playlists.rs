//! Плейлисты и импорт. Дочерний модуль `service`: работает с полями `Core`.
//!
//! Импорт:
//! 1. `ImportFile` — разбор файла в отдельном потоке (`playlist-io`) → `ImportMsg::Parsed`.
//! 2. Ядро берёт снимок фонотеки (`local_match_pool`, `local_path_index`) и сохранённые сопоставления
//!    и отдаёт их рабочему потоку (`import_match::match_all`): 500 строк не держат актор.
//! 3. `ImportMsg::Matched` — запись плейлиста, строк «только метаданные» и `track_mappings`, отчёт.

use core_model::i18n::{tr, trf};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use core_model::*;
use serde::{Deserialize, Serialize};
use storage::{NewPlaylistItem, TrackMapping, match_status};

use super::{Core, Msg};
use crate::downloads::is_in_flight;
use crate::import_match::{LineMatch, LocalIndex, Progress, match_all};

/// Интервал между событиями прогресса импорта (≤ 4 Гц).
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
/// Номера поисков вариантов для строки отчёта: отдельный диапазон, чтобы не пересекаться с UI.
const MATCH_SEARCH_BASE: u64 = 1 << 62;

/// Сообщения потоков импорта в актор ядра.
pub(super) enum ImportMsg {
    Parsed { job: ImportJobId, path: String, name: Option<String>, parsed: ParsedPlaylist },
    Failed { job: ImportJobId, message: String },
    Progress { job: ImportJobId, progress: Progress },
    Matched { job: ImportJobId, data: Box<MatchedImport> },
}

pub(super) struct MatchedImport {
    parsed: ParsedPlaylist,
    keys: Vec<String>,
    results: Vec<LineMatch>,
}

/// Активное задание импорта.
pub(super) struct ImportJob {
    id: ImportJobId,
    cancel: Arc<AtomicBool>,
    /// Просмотр, в который встанут строки файла (создаётся после разбора).
    playlist: Option<PlaylistId>,
}

/// Идущая загрузка плейлиста сервиса в просмотр.
pub(super) struct AdapterLoad {
    adapter_id: String,
    service: String,
    id_or_url: String,
    playlist: PlaylistId,
}

/// Состояние плейлистов в ядре.
#[derive(Default)]
pub(super) struct PlaylistState {
    next_job: u64,
    job: Option<ImportJob>,
    /// Открытый в UI плейлист: после изменений ему шлётся `Detail`.
    pub(super) open: Option<PlaylistId>,
    /// Поиск вариантов для строки отчёта.
    match_search: Option<(SearchRequestId, PlaylistItemId)>,
    next_search: u64,
    /// Обновление метаданных плейлиста (`RefreshMetadata`).
    pub(super) refresh: Option<PlaylistRefresh>,
    /// Идущее «Скачать всё».
    pub(super) download: Option<PlaylistDownload>,
    /// Плейлист, из которого собрана текущая очередь (сбрасывается при любой другой смене очереди).
    pub(super) context: Option<PlaylistContext>,
    /// Открытый просмотр, ещё не добавленный в фонотеку (один: новый заменяет прежний).
    preview: Option<PlaylistId>,
    /// Загрузки плейлистов сервисов в просмотры.
    adapter_loads: Vec<AdapterLoad>,
}

/// Очередь собрана из плейлиста: вхождение очереди → элемент плейлиста.
pub(super) struct PlaylistContext {
    pub(super) playlist_id: PlaylistId,
    pub(super) items: HashMap<QueueEntryId, PlaylistItemId>,
}

/// Ключ `kv_settings` с элементом, на котором остановился плейлист (пустое значение — «нет»).
fn resume_key(id: PlaylistId) -> String {
    format!("playlist.resume.{}", id.0)
}

/// «Скачать всё»: кандидаты, чьих загрузок ещё ждём.
pub(super) struct PlaylistDownload {
    pub(super) playlist_id: PlaylistId,
    pub(super) waiting: HashSet<CandidateId>,
    /// Загрузки, начатые не «Скачать всё» (или нужные и без него): его отмена их не прерывает.
    pub(super) foreign: HashSet<CandidateId>,
    pub(super) total: u32,
    pub(super) done: u32,
    pub(super) failed: u32,
    /// Идёт постановка в «Скачать всё»: прогресс не публикуется до конца цикла (`download_all`).
    pub(super) filling: bool,
}

/// Обновление метаданных плейлиста: в работе одновременно до `REFRESH_IN_FLIGHT` записей;
/// следующая ставится, когда пришли ответы о тексте и обложке одной из них.
pub(super) struct PlaylistRefresh {
    pub(super) playlist_id: PlaylistId,
    pub(super) queue: VecDeque<RecordingId>,
    pub(super) total: u32,
    pub(super) done: u32,
    /// Записи в работе и сколько ответов обогащения от каждой ещё ждём.
    pub(super) current: Vec<(RecordingId, u8)>,
}

/// Сколько записей плейлиста обновляется одновременно (по числу потоков обогащения).
const REFRESH_IN_FLIGHT: usize = crate::enrich::ENRICH_WORKERS;

/// Строка файла в `playlist_items.raw_import_ref` (JSON).
#[derive(Serialize, Deserialize, Default)]
struct RawLine {
    #[serde(default)]
    n: u32,
    #[serde(default)]
    t: String,
    #[serde(default)]
    a: String,
    #[serde(default)]
    al: String,
    #[serde(default)]
    d: Option<u32>,
    #[serde(default)]
    i: Option<String>,
    #[serde(default)]
    p: Option<String>,
    #[serde(default)]
    u: Option<String>,
}

impl From<&ImportedTrackLine> for RawLine {
    fn from(l: &ImportedTrackLine) -> Self {
        Self {
            n: l.line_no,
            t: l.title.clone(),
            a: l.artist.clone(),
            al: l.album.clone(),
            d: l.duration_ms,
            i: l.isrc.clone(),
            p: l.path.clone(),
            u: l.url.clone(),
        }
    }
}

impl From<RawLine> for ImportedTrackLine {
    fn from(r: RawLine) -> Self {
        Self {
            line_no: r.n,
            title: r.t,
            artist: r.a,
            album: r.al,
            duration_ms: r.d,
            isrc: r.i,
            path: r.p,
            url: r.u,
        }
    }
}

fn raw_to_line(raw: Option<&str>) -> ImportedTrackLine {
    raw.and_then(|s| serde_json::from_str::<RawLine>(s).ok()).map(Into::into).unwrap_or_default()
}

impl Core {
    fn emit_playlist(&self, e: PlaylistEvent) {
        self.emit(CoreEvent::Playlist(e));
    }

    pub(super) fn handle_playlist(&mut self, cmd: PlaylistCommand) {
        use PlaylistCommand as P;
        match cmd {
            P::List => self.send_playlists(),
            P::Open { playlist_id } => {
                self.playlists.open = Some(playlist_id);
                self.send_playlist_detail(playlist_id);
            }
            P::Create { name, recordings } => {
                let name = clean_name(&name);
                match self.db.create_playlist(&name, PlaylistKind::Manual, None) {
                    Ok(id) => {
                        self.add_recordings(id, recordings);
                        self.emit_playlist(PlaylistEvent::Created { playlist_id: id });
                        self.playlist_changed(id);
                    }
                    Err(e) => self.error(trf("Плейлист не создан: {}", &[&e])),
                }
            }
            P::Rename { playlist_id, name } => match self.db.rename_playlist(playlist_id, &clean_name(&name)) {
                Ok(()) => self.playlist_changed(playlist_id),
                Err(e) => self.error(trf("Плейлист не переименован: {}", &[&e])),
            },
            P::Delete { playlist_id } => match self.db.delete_playlist(playlist_id) {
                Ok(()) => {
                    if self.playlists.open == Some(playlist_id) {
                        self.playlists.open = None;
                    }
                    self.save_resume(playlist_id, None);
                    if self.playlists.context.as_ref().is_some_and(|c| c.playlist_id == playlist_id) {
                        self.playlists.context = None;
                    }
                    self.emit_playlist(PlaylistEvent::Deleted { playlist_id });
                    self.send_playlists();
                }
                Err(e) => self.error(trf("Плейлист не удалён: {}", &[&e])),
            },
            P::AddRecordings { playlist_id, recordings } => {
                self.add_recordings(playlist_id, recordings);
                self.playlist_changed(playlist_id);
            }
            P::RemoveItems { playlist_id, item_ids } => match self.db.remove_playlist_items(playlist_id, &item_ids) {
                Ok(()) => self.playlist_changed(playlist_id),
                Err(e) => self.error(trf("Треки не убраны из плейлиста: {}", &[&e])),
            },
            P::MoveItem { playlist_id, item_id, new_index } => {
                match self.db.move_playlist_item(playlist_id, item_id, new_index) {
                    Ok(()) => self.playlist_changed(playlist_id),
                    Err(e) => self.error(trf("Трек не перемещён: {}", &[&e])),
                }
            }
            P::ExportM3u { playlist_id, path } => self.export_m3u(playlist_id, path),
            P::Play { playlist_id, start_item, shuffle } => self.play_playlist(playlist_id, start_item, shuffle),
            P::ImportFile { path, name } => self.start_import(path, name),
            P::CancelImport { job_id } => {
                if let Some(job) = self.playlists.job.take_if(|j| j.id == job_id) {
                    job.cancel.store(true, Ordering::Relaxed);
                    if let Some(p) = job.playlist {
                        self.discard_preview(p);
                    }
                    self.emit_playlist(PlaylistEvent::ImportFailed { job_id, message: tr("Импорт отменён") });
                }
            }
            P::GetImportReport { playlist_id } => match self.import_report(playlist_id) {
                Some(report) => self.emit_playlist(PlaylistEvent::Report { report }),
                None => self.error(tr("Отчёт импорта недоступен")),
            },
            P::ConfirmMatch { item_id } => self.confirm_match(item_id),
            P::RejectMatch { item_id } => self.reject_match(item_id),
            P::FindMatches { item_id } => self.find_matches(item_id),
            P::ChooseMatch { item_id, recording_id, candidate_id } => {
                self.choose_match(item_id, recording_id, candidate_id)
            }
            P::RefreshMetadata { playlist_id } => self.start_playlist_refresh(playlist_id),
            P::DownloadAll { playlist_id } => self.download_all(playlist_id),
            P::AddToFavorites { playlist_id } => self.add_playlist_to_favorites(playlist_id),
            P::KeepPreview { playlist_id } => self.keep_preview(playlist_id),
            P::DiscardPreview { playlist_id } => self.discard_preview(playlist_id),
        }
    }

    // ------------------------------------------------------------------ просмотр

    /// Новый просмотр (прежний, если не добавлен, удаляется). UI получает `PreviewOpened`.
    fn open_preview(&mut self, name: &str, format: Option<PlaylistImportFormat>) -> Option<PlaylistId> {
        if let Some(old) = self.playlists.preview {
            self.discard_preview(old);
        }
        match self.db.create_preview_playlist(&clean_name(name), PlaylistKind::Imported, format) {
            Ok(id) => {
                self.playlists.preview = Some(id);
                self.emit_playlist(PlaylistEvent::PreviewOpened { playlist_id: id });
                Some(id)
            }
            Err(e) => {
                self.error(trf("Плейлист не открыт: {}", &[&e]));
                None
            }
        }
    }

    /// Просмотр для плейлиста сервиса; треки придут в `finish_adapter_import`.
    pub(super) fn open_adapter_preview(&mut self, adapter_id: &str, service: &str, id_or_url: &str, title: &str) -> Option<PlaylistId> {
        let name = if title.trim().is_empty() { format!("Из {}", self.adapters.service_title(adapter_id, service)) } else { title.to_owned() };
        let id = self.open_preview(&name, None)?;
        self.playlists.adapter_loads.push(AdapterLoad {
            adapter_id: adapter_id.to_owned(),
            service: service.to_owned(),
            id_or_url: id_or_url.to_owned(),
            playlist: id,
        });
        Some(id)
    }

    /// Плейлист, ждущий ответа сервиса (запрос снимается); `None` — просмотр уже закрыли.
    pub(super) fn take_adapter_load(&mut self, adapter_id: &str, service: &str, id_or_url: &str) -> Option<PlaylistId> {
        let at = self
            .playlists
            .adapter_loads
            .iter()
            .position(|l| l.adapter_id == adapter_id && l.service == service && l.id_or_url == id_or_url)?;
        Some(self.playlists.adapter_loads.remove(at).playlist)
    }

    /// «Добавить в фонотеку».
    fn keep_preview(&mut self, id: PlaylistId) {
        match self.db.keep_preview_playlist(id) {
            Ok(true) => {
                if self.playlists.preview == Some(id) {
                    self.playlists.preview = None;
                }
                self.emit_playlist(PlaylistEvent::Created { playlist_id: id });
                self.playlist_changed(id);
            }
            Ok(false) => {}
            Err(e) => self.error(trf("Плейлист не добавлен: {}", &[&e])),
        }
    }

    /// Ушли с просмотра: удалить его и отменить его загрузку. Добавленный плейлист не трогается.
    pub(super) fn discard_preview(&mut self, id: PlaylistId) {
        if self.playlists.preview == Some(id) {
            self.playlists.preview = None;
        }
        let adapters = &mut self.adapters;
        self.playlists.adapter_loads.retain(|l| {
            if l.playlist == id {
                adapters.cancel_playlist(&l.adapter_id, &l.service, &l.id_or_url);
            }
            l.playlist != id
        });
        if let Some(job) = self.playlists.job.take_if(|j| j.playlist == Some(id)) {
            job.cancel.store(true, Ordering::Relaxed);
        }
        match self.db.delete_preview_playlist(id) {
            Ok(true) => {
                if self.playlists.open == Some(id) {
                    self.playlists.open = None;
                }
                if self.playlists.context.as_ref().is_some_and(|c| c.playlist_id == id) {
                    self.playlists.context = None;
                }
            }
            Ok(false) => {}
            Err(e) => log::warn!("просмотр плейлиста не удалён: {e}"),
        }
    }

    /// Просмотры, оставшиеся с прошлого запуска (программу закрыли, не уйдя с них).
    pub(super) fn drop_stale_previews(&mut self) {
        for id in self.db.preview_playlist_ids().unwrap_or_default() {
            if let Err(e) = self.db.delete_preview_playlist(id) {
                log::warn!("старый просмотр плейлиста не удалён: {e}");
            }
        }
    }

    /// «Добавить в Избранное» для всего плейлиста (после импорта лайков): только строки с копией.
    fn add_playlist_to_favorites(&mut self, id: PlaylistId) {
        let rows = match self.db.playlist_tracks(id) {
            Ok(rows) => rows,
            Err(e) => {
                self.error(trf("Не удалось изменить избранное: {}", &[&e]));
                return;
            }
        };
        let mut seen = std::collections::HashSet::new();
        let ids: Vec<RecordingId> = rows
            .iter()
            .filter(|r| r.candidate_id.is_some() && r.recording_id.0 > 0)
            .map(|r| r.recording_id)
            .filter(|id| seen.insert(*id))
            .collect();
        match self.db.add_favorites(&ids) {
            Ok(added) => {
                self.send_favorites();
                self.playlist_changed(id);
                self.emit_playlist(PlaylistEvent::AddedToFavorites { playlist_id: id, added, total: ids.len() as u32 });
            }
            Err(e) => self.error(trf("Не удалось изменить избранное: {}", &[&e])),
        }
    }

    // ------------------------------------------------------------------ офлайн

    /// «Скачать всё»: закрепить офлайн сетевые копии строк. Уже локальные и закреплённые строки
    /// считаются `already`, загрузки в процессе — `queued` и не запускаются второй раз.
    fn download_all(&mut self, playlist_id: PlaylistId) {
        // Повторное нажатие во время загрузки — отмена.
        if let Some(d) = self.playlists.download.take() {
            for c in &d.waiting {
                if let Some(cancel) = self.bulk_pending.remove(c) {
                    cancel.store(true, Ordering::SeqCst);
                }
                // Трек запущен отдельно или его ждёт плеер: загрузка остаётся.
                if d.foreign.contains(c) || self.pending.is_some_and(|p| p.candidate_id == *c) {
                    continue;
                }
                if let Some(id) = self.downloads.transfer_for(*c)
                    && self.downloads.row(*c).is_some_and(|r| is_in_flight(r.phase))
                {
                    let _ = self.downloads.cancel(id);
                }
            }
            self.emit_playlist(PlaylistEvent::DownloadProgress {
                playlist_id: d.playlist_id,
                done: d.done,
                failed: d.failed,
                total: d.total,
                running: false,
                downloaded: Vec::new(),
            });
            if d.playlist_id == playlist_id {
                return;
            }
        }
        let tracks = match self.db.playlist_tracks(playlist_id) {
            Ok(t) => t,
            Err(e) => return self.error(trf("Плейлист не прочитан: {}", &[&e])),
        };
        let (mut queued, mut already) = (0u32, 0u32);
        let mut downloaded = Vec::new();
        // Состояние существует до цикла: синхронная замена копии (`substitute`) меняет `waiting` сразу.
        self.playlists.download = Some(PlaylistDownload {
            playlist_id,
            waiting: HashSet::new(),
            foreign: HashSet::new(),
            total: 0,
            done: 0,
            failed: 0,
            filling: true,
        });
        for t in &tracks {
            let Some(candidate) = t.candidate_id else { continue };
            if t.badge == AvailabilityBadge::MetadataOnly {
                continue;
            }
            if self.db.local_path_for_candidate(candidate).ok().flatten().is_some() {
                already += 1;
                continue;
            }
            if self.downloads.is_cached(candidate) {
                self.pin_candidate(candidate, true);
                already += 1;
                downloaded.push(candidate);
                continue;
            }
            if self.playlist_download_wants(candidate) {
                continue;
            }
            if self.downloads.row(candidate).is_some_and(|r| is_in_flight(r.phase)) {
                queued += 1;
                self.playlist_download_add(candidate);
                if let Some(d) = self.playlists.download.as_mut() {
                    d.foreign.insert(candidate);
                }
                continue;
            }
            // Ссылку спрашивает фоновый поток: адаптер может отвечать минутами на трек.
            // Копию ставим в ожидание до запроса: если замена подставится синхронно, она заменит её в `waiting`.
            self.playlist_download_add(candidate);
            if self.queue_pinned_download(candidate, t.recording_id) {
                queued += 1;
            } else {
                self.playlist_download_remove(candidate);
            }
        }
        self.emit_playlist(PlaylistEvent::DownloadAllQueued { playlist_id, queued, already });
        let Some(d) = self.playlists.download.as_mut() else { return };
        d.filling = false;
        d.total = queued;
        // Загрузка могла закончиться прямо здесь (подменённый резолвер в тестах).
        let finished: Vec<CandidateId> = d.waiting.iter().copied().filter(|c| self.downloads.is_cached(*c)).collect();
        for c in &finished {
            d.waiting.remove(c);
            d.done += 1;
        }
        downloaded.extend(finished);
        let running = !d.waiting.is_empty();
        let event = PlaylistEvent::DownloadProgress {
            playlist_id,
            done: d.done,
            failed: d.failed,
            total: queued,
            running,
            downloaded,
        };
        if !running {
            self.playlists.download = None;
        }
        self.emit_playlist(event);
    }

    /// Добавить копию в ожидание «Скачать всё».
    fn playlist_download_add(&mut self, candidate: CandidateId) {
        if let Some(d) = self.playlists.download.as_mut() {
            d.waiting.insert(candidate);
        }
    }

    /// Убрать копию из ожидания «Скачать всё» (постановка не удалась).
    fn playlist_download_remove(&mut self, candidate: CandidateId) {
        if let Some(d) = self.playlists.download.as_mut() {
            d.waiting.remove(&candidate);
        }
    }

    /// Загрузки закончились (`ready` — успешно, `failed` — нет): учесть их в «Скачать всё».
    pub(super) fn playlist_download_progress(&mut self, ready: &[CandidateId], failed: &[CandidateId]) {
        let Some(d) = self.playlists.download.as_mut() else { return };
        let before = d.done;
        let mut downloaded = Vec::new();
        for c in ready {
            if d.waiting.remove(c) {
                d.done += 1;
                downloaded.push(*c);
            }
        }
        for c in failed {
            if d.waiting.remove(c) {
                d.done += 1;
                d.failed += 1;
            }
        }
        if d.done == before || d.filling {
            return;
        }
        let running = !d.waiting.is_empty();
        let event = PlaylistEvent::DownloadProgress {
            playlist_id: d.playlist_id,
            done: d.done,
            failed: d.failed,
            total: d.total,
            running,
            downloaded,
        };
        if !running {
            self.playlists.download = None;
        }
        self.emit_playlist(event);
    }

    /// Кандидат всё ещё ждёт загрузки в «Скачать всё» (не отменён).
    pub(super) fn playlist_download_wants(&self, candidate: CandidateId) -> bool {
        self.playlists.download.as_ref().is_some_and(|d| d.waiting.contains(&candidate))
    }

    // ------------------------------------------------------------------ обновление метаданных

    /// Начать обновление плейлиста; повторная команда для того же плейлиста — отмена.
    fn start_playlist_refresh(&mut self, playlist_id: PlaylistId) {
        if let Some(r) = self.playlists.refresh.take() {
            self.emit_playlist(PlaylistEvent::RefreshProgress {
                playlist_id: r.playlist_id,
                done: r.done,
                total: r.total,
                cancelled: true,
            });
            if r.playlist_id == playlist_id {
                return;
            }
        }
        if !self.online_metadata {
            return self.error(tr("Обновление недоступно: поиск метаданных в сети выключен в настройках"));
        }
        let tracks = match self.db.playlist_tracks(playlist_id) {
            Ok(t) => t,
            Err(e) => return self.error(trf("Плейлист не прочитан: {}", &[&e])),
        };
        let mut queue: VecDeque<RecordingId> = VecDeque::with_capacity(tracks.len());
        for t in &tracks {
            if !queue.contains(&t.recording_id) {
                queue.push_back(t.recording_id);
            }
        }
        let total = queue.len() as u32;
        self.emit_playlist(PlaylistEvent::RefreshProgress { playlist_id, done: 0, total, cancelled: false });
        if total == 0 {
            return;
        }
        self.playlists.refresh = Some(PlaylistRefresh { playlist_id, queue, total, done: 0, current: Vec::new() });
        self.pump_playlist_refresh();
    }

    /// Ставит задания для следующих записей, пока в работе меньше `REFRESH_IN_FLIGHT`.
    pub(super) fn pump_playlist_refresh(&mut self) {
        loop {
            let Some(r) = self.playlists.refresh.as_mut() else { return };
            if r.current.len() >= REFRESH_IN_FLIGHT {
                return;
            }
            let Some(id) = r.queue.pop_front() else {
                if !r.current.is_empty() {
                    return;
                }
                let (playlist_id, total) = (r.playlist_id, r.total);
                self.playlists.refresh = None;
                self.emit_playlist(PlaylistEvent::RefreshProgress { playlist_id, done: total, total, cancelled: false });
                // Новые названия, обложки и исполнители — в открытом плейлисте и в списках.
                self.playlist_changed(playlist_id);
                self.flush_library_lists(true);
                return;
            };
            let jobs = self.submit_refresh_jobs(id);
            let Some(r) = self.playlists.refresh.as_mut() else { return };
            if jobs > 0 {
                r.current.push((id, jobs));
                continue;
            }
            r.done += 1;
            let (playlist_id, done, total) = (r.playlist_id, r.done, r.total);
            self.emit_playlist(PlaylistEvent::RefreshProgress { playlist_id, done, total, cancelled: false });
        }
    }

    /// Пришёл ответ обогащения о записи: если это текущая запись обновления — учесть его.
    pub(super) fn playlist_refresh_answer(&mut self, recording_id: RecordingId) {
        let Some(r) = self.playlists.refresh.as_mut() else { return };
        let Some(i) = r.current.iter().position(|(id, _)| *id == recording_id) else { return };
        let left = &mut r.current[i].1;
        *left = left.saturating_sub(1);
        if *left > 0 {
            return;
        }
        r.current.swap_remove(i);
        r.done += 1;
        let (playlist_id, done, total) = (r.playlist_id, r.done, r.total);
        self.emit_playlist(PlaylistEvent::RefreshProgress { playlist_id, done, total, cancelled: false });
        self.pump_playlist_refresh();
    }

    /// Сеть выключили или ядро сбросило очередь обогащения: обновление прерывается.
    pub(super) fn cancel_playlist_refresh(&mut self) {
        if let Some(r) = self.playlists.refresh.take() {
            self.emit_playlist(PlaylistEvent::RefreshProgress {
                playlist_id: r.playlist_id,
                done: r.done,
                total: r.total,
                cancelled: true,
            });
        }
    }

    // ------------------------------------------------------------------ экспорт

    /// M3U8 с локальными файлами строк; сетевые копии и «только метаданные» пропускаются.
    fn export_m3u(&self, playlist_id: PlaylistId, path: String) {
        let (row, items) = match (self.db.playlist_row(playlist_id), self.db.playlist_tracks(playlist_id)) {
            (Ok(Some(row)), Ok(items)) => (row, items),
            (Ok(None), _) => return self.error(tr("Плейлист не найден")),
            (Err(e), _) | (_, Err(e)) => return self.error(trf("Плейлист не экспортирован: {}", &[&e])),
        };
        let mut lines = Vec::with_capacity(items.len());
        let mut skipped = 0u32;
        for (i, t) in items.iter().enumerate() {
            let local = t.candidate_id.and_then(|c| self.db.local_path_for_candidate(c).ok().flatten());
            let Some(file) = local else {
                skipped += 1;
                continue;
            };
            lines.push(ImportedTrackLine {
                line_no: (i + 1) as u32,
                title: t.title.clone(),
                artist: t.artist.clone(),
                album: t.album.clone(),
                duration_ms: t.duration_ms,
                path: Some(file),
                ..Default::default()
            });
        }
        let text = playlist_io::write_m3u(&row.name, &lines);
        match std::fs::write(&path, text) {
            Ok(()) => self.emit_playlist(PlaylistEvent::Exported {
                playlist_id,
                path,
                written: lines.len() as u32,
                skipped,
            }),
            Err(e) => self.error(trf("Плейлист не сохранён в файл: {}", &[&e])),
        }
    }

    // ------------------------------------------------------------------ списки

    pub(super) fn send_playlists(&self) {
        match self.db.list_playlists() {
            Ok(rows) => self.emit_playlist(PlaylistEvent::List { rows }),
            Err(e) => self.error(trf("Плейлисты не прочитаны: {}", &[&e])),
        }
    }

    fn send_playlist_detail(&self, id: PlaylistId) {
        let row = match self.db.playlist_row(id) {
            Ok(Some(row)) => row,
            Ok(None) => return self.emit_playlist(PlaylistEvent::Deleted { playlist_id: id }),
            Err(e) => return self.error(trf("Плейлист не прочитан: {}", &[&e])),
        };
        match self.db.playlist_tracks(id) {
            Ok(mut items) => {
                // Хранилище не знает об аудиокеше: скачанные сетевые копии отмечаем здесь.
                for t in &mut items {
                    if t.badge == AvailabilityBadge::Downloadable
                        && let Some(c) = t.candidate_id
                        && self.downloads.is_cached(c)
                    {
                        t.badge = AvailabilityBadge::CachedReady;
                    }
                }
                self.emit_playlist(PlaylistEvent::Detail { playlist: row, items })
            }
            Err(e) => self.error(trf("Плейлист не прочитан: {}", &[&e])),
        }
    }

    /// После изменения плейлиста: список и (если открыт) содержимое.
    pub(super) fn playlist_changed(&self, id: PlaylistId) {
        self.send_playlists();
        if self.playlists.open == Some(id) {
            self.send_playlist_detail(id);
        }
    }

    fn add_recordings(&mut self, id: PlaylistId, recordings: Vec<(RecordingId, Option<CandidateId>)>) {
        let mut items = Vec::with_capacity(recordings.len());
        for (recording, candidate) in recordings {
            let Some((recording_id, preferred_candidate_id)) = self.promote_for_queue(recording, candidate) else {
                continue;
            };
            items.push(NewPlaylistItem { recording_id, preferred_candidate_id, source_key: None, raw_import_ref: None });
        }
        if items.is_empty() {
            return;
        }
        let added = if self.ui_prefs.playlist_add_top {
            self.db.add_playlist_items_front(id, &items)
        } else {
            self.db.add_playlist_items(id, &items)
        };
        if let Err(e) = added {
            self.error(trf("Треки не добавлены в плейлист: {}", &[&e]));
        }
    }

    fn play_playlist(&mut self, id: PlaylistId, start_item: Option<PlaylistItemId>, shuffle: bool) {
        let tracks = match self.db.playlist_tracks(id) {
            Ok(t) => t,
            Err(e) => return self.error(trf("Плейлист не прочитан: {}", &[&e])),
        };
        let playable: Vec<&PlaylistTrackRow> =
            tracks.iter().filter(|t| t.candidate_id.is_some() && t.badge != AvailabilityBadge::MetadataOnly).collect();
        if playable.is_empty() {
            return self.error(tr("В плейлисте нет треков, которые можно сыграть"));
        }
        // Без явного элемента и без перемешивания — продолжаем с того трека, на котором остановились.
        let start_item = start_item.or_else(|| {
            if shuffle {
                return None;
            }
            self.resume_item(id).filter(|item| playable.iter().any(|t| t.item_id == *item))
        });
        self.handle_ui(UiCommand::ClearQueue { keep_active: false });
        let mut start = None;
        let mut items = HashMap::new();
        for t in &playable {
            let entry = self.queue.append(t.recording_id, t.candidate_id);
            items.insert(entry, t.item_id);
            if start_item == Some(t.item_id) {
                start = Some(entry);
            }
        }
        // Заполняем после ClearQueue, который сбрасывает контекст.
        self.playlists.context = Some(PlaylistContext { playlist_id: id, items });
        self.queue.set_shuffle(shuffle);
        let start = start.or_else(|| {
            let entries = self.queue.entries();
            let index = if shuffle { pseudo_random(entries.len()) } else { 0 };
            entries.get(index).map(|e| e.entry_id)
        });
        self.queue_reset();
        if let Some(entry) = start {
            self.play_entry(entry);
        }
        self.playback_changed();
    }

    /// Элемент, на котором плейлист остановился в прошлый раз (`playlist.resume.<id>`).
    pub(super) fn resume_item(&self, id: PlaylistId) -> Option<PlaylistItemId> {
        let value = self.db.get_setting(&resume_key(id)).ok().flatten()?;
        value.parse::<i64>().ok().map(PlaylistItemId)
    }

    /// Запоминает (или стирает, если `item` = None) элемент, с которого продолжить плейлист.
    pub(super) fn save_resume(&self, id: PlaylistId, item: Option<PlaylistItemId>) {
        let value = item.map(|i| i.0.to_string()).unwrap_or_default();
        if let Err(e) = self.db.set_setting(&resume_key(id), &value) {
            log::warn!("позиция плейлиста не сохранена: {e}");
        }
    }

    /// Начат трек очереди: если он из плейлиста — запоминаем элемент.
    pub(super) fn note_playlist_track(&self, entry: QueueEntryId) {
        let Some(ctx) = &self.playlists.context else { return };
        if let Some(item) = ctx.items.get(&entry) {
            self.save_resume(ctx.playlist_id, Some(*item));
        }
    }

    /// Очередь доиграла до конца естественно: активный трек был из плейлиста — начинать с начала в следующий раз.
    pub(super) fn finish_playlist_context(&self) {
        let Some(ctx) = &self.playlists.context else { return };
        let Some(active) = self.queue.active_id() else { return };
        if ctx.items.contains_key(&active) {
            self.save_resume(ctx.playlist_id, None);
        }
    }

    // ------------------------------------------------------------------ импорт

    fn start_import(&mut self, path: String, name: Option<String>) {
        if let Some(old) = self.playlists.job.take() {
            old.cancel.store(true, Ordering::Relaxed);
            self.emit_playlist(PlaylistEvent::ImportFailed { job_id: old.id, message: tr("Импорт отменён") });
        }
        self.playlists.next_job += 1;
        let job = ImportJobId(self.playlists.next_job);
        let cancel = Arc::new(AtomicBool::new(false));
        self.playlists.job = Some(ImportJob { id: job, cancel: cancel.clone(), playlist: None });
        let tx = self.self_tx.clone();
        let spawned = thread::Builder::new().name("playlist-parse".into()).spawn(move || {
            let msg = match playlist_io::parse_file(std::path::Path::new(&path)) {
                Ok(parsed) => ImportMsg::Parsed { job, path, name, parsed },
                Err(e) => ImportMsg::Failed { job, message: e.to_string() },
            };
            if !cancel.load(Ordering::Relaxed) {
                let _ = tx.send(Msg::Import(msg));
            }
        });
        if let Err(e) = spawned {
            self.playlists.job = None;
            self.emit_playlist(PlaylistEvent::ImportFailed { job_id: job, message: trf("Импорт не запущен: {}", &[&e]) });
        }
    }

    fn is_current_job(&self, job: ImportJobId) -> bool {
        self.playlists.job.as_ref().is_some_and(|j| j.id == job && !j.cancel.load(Ordering::Relaxed))
    }

    pub(super) fn handle_import(&mut self, msg: ImportMsg) {
        match msg {
            ImportMsg::Failed { job, message } => {
                if self.is_current_job(job) {
                    self.playlists.job = None;
                    self.emit_playlist(PlaylistEvent::ImportFailed { job_id: job, message });
                }
            }
            ImportMsg::Parsed { job, path, name, parsed } => {
                if self.is_current_job(job) {
                    self.begin_matching(job, path, name, parsed);
                }
            }
            ImportMsg::Progress { job, progress } => {
                if self.is_current_job(job) {
                    self.emit_playlist(PlaylistEvent::ImportProgress {
                        job_id: job,
                        processed: progress.processed,
                        total: progress.total,
                        found: progress.found,
                        doubtful: progress.doubtful,
                        not_found: progress.not_found,
                    });
                }
            }
            ImportMsg::Matched { job, data } => {
                if self.is_current_job(job)
                    && let Some(playlist) = self.playlists.job.take().and_then(|j| j.playlist)
                {
                    self.finish_import(job, playlist, *data);
                }
            }
        }
    }

    fn begin_matching(&mut self, job: ImportJobId, path: String, name: Option<String>, parsed: ParsedPlaylist) {
        let total = parsed.lines.len() as u32;
        let name = clean_name(name.as_deref().or(parsed.name.as_deref()).unwrap_or(""));
        // экран плейлиста открывается сразу, строки встанут после сопоставления
        let Some(playlist) = self.open_preview(&name, Some(parsed.format)) else {
            self.playlists.job = None;
            return self.emit_playlist(PlaylistEvent::ImportFailed { job_id: job, message: tr("Плейлист не открыт") });
        };
        if let Some(j) = self.playlists.job.as_mut() {
            j.playlist = Some(playlist);
        }
        self.emit_playlist(PlaylistEvent::ImportStarted { job_id: job, path, total });
        let keys: Vec<String> = parsed.lines.iter().map(playlist_io::source_key).collect();
        let snapshot = (|| -> storage::Result<_> {
            Ok((self.db.track_mappings_for(&keys)?, self.db.local_match_pool()?, self.db.local_path_index()?))
        })();
        let (existing, pool, paths) = match snapshot {
            Ok(s) => s,
            Err(e) => {
                self.playlists.job = None;
                let message = trf("Фонотека не прочитана: {}", &[&e]);
                return self.emit_playlist(PlaylistEvent::ImportFailed { job_id: job, message });
            }
        };
        let Some(cancel) = self.playlists.job.as_ref().map(|j| j.cancel.clone()) else { return };
        let tx = self.self_tx.clone();
        let spawned = thread::Builder::new().name("playlist-match".into()).spawn(move || {
            let index = LocalIndex::new(pool, paths);
            let mut last = Instant::now();
            let progress_tx = tx.clone();
            let mut on_progress = |p: &Progress| {
                if last.elapsed() >= PROGRESS_INTERVAL || p.processed == p.total {
                    last = Instant::now();
                    let progress = Progress { ..*p };
                    let _ = progress_tx.send(Msg::Import(ImportMsg::Progress { job, progress }));
                }
            };
            let Some(results) = match_all(&index, &parsed.lines, &keys, &existing, &cancel, &mut on_progress) else {
                return;
            };
            let data = Box::new(MatchedImport { parsed, keys, results });
            let _ = tx.send(Msg::Import(ImportMsg::Matched { job, data }));
        });
        if let Err(e) = spawned {
            self.playlists.job = None;
            self.emit_playlist(PlaylistEvent::ImportFailed { job_id: job, message: trf("Импорт не запущен: {}", &[&e]) });
        }
    }

    fn finish_import(&mut self, job: ImportJobId, playlist_id: PlaylistId, data: MatchedImport) {
        let MatchedImport { parsed, keys, results } = data;
        let fail = |core: &mut Self, e: storage::StorageError| {
            core.discard_preview(playlist_id);
            core.emit_playlist(PlaylistEvent::ImportFailed { job_id: job, message: trf("Плейлист не сохранён: {}", &[&e]) });
        };
        // Одинаковые строки файла (один ключ) делят одну запись «только метаданные».
        let mut placeholders: HashMap<&str, RecordingId> = HashMap::new();
        let mut items = Vec::with_capacity(parsed.lines.len());
        for ((line, key), result) in parsed.lines.iter().zip(&keys).zip(&results) {
            let (recording_id, candidate_id) = match result.recording_id {
                Some(r) if result.method != MatchMethod::None => (r, result.candidate_id),
                reused => {
                    let recording = match (reused, placeholders.get(key.as_str())) {
                        // Сохранённое «не найдено» уже указывает на запись «только метаданные».
                        (Some(r), _) if result.reused => r,
                        (_, Some(r)) => *r,
                        _ => match self.insert_placeholder(line, parsed.format) {
                            Ok(r) => r,
                            Err(e) => return fail(self, e),
                        },
                    };
                    placeholders.insert(key, recording);
                    (recording, None)
                }
            };
            if !result.reused {
                let mapping = TrackMapping {
                    source_key: key.clone(),
                    recording_id,
                    confidence: result.confidence,
                    method: result.method,
                    verified_by_user: false,
                };
                if let Err(e) = self.db.upsert_track_mapping(&mapping, false) {
                    log::warn!("сопоставление не сохранено: {e}");
                }
            }
            items.push(NewPlaylistItem {
                recording_id,
                preferred_candidate_id: candidate_id,
                source_key: Some(key.clone()),
                raw_import_ref: serde_json::to_string(&RawLine::from(line)).ok(),
            });
        }
        if let Err(e) = self.db.add_playlist_items(playlist_id, &items) {
            return fail(self, e);
        }
        let report = self.import_report_with_skipped(playlist_id, parsed.skipped);
        // просмотр: в фонотеку попадёт по «Добавить в фонотеку»
        self.playlist_changed(playlist_id);
        match report {
            Some(report) => self.emit_playlist(PlaylistEvent::ImportFinished { job_id: job, report }),
            None => self.emit_playlist(PlaylistEvent::ImportFailed {
                job_id: job,
                message: tr("Плейлист сохранён, но отчёт не собран"),
            }),
        }
    }

    fn insert_placeholder(&self, line: &ImportedTrackLine, format: PlaylistImportFormat) -> storage::Result<RecordingId> {
        let title = if line.title.trim().is_empty() { "Без названия" } else { line.title.trim() };
        self.db.insert_placeholder_recording(
            title,
            line.artist.trim(),
            line.album.trim(),
            line.duration_ms,
            line.isrc.as_deref(),
            format,
        )
    }

    // ------------------------------------------------------------------ отчёт

    fn import_report(&self, id: PlaylistId) -> Option<ImportReport> {
        self.import_report_with_skipped(id, 0)
    }

    fn import_report_with_skipped(&self, id: PlaylistId, skipped: u32) -> Option<ImportReport> {
        let playlist = self.db.playlist_row(id).ok().flatten()?;
        // У ручного плейлиста файла не было: отчёт нужен ему, чтобы выбрать копию для строки («Найти»).
        let format = playlist.import_format.unwrap_or(PlaylistImportFormat::Csv);
        let records = self.db.playlist_item_records(id).ok()?;
        let tracks: HashMap<PlaylistItemId, PlaylistTrackRow> =
            self.db.playlist_tracks(id).ok()?.into_iter().map(|t| (t.item_id, t)).collect();
        let keys: Vec<String> = records.iter().filter_map(|r| r.source_key.clone()).collect();
        let mappings = self.db.track_mappings_for(&keys).ok()?;
        let mut report = ImportReport {
            playlist_id: id,
            playlist_name: playlist.name,
            format,
            total: 0,
            found: 0,
            doubtful: 0,
            not_found: 0,
            skipped,
            rows: Vec::with_capacity(records.len()),
        };
        for record in &records {
            let Some(row) = report_row(record, &mappings, &tracks) else { continue };
            report.total += 1;
            match row.status {
                MatchStatus::Doubtful => report.doubtful += 1,
                MatchStatus::NotFound => report.not_found += 1,
                MatchStatus::Auto | MatchStatus::Confirmed => report.found += 1,
            }
            report.rows.push(row);
        }
        Some(report)
    }

    fn emit_report_row(&self, item_id: PlaylistItemId) {
        let Some(record) = self.db.playlist_item(item_id).ok().flatten() else { return };
        let playlist_id = record.playlist_id;
        let keys: Vec<String> = record.source_key.iter().cloned().collect();
        let mappings = self.db.track_mappings_for(&keys).unwrap_or_default();
        let tracks: HashMap<PlaylistItemId, PlaylistTrackRow> = self
            .db
            .playlist_tracks(playlist_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|t| t.item_id == item_id)
            .map(|t| (t.item_id, t))
            .collect();
        if let Some(row) = report_row(&record, &mappings, &tracks) {
            self.emit_playlist(PlaylistEvent::ReportRowUpdated { playlist_id, row: Box::new(row) });
        }
        self.playlist_changed(playlist_id);
    }

    // ------------------------------------------------------------------ решения пользователя

    /// Строка плейлиста; `None` (с сообщением) — её уже нет.
    fn item_record(&self, item_id: PlaylistItemId) -> Option<storage::PlaylistItemRecord> {
        match self.db.playlist_item(item_id) {
            Ok(Some(r)) => Some(r),
            Ok(None) => {
                self.error(tr("Строка плейлиста не найдена"));
                None
            }
            Err(e) => {
                self.error(trf("Строка плейлиста не прочитана: {}", &[&e]));
                None
            }
        }
    }

    /// Строка импорта и её ключ; `None` (с сообщением) — строка не из импорта.
    fn imported_item(&self, item_id: PlaylistItemId) -> Option<(storage::PlaylistItemRecord, String)> {
        let record = self.item_record(item_id)?;
        let Some(key) = record.source_key.clone() else {
            self.error(tr("Строка добавлена вручную: сопоставлять нечего"));
            return None;
        };
        Some((record, key))
    }

    fn save_user_mapping(&self, mapping: TrackMapping) -> bool {
        match self.db.upsert_track_mapping(&mapping, true) {
            Ok(_) => true,
            Err(e) => {
                self.error(trf("Решение не сохранено: {}", &[&e]));
                false
            }
        }
    }

    fn confirm_match(&mut self, item_id: PlaylistItemId) {
        let Some((record, key)) = self.imported_item(item_id) else { return };
        let current = self.db.track_mapping(&key).ok().flatten();
        let mapping = match current {
            Some(m) if m.recording_id == record.recording_id && m.method != MatchMethod::None => {
                TrackMapping { verified_by_user: true, ..m }
            }
            _ => TrackMapping {
                source_key: key,
                recording_id: record.recording_id,
                confidence: 1.0,
                method: MatchMethod::Manual,
                verified_by_user: true,
            },
        };
        if self.save_user_mapping(mapping) {
            self.emit_report_row(item_id);
        }
    }

    fn reject_match(&mut self, item_id: PlaylistItemId) {
        let Some((record, key)) = self.imported_item(item_id) else { return };
        let line = raw_to_line(record.raw_import_ref.as_deref());
        let format = self
            .db
            .playlist_row(record.playlist_id)
            .ok()
            .flatten()
            .and_then(|p| p.import_format)
            .unwrap_or(PlaylistImportFormat::Csv);
        let placeholder = match self.insert_placeholder(&line, format) {
            Ok(r) => r,
            Err(e) => return self.error(trf("Решение не сохранено: {}", &[&e])),
        };
        if let Err(e) = self.db.set_playlist_item_recording(item_id, placeholder, None) {
            return self.error(trf("Решение не сохранено: {}", &[&e]));
        }
        let mapping = TrackMapping {
            source_key: key,
            recording_id: placeholder,
            confidence: 0.0,
            method: MatchMethod::None,
            verified_by_user: true,
        };
        if self.save_user_mapping(mapping) {
            self.emit_report_row(item_id);
        }
    }

    fn choose_match(&mut self, item_id: PlaylistItemId, recording: RecordingId, candidate: Option<CandidateId>) {
        let Some(record) = self.item_record(item_id) else { return };
        let Some((recording_id, candidate_id)) = self.promote_for_queue(recording, candidate) else { return };
        if let Err(e) = self.db.set_playlist_item_recording(item_id, recording_id, candidate_id) {
            return self.error(trf("Решение не сохранено: {}", &[&e]));
        }
        // Строка не из файла (добавлена вручную, пришла с телефона): сопоставление запоминать не для чего.
        let Some(key) = record.source_key else { return self.emit_report_row(item_id) };
        let mapping =
            TrackMapping { source_key: key, recording_id, confidence: 1.0, method: MatchMethod::Manual, verified_by_user: true };
        if self.save_user_mapping(mapping) {
            self.emit_report_row(item_id);
        }
    }

    /// Варианты для строки: обычный единый поиск по «исполнитель название», выдача уходит в `MatchOptions`.
    fn find_matches(&mut self, item_id: PlaylistItemId) {
        let Some(record) = self.item_record(item_id) else { return };
        let (title, artist) = if record.source_key.is_some() {
            let line = raw_to_line(record.raw_import_ref.as_deref());
            (line.title, line.artist)
        } else {
            let meta = self.db.recording_meta(record.recording_id).ok().flatten();
            meta.map(|m| (m.title, m.artist)).unwrap_or_default()
        };
        // Без «(Radio Edit)», «[Live]» и т.п.: поиск фонотеки требует все слова запроса, а другая
        // версия трека — как раз то, что пользователь ищет здесь.
        let query = format!("{} {}", first_artist(&artist), base_title(&title)).trim().to_string();
        if query.is_empty() {
            return self.emit_playlist(PlaylistEvent::MatchOptions { item_id, rows: Vec::new(), done: true });
        }
        self.playlists.next_search += 1;
        let request_id = SearchRequestId(MATCH_SEARCH_BASE + self.playlists.next_search);
        self.playlists.match_search = Some((request_id, item_id));
        let events = self.remote.start_match_search(&self.db, request_id, &query);
        self.emit_all(events);
    }

    /// Перехват выдачи поиска вариантов: `SearchBatch` с нашим номером превращается в `MatchOptions`.
    pub(super) fn route_search_events(&self, events: Vec<CoreEvent>) -> Vec<CoreEvent> {
        let Some((request, item_id)) = self.playlists.match_search else { return events };
        events
            .into_iter()
            .map(|e| match e {
                CoreEvent::SearchBatch { request_id, rows, all_providers_done, .. } if request_id == request => {
                    CoreEvent::Playlist(PlaylistEvent::MatchOptions { item_id, rows, done: all_providers_done })
                }
                other => other,
            })
            .collect()
    }
}

/// Строка не из файла (добавлена вручную, пришла синхронизацией): описание берётся из самой записи,
/// без копии она «не найдена», с копией — выбрана пользователем (доступна «Другая копия»).
fn manual_report_row(record: &storage::PlaylistItemRecord, track: &PlaylistTrackRow) -> Option<ImportReportRow> {
    let line = ImportedTrackLine {
        line_no: record.position + 1,
        title: track.title.clone(),
        artist: track.artist.clone(),
        album: track.album.clone(),
        duration_ms: track.duration_ms,
        isrc: None,
        path: None,
        url: None,
    };
    let (status, method, confidence, matched) = if track.candidate_id.is_some() {
        (MatchStatus::Confirmed, MatchMethod::Manual, 1.0, Some(track.clone()))
    } else {
        (MatchStatus::NotFound, MatchMethod::None, 0.0, None)
    };
    Some(ImportReportRow { item_id: record.item_id, line, status, method, confidence, matched })
}

fn report_row(
    record: &storage::PlaylistItemRecord,
    mappings: &HashMap<String, TrackMapping>,
    tracks: &HashMap<PlaylistItemId, PlaylistTrackRow>,
) -> Option<ImportReportRow> {
    let Some(key) = record.source_key.as_ref() else {
        return manual_report_row(record, tracks.get(&record.item_id)?);
    };
    let line = raw_to_line(record.raw_import_ref.as_deref());
    let (status, method, confidence) = match mappings.get(key) {
        // Строка связана не с той записью, на которую указывает сопоставление (например, выбрана
        // другая копия в другом плейлисте) — показываем её как выбранную пользователем.
        Some(m) if m.recording_id != record.recording_id && m.method != MatchMethod::None => {
            (MatchStatus::Confirmed, MatchMethod::Manual, 1.0)
        }
        Some(m) => (match_status(m.method, m.confidence, m.verified_by_user), m.method, m.confidence),
        None => (MatchStatus::NotFound, MatchMethod::None, 0.0),
    };
    let matched = if status == MatchStatus::NotFound { None } else { tracks.get(&record.item_id).cloned() };
    Some(ImportReportRow { item_id: record.item_id, line, status, method, confidence, matched })
}

fn clean_name(name: &str) -> String {
    let name = name.trim();
    if name.is_empty() { "Новый плейлист".to_string() } else { name.chars().take(200).collect() }
}

/// Название без частей в скобках и без хвоста « - …» (метки версии).
fn base_title(title: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    for ch in title.chars() {
        match ch {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    let out = out.split(" - ").next().unwrap_or("").trim().to_string();
    if out.is_empty() { title.trim().to_string() } else { out }
}

fn first_artist(artist: &str) -> &str {
    artist.split([',', '&', ';']).next().unwrap_or("").trim()
}

#[cfg(test)]
mod tests {
    use super::base_title;

    #[test]
    fn base_title_drops_version_parts() {
        assert_eq!(base_title("One More Time (Radio Edit)"), "One More Time");
        assert_eq!(base_title("Song [Live] - 2011 Remaster"), "Song");
        assert_eq!(base_title("(Intro)"), "(Intro)");
    }
}

fn pseudo_random(len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    nanos as usize % len
}
