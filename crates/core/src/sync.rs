//! Синхронизация коллекции между устройствами через облако ZeroDB (ADR 0003).
//!
//! Цикл: собрать свои изменения после отметок (`sync.mark.*`) → отправить → забрать с сервера всё
//! новее своего номера (`sync.cursor`) → применить. Если пришедшая строка ссылается на запись или
//! плейлист, которых здесь нет, они дозапрашиваются по `uid` вторым запросом.
//!
//! Что синхронизируется: плейлисты, их строки, избранное, история и метаданные записей, на которые
//! они ссылаются. Пути файлов, кеш и настройки — нет. Сеть — в рабочих потоках, база — только в
//! потоке ядра.
//!
//! Когда: сразу после входа (и при запуске), раз в 3 минуты, через ~15 с после своих изменений
//! и по кнопке «Синхронизировать сейчас».

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cloud::sync::{SyncApi, SyncError, SyncRow, fetch_all, kind, pull_all, push_all};
use core_model::SyncStatus;
use core_model::i18n::tr;
use serde_json::{Value, json};
use storage::{ApplyOutcome, Db, TrackRef};

/// Ключи `kv_settings`.
pub const KEY_CURSOR: &str = "sync.cursor";
pub const KEY_USER: &str = "sync.user_id";
pub const KEY_LAST_OK: &str = "sync.last_ok";
const MARK_PREFIX: &str = "sync.mark.";
/// Отметки отправки по видам строк; `tombstone` — метки удалений.
const MARKS: [&str; 8] =
    ["playlist", "playlist_item", "favorite", "history", "recording", "tombstone", "setting", "saved_release"];

/// Полная синхронизация не реже этого.
const INTERVAL: Duration = Duration::from_secs(180);
/// Проверка своих изменений (дешёвые запросы к базе).
const DIRTY_EVERY: Duration = Duration::from_secs(15);
/// Повтор после сбоя связи.
const RETRY: Duration = Duration::from_secs(60);
/// Прослушиваний за один цикл (первая отправка большой истории идёт несколькими циклами).
const HISTORY_BATCH: usize = 5000;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn get_i64(db: &Db, key: &str) -> i64 {
    db.get_setting(key).ok().flatten().and_then(|v| v.trim().parse().ok()).unwrap_or(0)
}

fn save(db: &Db, key: &str, value: &str) {
    if let Err(e) = db.set_setting(key, value) {
        log::warn!("настройка {key} не сохранена: {e}");
    }
}

/// Свои изменения для отправки и отметки, которые нужно сохранить после удачной отправки.
#[derive(Debug, Default)]
pub struct Outbox {
    pub rows: Vec<SyncRow>,
    pub marks: Vec<(&'static str, i64)>,
    /// История не поместилась в один цикл: следующий — сразу.
    pub more: bool,
}

fn table_kind(table: &str) -> Option<&'static str> {
    match table {
        "playlists" => Some(kind::PLAYLIST),
        "playlist_items" => Some(kind::PLAYLIST_ITEM),
        "favorites" => Some(kind::FAVORITE),
        "play_history" => Some(kind::HISTORY),
        _ => None,
    }
}

fn row(kind: &str, uid: String, data: Value, updated_at: i64) -> SyncRow {
    SyncRow { kind: kind.to_owned(), uid, data, deleted: false, updated_at, server_seq: 0 }
}

/// Новая отметка: наибольшее время из отправленного, но не позже начала сборки (часы другого
/// устройства могут спешить, а свои новые изменения нельзя пропустить).
fn next_mark(old: i64, times: impl Iterator<Item = i64>, now: i64) -> Option<i64> {
    times.max().map(|m| m.min(now).max(old))
}

/// Собрать свои изменения после отметок. `new_kinds` — сервер знает настройки и альбомы (SQL 0002).
pub fn build_outbox(db: &Db, new_kinds: bool) -> storage::Result<Outbox> {
    let now = now_ms();
    let mark = |name: &str| get_i64(db, &format!("{MARK_PREFIX}{name}"));
    let mut out = Outbox::default();
    let mut refs = Vec::new();
    let mut body = Vec::new();

    let m = mark("playlist");
    let list = db.sync_playlists_since(m)?;
    if let Some(v) = next_mark(m, list.iter().map(|p| p.updated_at), now) {
        out.marks.push(("playlist", v));
    }
    for p in list {
        body.push(row(kind::PLAYLIST, p.uid, json!({ "name": p.name, "imported": p.imported }), p.updated_at));
    }

    let m = mark("playlist_item");
    let list = db.sync_items_since(m)?;
    if let Some(v) = next_mark(m, list.iter().map(|i| i.updated_at), now) {
        out.marks.push(("playlist_item", v));
    }
    for i in list {
        refs.push(i.recording_id);
        body.push(row(
            kind::PLAYLIST_ITEM,
            i.uid,
            json!({ "playlist": i.playlist_uid, "recording": i.recording_uid, "position": i.position, "added_at": i.added_at }),
            i.updated_at,
        ));
    }

    let m = mark("favorite");
    let list = db.sync_favorites_since(m)?;
    if let Some(v) = next_mark(m, list.iter().map(|f| f.updated_at), now) {
        out.marks.push(("favorite", v));
    }
    for f in list {
        refs.push(f.recording_id);
        body.push(row(kind::FAVORITE, f.uid, json!({ "recording": f.recording_uid, "created_at": f.created_at }), f.updated_at));
    }

    let m = mark("history");
    let list = db.sync_history_since(m, HISTORY_BATCH)?;
    out.more = list.len() >= HISTORY_BATCH;
    if let Some(v) = next_mark(m, list.iter().map(|h| h.played_at), now) {
        out.marks.push(("history", v));
    }
    for h in list {
        refs.push(h.recording_id);
        body.push(row(
            kind::HISTORY,
            h.uid,
            json!({ "recording": h.recording_uid, "played_at": h.played_at, "listened_ms": h.listened_ms, "completed": h.completed }),
            h.played_at,
        ));
    }

    let m = mark("tombstone");
    let list = db.sync_tombstones_since(m)?;
    if let Some(v) = next_mark(m, list.iter().map(|t| t.deleted_at), now) {
        out.marks.push(("tombstone", v));
    }
    for t in list {
        if let Some(k) = table_kind(&t.table) {
            let mut r = row(k, t.uid, json!({}), t.deleted_at);
            r.deleted = true;
            body.push(r);
        }
    }

    if new_kinds {
        let m = mark("setting");
        let list = db.sync_settings_since(m)?;
        if let Some(v) = next_mark(m, list.iter().map(|s| s.updated_at), now) {
            out.marks.push(("setting", v));
        }
        for st in list {
            body.push(row(kind::SETTING, st.key, json!({ "value": st.value }), st.updated_at));
        }
        let m = mark("saved_release");
        let list = db.sync_saved_releases_since(m)?;
        if let Some(v) = next_mark(m, list.iter().map(|r| r.updated_at), now) {
            out.marks.push(("saved_release", v));
        }
        for r in list {
            let data: Value = serde_json::from_str(&r.data).unwrap_or_else(|_| json!({}));
            let mut sr = row(kind::SAVED_RELEASE, r.uid, data, r.updated_at);
            sr.deleted = r.deleted;
            body.push(sr);
        }
    }

    // Записи: изменённые после отметки и все, на которые ссылается отправляемое. Идут первыми,
    // чтобы на сервере получить меньшие номера, чем ссылающиеся на них строки.
    let m = mark("recording");
    let changed = db.sync_recordings_changed_since(m)?;
    let changed_set: HashSet<_> = changed.iter().copied().collect();
    let mut seen = HashSet::new();
    let mut changed_times = Vec::new();
    for id in changed.into_iter().chain(refs) {
        if !seen.insert(id) {
            continue;
        }
        let Some(rec) = db.sync_recording(id)? else { continue };
        if changed_set.contains(&id) {
            changed_times.push(rec.updated_at);
        }
        let t = &rec.track;
        out.rows.push(row(
            kind::RECORDING,
            rec.uid,
            json!({
                "title": t.title, "artist": t.artist, "album": t.album, "duration_ms": t.duration_ms,
                "isrc": t.isrc, "provider": t.provider, "external_id": t.external_id, "rating": rec.rating,
            }),
            rec.updated_at,
        ));
    }
    if let Some(v) = next_mark(m, changed_times.into_iter(), now) {
        out.marks.push(("recording", v));
    }
    out.rows.extend(body);
    Ok(out)
}

fn text(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or("").to_owned()
}

fn opt_text(v: &Value, key: &str) -> Option<String> {
    v[key].as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

/// Описание трека из строки `recording`.
fn track_of(data: &Value) -> (TrackRef, u8) {
    let track = TrackRef {
        title: text(data, "title"),
        artist: text(data, "artist"),
        album: text(data, "album"),
        duration_ms: data["duration_ms"].as_u64().and_then(|d| u32::try_from(d).ok()),
        isrc: opt_text(data, "isrc"),
        path: None,
        provider: opt_text(data, "provider"),
        external_id: opt_text(data, "external_id"),
    };
    let rating = data["rating"].as_u64().map_or(0, |r| r.min(5) as u8);
    (track, rating)
}

/// Сохранённый альбом, изменённый с другого устройства: ядро вносит его в свой список.
#[derive(Clone, Debug, PartialEq)]
pub struct SavedChange {
    pub uid: String,
    pub data: Value,
    pub deleted: bool,
}

/// Итог применения пачки строк с сервера.
#[derive(Debug, Default)]
pub struct Applied {
    /// Строк, изменивших базу.
    pub changed: u32,
    /// Изменились настройки: ядру — перечитать и применить.
    pub settings_changed: bool,
    /// Изменились сохранённые альбомы.
    pub saved: Vec<SavedChange>,
    /// Нужно дозапросить: записи и плейлисты по `uid`.
    pub missing_recordings: HashSet<String>,
    pub missing_playlists: HashSet<String>,
    /// Строки, ждущие дозапроса.
    pub deferred: Vec<SyncRow>,
}

fn priority(kind: &str) -> u8 {
    match kind {
        kind::RECORDING => 0,
        kind::PLAYLIST => 1,
        kind::PLAYLIST_ITEM => 2,
        kind::FAVORITE => 3,
        _ => 4,
    }
}

/// Применить строки с сервера. `recordings` — известные строки записей (из этой и прошлых пачек):
/// запись создаётся здесь только когда на неё кто-то ссылается.
pub fn apply_rows(db: &mut Db, mut rows: Vec<SyncRow>, recordings: &mut HashMap<String, SyncRow>) -> Applied {
    rows.sort_by_key(|r| priority(&r.kind));
    let mut out = Applied::default();
    for r in rows.iter().filter(|r| r.kind == kind::RECORDING) {
        // Своя запись: перенести оценку, если пришедшая новее.
        if db.sync_find_recording(&r.uid).ok().flatten().is_some() {
            let (track, rating) = track_of(&r.data);
            if let Err(e) = db.sync_apply_recording(&r.uid, &track, rating, r.updated_at) {
                log::warn!("синхронизация: запись не обновлена: {e}");
            }
        }
        recordings.insert(r.uid.clone(), r.clone());
    }
    let resolve = |db: &mut Db, uid: &str| -> Option<core_model::RecordingId> {
        if let Some(id) = db.sync_find_recording(uid).ok().flatten() {
            return Some(id);
        }
        let r = recordings.get(uid)?;
        let (track, rating) = track_of(&r.data);
        match db.sync_apply_recording(uid, &track, rating, r.updated_at) {
            Ok(id) => Some(id),
            Err(e) => {
                log::warn!("синхронизация: запись не создана: {e}");
                None
            }
        }
    };
    for r in rows.into_iter().filter(|r| r.kind != kind::RECORDING) {
        let d = &r.data;
        let recording_uid = text(d, "recording");
        let rec = if r.deleted || recording_uid.is_empty() { None } else { resolve(db, &recording_uid) };
        let result = match r.kind.as_str() {
            kind::PLAYLIST => db.sync_apply_playlist(
                &r.uid,
                &text(d, "name"),
                d["imported"].as_bool().unwrap_or(false),
                r.updated_at,
                r.deleted,
            ),
            kind::PLAYLIST_ITEM => db.sync_apply_item(
                &r.uid,
                &text(d, "playlist"),
                rec,
                d["position"].as_i64().unwrap_or(0),
                d["added_at"].as_i64().unwrap_or(r.updated_at),
                r.updated_at,
                r.deleted,
            ),
            kind::FAVORITE => {
                db.sync_apply_favorite(&r.uid, rec, d["created_at"].as_i64().unwrap_or(r.updated_at), r.updated_at, r.deleted)
            }
            kind::HISTORY => db.sync_apply_history(
                &r.uid,
                rec,
                d["played_at"].as_i64().unwrap_or(r.updated_at),
                d["listened_ms"].as_i64().unwrap_or(0),
                d["completed"].as_bool().unwrap_or(false),
                r.deleted,
            ),
            kind::SETTING => {
                let value = d["value"].as_str().unwrap_or("");
                let outcome = db.sync_apply_setting(&r.uid, value, r.updated_at);
                if matches!(outcome, Ok(ApplyOutcome::Changed)) {
                    out.settings_changed = true;
                }
                outcome
            }
            kind::SAVED_RELEASE => {
                let outcome = db.sync_apply_saved_release(&r.uid, &d.to_string(), r.deleted, r.updated_at);
                if matches!(outcome, Ok(ApplyOutcome::Changed)) {
                    out.saved.push(SavedChange { uid: r.uid.clone(), data: d.clone(), deleted: r.deleted });
                }
                outcome
            }
            other => {
                log::info!("синхронизация: неизвестный вид строки «{other}» пропущен");
                Ok(ApplyOutcome::Skipped)
            }
        };
        match result {
            Ok(ApplyOutcome::Changed) => out.changed += 1,
            Ok(ApplyOutcome::Skipped) => {}
            Ok(ApplyOutcome::NeedPlaylist) => {
                out.missing_playlists.insert(text(d, "playlist"));
                out.deferred.push(r);
            }
            Ok(ApplyOutcome::NeedRecording) => {
                out.missing_recordings.insert(recording_uid);
                out.deferred.push(r);
            }
            Err(e) => log::warn!("синхронизация: строка {} {} не применена: {e}", r.kind, r.uid),
        }
    }
    out
}

/// Итог цикла в рабочем потоке.
pub struct CycleOutput {
    pub pushed: u64,
    pub pulled: Vec<SyncRow>,
    pub cursor: i64,
}

/// Сообщения рабочих потоков. Ответы устаревших циклов (`generation`) отбрасываются.
pub enum SyncMsg {
    Cycle { generation: u64, marks: Vec<(&'static str, i64)>, more: bool, result: Result<CycleOutput, SyncError> },
    Fetched { generation: u64, result: Result<Vec<SyncRow>, SyncError> },
}

/// Что ядру сделать после ответа.
#[derive(Debug, Default, PartialEq)]
pub struct AfterSync {
    /// База изменилась: обновить списки на экране.
    pub changed: bool,
    /// Пришли настройки: перечитать и применить.
    pub settings_changed: bool,
    /// Пришли сохранённые альбомы: внести в список.
    pub saved: Vec<SavedChange>,
    /// Сервер не принял токен: продлить сессию.
    pub refresh_token: bool,
}

/// Текст ошибки синхронизации для пользователя.
pub fn error_text(e: &SyncError) -> String {
    match e {
        SyncError::Network(detail) => {
            log::info!("синхронизация: нет связи: {detail}");
            tr("Нет связи с сервером ZeroDB — синхронизация повторится сама").to_owned()
        }
        SyncError::Unauthorized => tr("Продлеваем вход…").to_owned(),
        SyncError::NotSetUp => tr("Сервер синхронизации ещё не настроен (нужен SQL из server/supabase)").to_owned(),
        SyncError::Outdated => outdated_text(),
        SyncError::Unavailable(code) => {
            core_model::i18n::trf("Сервер ZeroDB временно недоступен (код {})", &[code])
        }
        SyncError::Other(code, detail) => {
            log::warn!("синхронизация: ответ {code}: {detail}");
            core_model::i18n::trf("Сервер ZeroDB ответил ошибкой (код {})", &[code])
        }
    }
}

fn outdated_text() -> String {
    tr("Настройки и альбомы не синхронизируются: на сервере не применён SQL 0002").to_owned()
}

/// Состояние синхронизации в ядре. Все методы вызываются из потока ядра.
pub struct SyncRuntime {
    api: Arc<dyn SyncApi>,
    notify: Arc<dyn Fn(SyncMsg) + Send + Sync>,
    running: bool,
    generation: u64,
    /// Токен текущего цикла (для дозапроса).
    token: Option<String>,
    next_full: Option<Instant>,
    next_dirty: Option<Instant>,
    retry_at: Option<Instant>,
    /// Попросили синхронизировать сейчас (кнопка, вход, большая история).
    want_now: bool,
    /// На сервере нет таблицы: автоматически не повторять, только по кнопке.
    not_set_up: bool,
    last_ok_ms: Option<i64>,
    error: String,
    received: u32,
    /// Строки, ждущие дозапроса, и номер сервера, который сохранить после них.
    deferred: Vec<SyncRow>,
    pending_cursor: Option<i64>,
    /// Строки записей с сервера (по `uid`), ещё не созданных здесь.
    recordings: HashMap<String, SyncRow>,
    /// Изменений за текущий цикл (с учётом дозапроса).
    cycle_changed: u32,
    cycle_settings: bool,
    cycle_saved: Vec<SavedChange>,
    /// Сервер без SQL 0002: настройки и альбомы не отправляются (до кнопки «Синхронизировать»).
    old_schema: bool,
}

impl SyncRuntime {
    pub fn new(db: &Db, api: Arc<dyn SyncApi>, notify: Arc<dyn Fn(SyncMsg) + Send + Sync>) -> Self {
        let last = get_i64(db, KEY_LAST_OK);
        Self {
            api,
            notify,
            running: false,
            generation: 0,
            token: None,
            next_full: None,
            next_dirty: None,
            retry_at: None,
            want_now: false,
            not_set_up: false,
            last_ok_ms: (last > 0).then_some(last),
            error: String::new(),
            received: 0,
            deferred: Vec::new(),
            pending_cursor: None,
            recordings: HashMap::new(),
            cycle_changed: 0,
            cycle_settings: false,
            cycle_saved: Vec::new(),
            old_schema: false,
        }
    }

    pub fn status(&self) -> SyncStatus {
        SyncStatus { running: self.running, last_ok_ms: self.last_ok_ms, error: self.error.clone(), received: self.received }
    }

    /// «Синхронизировать сейчас».
    pub fn request_now(&mut self) {
        self.want_now = true;
        self.not_set_up = false;
        self.old_schema = false;
        self.retry_at = None;
    }

    /// Выход из аккаунта: текущий цикл забывается, следующий начнётся после входа.
    pub fn stop(&mut self) {
        self.generation += 1;
        self.running = false;
        self.token = None;
        self.next_full = None;
        self.deferred.clear();
        self.pending_cursor = None;
        self.recordings.clear();
        self.error.clear();
    }

    /// Чья коллекция на устройстве: если вошёл другой пользователь, всё отправляется заново.
    fn check_user(&mut self, db: &Db, user_id: &str) {
        let stored = db.get_setting(KEY_USER).ok().flatten().unwrap_or_default();
        if stored == user_id {
            return;
        }
        log::info!("синхронизация: другой пользователь — отметки сброшены");
        save(db, KEY_CURSOR, "0");
        for m in MARKS {
            save(db, &format!("{MARK_PREFIX}{m}"), "0");
        }
        save(db, KEY_USER, user_id);
        self.recordings.clear();
        self.next_full = None;
    }

    /// Запускает цикл, если пора. `true` — цикл начался (состояние на экране поменялось).
    pub fn tick(&mut self, db: &Db, token: Option<&str>, user_id: Option<&str>) -> bool {
        if self.running {
            return false;
        }
        let (Some(token), Some(user_id)) = (token, user_id) else { return false };
        let now = Instant::now();
        if !self.want_now && (self.not_set_up || self.retry_at.is_some_and(|t| now < t)) {
            return false;
        }
        self.check_user(db, user_id);
        let due = self.want_now || self.next_full.is_none_or(|t| now >= t);
        if !due {
            if self.next_dirty.is_some_and(|t| now < t) {
                return false;
            }
            self.next_dirty = Some(now + DIRTY_EVERY);
        }
        let outbox = match build_outbox(db, !self.old_schema) {
            Ok(o) => o,
            Err(e) => {
                log::warn!("синхронизация: изменения не собраны: {e}");
                return false;
            }
        };
        if !due && outbox.rows.is_empty() {
            return false;
        }
        self.start(db, token, outbox)
    }

    fn start(&mut self, db: &Db, token: &str, outbox: Outbox) -> bool {
        let cursor = get_i64(db, KEY_CURSOR);
        let api = Arc::clone(&self.api);
        let notify = Arc::clone(&self.notify);
        let generation = self.generation;
        let token_owned = token.to_owned();
        let Outbox { rows, marks, more } = outbox;
        let started = std::thread::Builder::new()
            .name("sync".into())
            .spawn(move || {
                let result = push_all(api.as_ref(), &token_owned, &rows).and_then(|pushed| {
                    let (pulled, cursor) = pull_all(api.as_ref(), &token_owned, cursor)?;
                    Ok(CycleOutput { pushed, pulled, cursor })
                });
                notify(SyncMsg::Cycle { generation, marks, more, result });
            })
            .is_ok();
        if started {
            self.running = true;
            self.want_now = false;
            self.token = Some(token.to_owned());
            self.cycle_changed = 0;
            self.cycle_settings = false;
            self.cycle_saved.clear();
        }
        started
    }

    /// Ответ рабочего потока.
    pub fn on_msg(&mut self, db: &mut Db, msg: SyncMsg) -> AfterSync {
        let mut after = AfterSync::default();
        match msg {
            SyncMsg::Cycle { generation, marks, more, result } => {
                if generation != self.generation {
                    return after;
                }
                self.running = false;
                match result {
                    Ok(out) => {
                        log::info!("синхронизация: отправлено {}, получено {}", out.pushed, out.pulled.len());
                        for (name, value) in marks {
                            save(db, &format!("{MARK_PREFIX}{name}"), &value.to_string());
                        }
                        let applied = apply_rows(db, out.pulled, &mut self.recordings);
                        self.cycle_changed += applied.changed;
                        self.cycle_settings |= applied.settings_changed;
                        self.cycle_saved.extend(applied.saved);
                        if applied.deferred.is_empty() {
                            save(db, KEY_CURSOR, &out.cursor.to_string());
                            self.finish_ok(db, more);
                        } else {
                            self.deferred = applied.deferred;
                            self.pending_cursor = Some(out.cursor);
                            self.fetch_missing(applied.missing_recordings, applied.missing_playlists, more);
                        }
                    }
                    Err(e) => self.fail(&e, &mut after),
                }
            }
            SyncMsg::Fetched { generation, result } => {
                if generation != self.generation {
                    return after;
                }
                self.running = false;
                match result {
                    Ok(rows) => {
                        let deferred = std::mem::take(&mut self.deferred);
                        let mut all: Vec<SyncRow> = rows.into_iter().filter(|r| !r.deleted).collect();
                        all.extend(deferred);
                        let applied = apply_rows(db, all, &mut self.recordings);
                        self.cycle_changed += applied.changed;
                        self.cycle_settings |= applied.settings_changed;
                        self.cycle_saved.extend(applied.saved);
                        if !applied.deferred.is_empty() {
                            log::info!(
                                "синхронизация: {} строк ссылаются на удалённое или отсутствующее — пропущены",
                                applied.deferred.len()
                            );
                        }
                        if let Some(c) = self.pending_cursor.take() {
                            save(db, KEY_CURSOR, &c.to_string());
                        }
                        self.finish_ok(db, self.want_now);
                    }
                    Err(e) => {
                        self.deferred.clear();
                        self.pending_cursor = None;
                        self.fail(&e, &mut after);
                    }
                }
            }
        }
        if !self.running {
            after.changed = self.cycle_changed > 0;
            after.settings_changed = std::mem::take(&mut self.cycle_settings);
            after.saved = std::mem::take(&mut self.cycle_saved);
        }
        after
    }

    fn fetch_missing(&mut self, recordings: HashSet<String>, playlists: HashSet<String>, more: bool) {
        let Some(token) = self.token.clone() else { return };
        let api = Arc::clone(&self.api);
        let notify = Arc::clone(&self.notify);
        let generation = self.generation;
        let recordings: Vec<String> = recordings.into_iter().collect();
        let playlists: Vec<String> = playlists.into_iter().collect();
        self.want_now = more;
        self.running = std::thread::Builder::new()
            .name("sync-fetch".into())
            .spawn(move || {
                let result = fetch_all(api.as_ref(), &token, kind::RECORDING, &recordings).and_then(|mut rows| {
                    rows.extend(fetch_all(api.as_ref(), &token, kind::PLAYLIST, &playlists)?);
                    Ok(rows)
                });
                notify(SyncMsg::Fetched { generation, result });
            })
            .is_ok();
    }

    fn finish_ok(&mut self, db: &Db, more: bool) {
        let now = now_ms();
        self.last_ok_ms = Some(now);
        save(db, KEY_LAST_OK, &now.to_string());
        self.error = if self.old_schema { outdated_text() } else { String::new() };
        self.received = self.cycle_changed;
        self.retry_at = None;
        self.not_set_up = false;
        self.next_full = Some(Instant::now() + INTERVAL);
        self.want_now = more;
    }

    fn fail(&mut self, e: &SyncError, after: &mut AfterSync) {
        log::info!("синхронизация не удалась: {e:?}");
        self.error = error_text(e);
        match e {
            SyncError::Unauthorized => {
                after.refresh_token = true;
                self.retry_at = Some(Instant::now() + Duration::from_secs(5));
            }
            SyncError::NotSetUp => self.not_set_up = true,
            // Сервер без SQL 0002: сразу повторяем без настроек и альбомов.
            SyncError::Outdated => {
                self.old_schema = true;
                self.want_now = true;
            }
            e if e.is_transient() => self.retry_at = Some(Instant::now() + RETRY),
            _ => self.retry_at = Some(Instant::now() + INTERVAL),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cloud::MemoryServer;
    use core_model::PlaylistKind;
    use std::sync::mpsc;

    /// Устройство: своя база и своя синхронизация на общем сервере. Ответы потоков — в канал.
    struct Device {
        db: Db,
        rt: SyncRuntime,
        rx: mpsc::Receiver<SyncMsg>,
    }

    impl Device {
        fn new(server: &Arc<MemoryServer>) -> Self {
            let db = Db::open_in_memory().unwrap();
            let (tx, rx) = mpsc::channel();
            let rt = SyncRuntime::new(
                &db,
                server.clone(),
                Arc::new(move |m| {
                    let _ = tx.send(m);
                }),
            );
            Self { db, rt, rx }
        }

        /// Полный цикл синхронизации до конца (с дозапросом, если он понадобится).
        fn sync(&mut self) -> AfterSync {
            self.rt.request_now();
            assert!(self.rt.tick(&self.db, Some("token"), Some("user-1")), "цикл должен начаться");
            let mut after = AfterSync::default();
            while self.rt.running {
                let msg = self.rx.recv_timeout(Duration::from_secs(10)).expect("ответ синхронизации");
                let a = self.rt.on_msg(&mut self.db, msg);
                after.changed |= a.changed;
                after.refresh_token |= a.refresh_token;
            }
            assert_eq!(self.rt.status().error, "", "синхронизация без ошибок");
            after
        }
    }

    fn recording(db: &mut Db, title: &str) -> core_model::RecordingId {
        db.insert_placeholder_recording(title, "Artist", "Album", Some(200_000), None, core_model::PlaylistImportFormat::M3u)
            .unwrap()
    }

    #[test]
    fn two_devices_exchange_playlists_favorites_and_history() {
        let server = Arc::new(MemoryServer::default());
        let mut a = Device::new(&server);
        let mut b = Device::new(&server);

        let r1 = recording(&mut a.db, "First");
        let r2 = recording(&mut a.db, "Second");
        let p = a.db.create_playlist("Road", PlaylistKind::Manual, None).unwrap();
        a.db.add_playlist_items(
            p,
            &[r1, r2].map(|r| storage::NewPlaylistItem {
                recording_id: r,
                preferred_candidate_id: None,
                source_key: None,
                raw_import_ref: None,
            }),
        )
        .unwrap();
        a.db.set_favorite(r2, true).unwrap();
        a.db.append_history_full(r1, None, 1_000, 90_000, true).unwrap();

        a.sync();
        assert!(b.sync().changed);

        let pls = b.db.list_playlists().unwrap();
        assert_eq!(pls.len(), 1);
        assert_eq!(pls[0].name, "Road");
        let tracks = b.db.playlist_tracks(pls[0].id).unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(b.db.favorites_dump().unwrap().len(), 1);
        assert_eq!(b.db.history_dump().unwrap().len(), 1);

        // Повторная синхронизация ничего не меняет и ничего не гоняет по кругу.
        let before = server.snapshot();
        assert!(!a.sync().changed);
        assert!(!b.sync().changed);
        assert_eq!(server.snapshot(), before, "повтор не меняет сервер");

        // Удаление и переименование на B доходят до A.
        let fav = b.db.favorites_dump().unwrap()[0].0;
        b.db.set_favorite(fav, false).unwrap();
        b.db.rename_playlist(pls[0].id, "Road trip").unwrap();
        b.sync();
        assert!(a.sync().changed);
        assert!(a.db.favorites_dump().unwrap().is_empty());
        assert_eq!(a.db.list_playlists().unwrap()[0].name, "Road trip");

        // Удаление плейлиста на A доходит до B вместе со строками.
        a.db.delete_playlist(p).unwrap();
        a.sync();
        b.sync();
        assert!(b.db.list_playlists().unwrap().is_empty());
    }

    #[test]
    fn missing_recording_is_fetched_when_its_row_came_earlier() {
        let server = Arc::new(MemoryServer::default());
        let mut a = Device::new(&server);
        let r = recording(&mut a.db, "Old song");
        a.db.set_favorite(r, true).unwrap();
        a.sync();

        // B уже прочитал сервер до избранного: его номер — после строки записи.
        let mut b = Device::new(&server);
        let rec_seq = server.snapshot().iter().find(|row| row.kind == kind::RECORDING).unwrap().server_seq;
        save(&b.db, KEY_USER, "user-1");
        save(&b.db, KEY_CURSOR, &rec_seq.to_string());
        b.sync();
        assert_eq!(b.db.favorites_dump().unwrap().len(), 1, "запись дозапрошена по uid");
    }

    #[test]
    fn another_user_resets_marks() {
        let server = Arc::new(MemoryServer::default());
        let mut a = Device::new(&server);
        recording(&mut a.db, "x");
        save(&a.db, KEY_USER, "someone-else");
        save(&a.db, KEY_CURSOR, "999");
        a.sync();
        assert_eq!(a.db.get_setting(KEY_USER).unwrap().as_deref(), Some("user-1"));
        assert_ne!(get_i64(&a.db, KEY_CURSOR), 999);
    }

    #[test]
    fn settings_and_saved_releases_travel_between_devices() {
        let server = Arc::new(MemoryServer::default());
        let mut a = Device::new(&server);
        let mut b = Device::new(&server);
        a.db.set_setting("ui.theme", "dark").unwrap();
        a.db.set_setting("playback.volume", "0.1").unwrap();
        a.db.sync_record_saved_release("deezer:7", r#"{"id":7,"title":"T","artist":"A","kind":"album"}"#, false, 100).unwrap();
        a.sync();

        b.rt.request_now();
        assert!(b.rt.tick(&b.db, Some("token"), Some("user-1")));
        let msg = b.rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let after = b.rt.on_msg(&mut b.db, msg);
        assert!(after.settings_changed);
        assert_eq!(b.db.get_setting("ui.theme").unwrap().as_deref(), Some("dark"));
        assert_eq!(b.db.get_setting("playback.volume").unwrap(), None, "громкость не переносится");
        assert_eq!(after.saved.len(), 1);
        assert_eq!(after.saved[0].uid, "deezer:7");
        assert_eq!(after.saved[0].data["title"], "T");
    }

    #[test]
    fn old_server_schema_still_syncs_the_rest() {
        let server = Arc::new(MemoryServer::with_old_schema());
        let mut a = Device::new(&server);
        a.db.set_setting("ui.theme", "dark").unwrap();
        let r = recording(&mut a.db, "Song");
        a.db.set_favorite(r, true).unwrap();
        a.rt.request_now();
        assert!(a.rt.tick(&a.db, Some("token"), Some("user-1")));
        // Первая попытка отклонена целиком, вторая — без настроек и альбомов.
        let msg = a.rx.recv_timeout(Duration::from_secs(10)).unwrap();
        a.rt.on_msg(&mut a.db, msg);
        assert!(a.rt.tick(&a.db, Some("token"), Some("user-1")), "повтор сразу");
        let msg = a.rx.recv_timeout(Duration::from_secs(10)).unwrap();
        a.rt.on_msg(&mut a.db, msg);
        assert!(server.snapshot().iter().any(|r| r.kind == kind::FAVORITE));
        assert!(!server.snapshot().iter().any(|r| r.kind == kind::SETTING));
        assert!(a.rt.status().error.contains("0002"));
        // SQL применили — по кнопке уходят и настройки.
        server.upgrade_schema();
        a.sync();
        assert!(server.snapshot().iter().any(|r| r.kind == kind::SETTING && r.uid == "ui.theme"));
    }

    #[test]
    fn next_mark_never_runs_ahead_of_now() {
        assert_eq!(next_mark(5, [10, 20].into_iter(), 15), Some(15));
        assert_eq!(next_mark(5, [10].into_iter(), 100), Some(10));
        assert_eq!(next_mark(50, [10].into_iter(), 100), Some(50));
        assert_eq!(next_mark(5, std::iter::empty(), 100), None);
    }
}
