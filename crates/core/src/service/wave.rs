//! «Моя волна»: бесконечный поток под вкус слушателя. Правила отбора — в `wave/pick.rs` (чистые функции),
//! запросы в сеть — в `wave/catalog.rs` (рабочий поток), здесь — очередь, сигналы и состояние.
//!
//! Музыка ищется вокруг песен-ориентиров: любимых и понравившихся новинок сеанса (`guides.rs`). Как слушатель
//! принимал треки в прошлые разы, помнит `reactions.rs`.
//!
//! Впереди стоит около пяти треков: перемена настроения слышна скоро. Дослушал, пропустил, лайк, «Не
//! нравится» — и треки после следующего подбираются заново. Волна кончается, когда очередь заменяют чем-то
//! другим или музыку включают на другом устройстве; добавленное руками остаётся и сигналов не даёт.
//!
//! Сыгранное остаётся на месте: слушатель вернётся назад и снова вперёд через те же треки. Заново подбирается только то, что ещё
//! не звучало.
//!
//! Волна одна на все устройства аккаунта (ADR 0005): общие `wave.settings`, реакции с «Не нравится» (`reactions.rs`), из которых
//! считается профиль (`wave/profile.rs`), сыгранные и ближайшие треки (`wave.next.*`) — с них она продолжается. Свои у компьютера `wave.sounds`
//! (звучание любимых песен) и `wave.queue` (какие вхождения очереди поставила волна). В резервную копию `wave.*` не входит.

pub(super) mod catalog;
mod pick;
mod profile;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use core_model::i18n::tr;
use core_model::*;
use storage::{MixTrackRow, normalize};

use super::mixes::pick::{main_artist, song_key};
use super::radio::{Rng, TrackKey, shuffle};
use super::advice::song_forms;
use super::mixes::NetCatalog;
use super::song_radio::Landmark;
use super::shared::{NEXT_TTL_MS, WAVE_NEXT};
use super::mixes::StoredItem;
use super::{Core, MixCatalog, Msg, unix_ms};
use catalog::{Advice, Ask, Found, Gather, Job, SharedMemo, lock};
use pick::{Cand, Item, Picker, WaveTaste, wish};
use super::radio::Source;
pub(super) use pick::{Signal, left_signal};
pub(super) use profile::{Profile, SESSION_MS};
pub(super) use super::reactions::Reaction;

const SETTINGS_KEY: &str = "wave.settings";
const QUEUE_KEY: &str = "wave.queue";
const SOUNDS_KEY: &str = "wave.sounds";

/// Треков волны впереди текущего.
const AHEAD: usize = 5;
/// Когда свободных кандидатов меньше, ищем ещё.
const POOL_LOW: usize = 20;
/// Сыгранных треков в очереди: когда их вдвое больше, лишние убираются.
const KEEP_PLAYED: usize = 50;
/// Сколько сыгранных треков помнит волна аккаунта.
const PAST: usize = 30;
/// Не играющих треков подряд, после которых волна останавливается.
const MAX_FAILURES: u32 = 3;
/// Песен, вокруг которых ищем за раз: больше почти ничего не добавляют.
const SEEDS: usize = 5;
/// Любимых песен, чьё звучание помним между запусками.
const SOUNDS_LIMIT: usize = 1_000;
/// Своих треков за раз: рядом с новыми и когда новых не будет.
const OWN_BLEND: usize = 12;
const OWN_ONLY: usize = 40;
/// Последних разных треков истории и случайных треков фонотеки.
const HEARD: usize = 100;
const LIBRARY: u32 = 100;
/// У скольких треков узнаём звучание: перед стартом с пожеланием и на ходу.
const LISTEN_START: usize = 25;
const LISTEN: usize = 30;
/// Столько подходящих по звучанию треков достаточно.
const FITTING: usize = 12;
const FIT: f32 = 0.25;
const LISTEN_START_BUDGET: Duration = Duration::from_secs(3);
const LISTEN_BUDGET: Duration = Duration::from_secs(20);
/// Дольше этого сеть не ждём: начинаем со своих треков.
const PATIENCE: Duration = Duration::from_secs(8);
/// Настройки часто меняют несколько раз подряд.
const SETTLE: Duration = Duration::from_millis(400);
/// За столько до конца трека следующий уже не заменяем (плюс длина кроссфейда): плеер переходит к нему.
const HANDOVER_MS: u64 = 3_000;
const HISTORY_LIMIT: u32 = 20_000;
const FAVORITES_LIMIT: u32 = 3_000;
const ARTIST_TRACKS: u32 = 200;
/// Засчитанное прослушивание — тот же порог, что в статистике.
const COUNTED_MS: i64 = 30_000;

/// Какие из ждущих треков пора подобрать заново.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Stale {
    #[default]
    Nothing,
    /// Все, кроме следующего: он уже загружается.
    AfterNext,
    Everything,
}

/// Вхождение очереди, поставленное волной (`wave.queue`).
#[derive(serde::Serialize, serde::Deserialize)]
struct StoredEntry {
    entry: u64,
    recording: i64,
    known: bool,
    energy: Option<f32>,
    /// Уже звучало: при возврате назад не подбирается заново.
    #[serde(default)]
    heard: bool,
}

/// Ближайшие треки волны для других устройств (`wave.next.*`).
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
struct NextTracks {
    device: String,
    settings: String,
    tracks: Vec<cloud::SharedTrack>,
    /// Что волна уже сыграла, по порядку; последний — тот, на котором она сейчас. Прежние версии его не пишут.
    #[serde(default)]
    past: Vec<cloud::SharedTrack>,
}

/// Ответ рабочего потока (`Msg::Wave`).
pub(super) struct WaveMsg {
    epoch: u64,
    found: Found,
}

/// Состояние волны (живёт в потоке ядра). `epoch` отсекает ответы устаревших заданий.
pub(super) struct WaveRuntime {
    epoch: u64,
    active: bool,
    /// Подбираются первые треки: с какого момента.
    loading: Option<Instant>,
    /// Волну включили, а адаптер с Deezer ещё проверяется после запуска программы.
    waiting: bool,
    error: Option<String>,
    settings: WaveSettings,
    disliked: HashSet<TrackKey>,
    /// Все написания отвергнутых песен.
    disliked_forms: HashSet<TrackKey>,
    picker: Picker,
    taste: WaveTaste,
    /// Песни истории и избранного под всеми написаниями и их записи.
    known: HashMap<TrackKey, RecordingId>,
    /// Звучание любимых песен, известное с прошлых запусков (`wave.sounds`).
    sounds: Vec<(TrackKey, Option<f32>)>,
    pool: Vec<Cand>,
    /// Уже поставленные в этом сеансе, под всеми написаниями.
    used: HashSet<TrackKey>,
    /// Вхождения очереди, поставленные волной.
    queued: HashMap<QueueEntryId, Cand>,
    /// Из них уже звучали: они остаются на месте, даже когда слушатель вернулся назад.
    heard: HashSet<QueueEntryId>,
    /// Из них уже оценены: пройти их ещё раз по пути вперёд — не пропуск.
    rated: HashSet<QueueEntryId>,
    /// Сыгранное волной аккаунта: встанет в очередь перед первыми треками.
    past: Vec<Cand>,
    /// О чьём звучании уже спрашивали в этом сеансе.
    asked: HashSet<TrackKey>,
    memo: SharedMemo,
    stale: Stale,
    /// Задание в рабочем потоке: второе не запускаем.
    busy: bool,
    cancel: Arc<AtomicBool>,
    failures: u32,
    /// Трек, о котором сигнал уже учтён: одно включение — один сигнал.
    judged: Option<QueueEntryId>,
    liked: HashSet<RecordingId>,
    /// Очередь доиграла, пока подбирались следующие: продолжить, как появятся.
    ended: bool,
    /// Очередь меняется: промежуточные состояния на экран не идут.
    hold: bool,
    sent: Option<WaveState>,
    /// Что последним записано в `wave.next.*`.
    next: Option<NextTracks>,
}

impl Default for WaveRuntime {
    fn default() -> Self {
        Self {
            epoch: 0,
            active: false,
            loading: None,
            waiting: false,
            error: None,
            settings: WaveSettings::default(),
            disliked: HashSet::new(),
            disliked_forms: HashSet::new(),
            picker: Picker::new(Rng::from_clock(), Profile::default()),
            taste: WaveTaste::default(),
            known: HashMap::new(),
            sounds: Vec::new(),
            pool: Vec::new(),
            used: HashSet::new(),
            queued: HashMap::new(),
            heard: HashSet::new(),
            rated: HashSet::new(),
            past: Vec::new(),
            asked: HashSet::new(),
            memo: SharedMemo::default(),
            stale: Stale::Nothing,
            busy: false,
            cancel: Arc::default(),
            failures: 0,
            judged: None,
            liked: HashSet::new(),
            ended: false,
            hold: false,
            sent: None,
            next: None,
        }
    }
}

impl WaveRuntime {
    fn offered(&self, c: &Cand) -> bool {
        offered(&self.used, &self.disliked_forms, c)
    }

    fn mark_used(&mut self, c: &Cand) {
        self.used.extend(c.forms.iter().chain([&c.key]).cloned());
    }

    fn index_dislikes(&mut self) {
        self.disliked_forms = self.disliked.iter().flat_map(|(title, artist)| song_forms(title, artist)).collect();
    }

    /// Свободные кандидаты.
    fn free(&self) -> impl Iterator<Item = &Cand> {
        self.pool.iter().filter(|c| !self.offered(c))
    }

    /// Ответы на прежние запросы больше не нужны.
    fn drop_job(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.cancel = Arc::default();
        self.epoch += 1;
        self.busy = false;
        self.waiting = false;
    }

    /// Добавляет кандидатов без уже поставленных; советы об одной песне складываются.
    fn pool_add(&mut self, list: Vec<Cand>) {
        let mut index: HashMap<TrackKey, usize> = HashMap::new();
        let mut pool: Vec<Cand> = Vec::new();
        for c in std::mem::take(&mut self.pool).into_iter().chain(list) {
            if self.offered(&c) {
                continue;
            }
            let at = c.forms.iter().find_map(|f| index.get(f)).copied();
            for form in &c.forms {
                index.entry(form.clone()).or_insert(at.unwrap_or(pool.len()));
            }
            match at {
                // Песню посоветовал ещё один ориентир.
                Some(i) => pool[i].join(c),
                None => pool.push(c),
            }
        }
        self.pool = pool;
        self.fill_sounds();
    }

    /// Подставляет звучание, которое уже известно.
    fn fill_sounds(&mut self) {
        let memo = lock(&self.memo);
        for c in self.pool.iter_mut().chain(self.queued.values_mut()).filter(|c| c.energy.is_none()) {
            c.energy = memo.sound(&c.key).flatten().or_else(|| memo.sound(c.forms.first()?).flatten());
        }
    }

    fn unheard(&self, c: &Cand) -> bool {
        c.energy.is_none() && !self.asked.contains(&c.key)
    }

    /// Чьё звучание спросить: свободных до `count` (своих не больше четверти) и уже стоящих в очереди.
    /// Пусто, если подходящих по звучанию хватает.
    fn to_ask(&self, count: usize) -> Vec<Ask> {
        let target = self.picker.target(&self.settings);
        let fits = |c: &&Cand| c.energy.is_some_and(|e| target.is_none_or(|t| (e - t).abs() < FIT));
        if self.free().filter(fits).count() >= FITTING {
            return Vec::new();
        }
        let own = self.free().filter(|c| c.known && self.unheard(c)).take(count / 4);
        // О самых близких — первыми: их скорее всего и выберут.
        let mut new: Vec<&Cand> = self.free().filter(|c| !c.known && self.unheard(c)).collect();
        new.sort_by(|a, b| self.picker.agreement(b).total_cmp(&self.picker.agreement(a)));
        let queued = self.queued.values().filter(|c| self.unheard(c));
        own.chain(new).take(count).chain(queued).map(Ask::from).collect()
    }
}

/// Эту песню, пусть и в другой версии, уже ставили или отвергли.
fn offered(used: &HashSet<TrackKey>, disliked: &HashSet<TrackKey>, c: &Cand) -> bool {
    c.forms.iter().chain([&c.key]).any(|k| used.contains(k) || disliked.contains(k))
}

impl Core {
    pub(super) fn handle_wave(&mut self, cmd: WaveCommand) {
        match cmd {
            WaveCommand::Start => self.wave_start(),
            WaveCommand::SetSettings(settings) => self.wave_set_settings(settings),
            WaveCommand::Dislike => self.wave_dislike(),
            WaveCommand::ForgetDislikes => {
                self.reactions_forget_dislikes();
                self.wave_read_dislikes();
            }
        }
        self.wave_changed();
    }

    // ------------------------------------------------------------------ состояние

    /// Состояние волны — вместе со снимком.
    pub(super) fn wave_emit(&mut self) {
        let state = self.wave_state();
        self.wave.sent = Some(state.clone());
        self.emit(CoreEvent::Wave(state));
    }

    /// Сообщает состояние, если оно изменилось. Вызывается и после каждой перемены в плеере.
    pub(super) fn wave_changed(&mut self) {
        if !self.wave.hold && self.wave.sent.as_ref() != Some(&self.wave_state()) {
            self.wave_emit();
        }
    }

    fn wave_state(&self) -> WaveState {
        let w = &self.wave;
        WaveState {
            active: w.active,
            loading: w.loading.is_some(),
            settings: w.settings,
            error: w.error.clone(),
            dislikes: w.disliked.len() as u32,
            can_dislike: self.wave_playing().is_some(),
        }
    }

    /// Трек, который слушатель видит текущим: готовящийся или играющий.
    fn wave_current(&self) -> Option<QueueEntryId> {
        let preparing = self.pending.map(|p| p.entry_id).or(self.resolving.map(|r| r.entry_id));
        preparing.or(self.queue.active_id())
    }

    /// Играющий (или на паузе) трек, если его поставила волна.
    fn wave_playing(&self) -> Option<QueueEntryId> {
        self.wave_current()
            .filter(|id| self.wave.active && self.status != PlaybackStatus::Stopped && self.wave.queued.contains_key(id))
    }

    fn wave_read_dislikes(&mut self) {
        self.wave.disliked = self.reactions.disliked();
        self.wave.index_dislikes();
    }

    /// Пришло с других устройств: «Не нравится» и настройки.
    pub(super) fn wave_adopt(&mut self) {
        self.wave_read_dislikes();
        self.wave.picker.adopt(self.reactions.profile(unix_ms()));
        let settings = self.db.get_setting(SETTINGS_KEY).ok().flatten().map(|v| WaveSettings::decode(&v));
        if let Some(settings) = settings.filter(|s| *s != self.wave.settings) {
            self.wave_apply_settings(settings);
        }
        self.wave_changed();
    }

    /// Отдаёт ближайшие треки другим устройствам. Восстановленная, но не игравшая очередь не в счёт: там могли уйти вперёд.
    fn wave_share_next(&mut self) {
        if !self.wave.active || self.status == PlaybackStatus::Stopped {
            return;
        }
        let order = self.queue.play_order();
        let Some(at) = self.wave_current().and_then(|id| order.iter().position(|e| *e == id)) else { return };
        let ahead = order[at + 1..].iter().filter(|id| self.wave.queued.contains_key(id)).filter_map(|id| self.queue.get(*id));
        let tracks: Vec<_> = ahead.filter_map(|e| self.shared_track(e.recording_id, None)).collect();
        let behind = order[..=at].iter().filter(|id| self.wave.heard.contains(id)).filter_map(|id| self.queue.get(*id));
        let mut past: Vec<_> = behind.rev().take(PAST).filter_map(|e| self.shared_track(e.recording_id, None)).collect();
        past.reverse();
        let next = NextTracks { device: self.devices.me().to_owned(), settings: self.wave.settings.encode(), tracks, past };
        if !next.tracks.is_empty() && self.wave.next.as_ref() != Some(&next) {
            self.shared_write(WAVE_NEXT, &next);
            self.wave.next = Some(next);
        }
    }

    /// Документ волны аккаунта, пока он свежий.
    fn wave_account(&self) -> Option<NextTracks> {
        let (at, next) = self.shared_read::<NextTracks>(WAVE_NEXT)?;
        ((unix_ms() - at).abs() < NEXT_TTL_MS).then_some(next)
    }

    /// Волну аккаунта продолжили на другом устройстве, а здесь осталась прежняя очередь.
    pub(super) fn wave_moved_on(&self) -> bool {
        let same = |n: &NextTracks| WaveSettings::decode(&n.settings) == self.wave.settings;
        self.wave.active && self.wave_account().is_some_and(|n| n.device != self.devices.me() && !n.tracks.is_empty() && same(&n))
    }

    /// Треки описаний, которые здесь есть чем сыграть.
    fn wave_here(&mut self, tracks: &[cloud::SharedTrack]) -> Vec<Cand> {
        let mut out: Vec<Cand> = Vec::new();
        for t in tracks {
            let (item, copy) = match self.shared_item(t) {
                Some(StoredItem::Record(id)) => {
                    let id = RecordingId(id);
                    let Some(copy) = self.playable_copy(id) else { continue };
                    (Item::Record(id, Some(copy)), Some(copy))
                }
                Some(StoredItem::Remote { track, .. }) if self.net_provider(&track).2 => (Item::Remote(Box::new(track)), None),
                _ => continue,
            };
            let mut c = Cand::new(&t.title, &t.artist, t.duration_ms, item);
            c.known = c.forms.iter().any(|f| self.wave.known.contains_key(f));
            c.local = copy.is_some_and(|copy| self.wave_is_local(copy));
            out.push(c);
        }
        out
    }

    /// Волна аккаунта, на каком бы устройстве она ни играла: сыгранное — в `past`, ответ — ближайшие треки.
    /// `again` — волна играет здесь, и её включили заново: ближайшие нужны новые.
    fn wave_resume_account(&mut self, again: bool) -> Vec<Cand> {
        let Some(next) = self.wave_account() else { return Vec::new() };
        let from = next.past.len().saturating_sub(PAST);
        self.wave.past = self.wave_here(&next.past[from..]);
        if again || WaveSettings::decode(&next.settings) != self.wave.settings {
            return Vec::new();
        }
        let mut seen: HashSet<TrackKey> = self.wave.past.iter().flat_map(|c| c.forms.clone()).collect();
        let mut out = self.wave_here(&next.tracks[..next.tracks.len().min(AHEAD + 1)]);
        out.retain(|c| !self.wave.offered(c) && !c.forms.iter().any(|f| seen.contains(f)) && { seen.extend(c.forms.iter().cloned()); true });
        out
    }

    fn wave_save_queue(&mut self) {
        let list: Vec<StoredEntry> = self
            .queue
            .entries()
            .iter()
            .filter_map(|e| {
                let c = self.wave.queued.get(&e.entry_id)?;
                Some(StoredEntry { entry: e.entry_id.0, recording: e.recording_id.0, known: c.known, energy: c.energy, heard: self.wave.heard.contains(&e.entry_id) })
            })
            .collect();
        match serde_json::to_string(&list) {
            Ok(json) => self.save_setting(QUEUE_KEY, &json),
            Err(e) => log::warn!("очередь волны не сохранена: {e}"),
        }
        self.wave_share_next();
    }

    /// При запуске: настройки, «Не нравится» и волна, если сохранённую очередь поставила она.
    pub(super) fn wave_restore(&mut self) {
        let get = |key: &str| self.db.get_setting(key).ok().flatten().filter(|v| !v.is_empty());
        let settings = get(SETTINGS_KEY).map(|v| WaveSettings::decode(&v)).unwrap_or_default();
        let stored: Vec<StoredEntry> = get(QUEUE_KEY).and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default();
        self.wave.settings = settings;
        self.wave.sounds = get(SOUNDS_KEY).and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default();
        self.wave_read_dislikes();
        lock(&self.wave.memo).remember(self.wave.sounds.iter().cloned());
        self.wave.picker = self.wave_picker();
        for s in stored {
            // Номер мог достаться другому вхождению, если программа закрылась между записями.
            let rec = RecordingId(s.recording);
            if self.queue.get(QueueEntryId(s.entry)).is_none_or(|e| e.recording_id != rec) {
                continue;
            }
            let Some(meta) = self.db.recording_meta(rec).ok().flatten() else { continue };
            let mut c = Cand::new(&meta.title, &meta.artist, meta.duration_ms, Item::Record(rec, None));
            (c.known, c.energy) = (s.known, s.energy);
            self.wave.mark_used(&c);
            self.wave.queued.insert(QueueEntryId(s.entry), c);
            if s.heard {
                self.wave.heard.insert(QueueEntryId(s.entry));
                self.wave.rated.insert(QueueEntryId(s.entry));
            }
        }
        self.wave.active = !self.wave.queued.is_empty();
    }

    // ------------------------------------------------------------------ начало и конец

    /// Новое можно искать в Deezer и играть через адаптер.
    fn wave_net(&self) -> bool {
        self.online_metadata && self.deezer_provider().2
    }

    /// Новый подбор: о слушателе он знает то, что показали все устройства аккаунта.
    fn wave_picker(&self) -> Picker {
        Picker::new(Rng::from_clock(), self.reactions.profile(unix_ms()))
    }

    /// Сеанс подбора — с чистого листа.
    fn wave_reset(&mut self) {
        let picker = self.wave_picker();
        let w = &mut self.wave;
        w.drop_job();
        w.picker = picker;
        w.pool.clear();
        w.used.clear();
        w.asked.clear();
        w.liked.clear();
        w.past.clear();
        w.stale = Stale::Nothing;
        w.ended = false;
        w.failures = 0;
        w.error = None;
    }

    /// Это вхождение поставила волна.
    pub(super) fn wave_owns(&self, id: QueueEntryId) -> bool {
        self.wave.active && self.wave.queued.contains_key(&id)
    }

    /// С другого устройства перенесли волну: её треки уже в очереди, дальше подбираем здесь.
    /// `current` — с какого начнём: прежние там уже звучали.
    pub(super) fn wave_take(&mut self, current: QueueEntryId, tracks: Vec<(QueueEntryId, &cloud::SharedTrack, RecordingId, Option<CandidateId>)>) {
        if tracks.is_empty() {
            return;
        }
        self.wave_reset();
        self.wave.loading = None;
        self.wave.judged = None;
        self.wave_forget_queue();
        self.wave_gather_own(!self.wave_net());
        for (id, t, recording, copy) in tracks {
            let mut c = Cand::new(&t.title, &t.artist, t.duration_ms, Item::Record(recording, copy));
            c.known = c.forms.iter().any(|f| self.wave.known.contains_key(f));
            c.local = copy.is_some_and(|copy| self.wave_is_local(copy));
            self.wave.mark_used(&c);
            self.wave.queued.insert(id, c);
            if id.0 < current.0 {
                self.wave.heard.insert(id);
                self.wave.rated.insert(id);
            }
        }
        self.wave.active = true;
    }

    fn wave_forget_queue(&mut self) {
        self.wave.queued.clear();
        self.wave.heard.clear();
        self.wave.rated.clear();
    }

    pub(super) fn wave_start(&mut self) {
        self.radio_stop();
        self.wave_reset();
        self.wave.loading = Some(Instant::now());
        self.wave_changed();
        let net = self.wave_net();
        self.wave.waiting = self.online_metadata && !net && self.adapters.checking();
        self.wave_gather_own(!net && !self.wave.waiting);
        if self.wave.waiting {
            return;
        }
        // Волна у аккаунта одна: продолжаем с того места, где она остановилась, новые треки подберутся на ходу.
        let again = self.wave.active && self.status != PlaybackStatus::Stopped;
        let there = self.wave_resume_account(again);
        if !there.is_empty() {
            return self.wave_begin_with(there);
        }
        // Без пожелания сравнивать звучание не с чем: музыка его не ждёт.
        let listen = if self.online_metadata && wish(&self.wave.settings).is_some() { LISTEN_START } else { 0 };
        let gather = net && self.wave.settings.familiarity != Some(WaveFamiliarity::Favorite);
        if !self.wave_spawn(gather, listen, LISTEN_START_BUDGET, Duration::ZERO) {
            self.wave_begin();
        }
    }

    /// Первые треки подобраны: очередь заменяется волной.
    fn wave_begin(&mut self) {
        self.wave_begin_with(Vec::new());
    }

    /// То же, но первыми — треки `first`.
    fn wave_begin_with(&mut self, first: Vec<Cand>) {
        self.wave.loading = None;
        self.wave.waiting = false;
        let past = std::mem::take(&mut self.wave.past);
        let past = self.wave_ready(past);
        let mut ready = self.wave_ready(first);
        if ready.is_empty() {
            let before: Vec<Cand> = past.iter().map(|p| p.0.clone()).collect();
            let picks = self.wave_choose(&before, &HashSet::new(), AHEAD + 1);
            ready = self.wave_ready(picks);
        }
        if ready.is_empty() {
            self.wave.error = Some(self.wave_empty_text());
            if self.wave.active {
                // Прежняя волна играет дальше: её треки по-прежнему заняты.
                let playing: Vec<Cand> = self.wave.queued.values().cloned().collect();
                playing.iter().for_each(|c| self.wave.mark_used(c));
            }
            return self.wave_changed();
        }
        self.wave.hold = true;
        self.playlists.context = None;
        self.abandon_pending();
        self.handle_ui(UiCommand::Stop);
        // У потока свой порядок и нет конца.
        if self.queue.repeat() != RepeatMode::Off {
            self.handle_ui(UiCommand::SetRepeatMode { mode: RepeatMode::Off });
        }
        if self.queue.shuffle() {
            self.handle_ui(UiCommand::SetShuffle { enabled: false });
        }
        self.queue.clear(false);
        self.wave_forget_queue();
        self.wave.active = true;
        self.wave.judged = None;
        self.wave_append(past);
        self.wave.heard = self.wave.queued.keys().copied().collect();
        self.wave.rated = self.wave.heard.clone();
        let first = self.wave_append(ready);
        self.queue_reset();
        self.playback_changed();
        if let Some(first) = first {
            self.play_entry(first);
        }
        self.wave.hold = false;
        self.wave_changed();
    }

    /// Конец волны: очередь заменили другим или музыка ушла на другое устройство.
    pub(super) fn wave_stop(&mut self) {
        if !self.wave.active && self.wave.loading.is_none() {
            return;
        }
        self.wave.drop_job();
        let old = std::mem::take(&mut self.wave);
        self.wave = WaveRuntime {
            epoch: old.epoch,
            settings: old.settings,
            disliked: old.disliked,
            disliked_forms: old.disliked_forms,
            sounds: old.sounds,
            memo: old.memo,
            hold: old.hold,
            sent: old.sent,
            next: old.next,
            ..Default::default()
        };
        self.save_setting(QUEUE_KEY, "");
        self.wave_changed();
    }

    /// Слушатель включил другое, пока волна подбиралась: она уже не начнётся.
    pub(super) fn wave_cancel_start(&mut self) {
        if self.wave.loading.take().is_some() {
            self.wave.drop_job();
            self.wave_changed();
        }
    }

    /// Почему нечего играть.
    fn wave_empty_text(&self) -> String {
        let net = self.wave_net();
        match self.wave.settings.familiarity {
            Some(WaveFamiliarity::Favorite) => tr("В избранном пока нет треков, которые можно сыграть"),
            Some(WaveFamiliarity::Discover) if !net => tr("Для незнакомой музыки нужны поиск в сети и источник Deezer"),
            _ if !net => tr("Волне пока нечего сыграть: добавьте музыку в фонотеку или включите источник Deezer"),
            _ => tr("Не удалось подобрать треки. Проверьте интернет или измените настройки волны"),
        }
        .to_owned()
    }

    fn wave_set_settings(&mut self, settings: WaveSettings) {
        if settings == self.wave.settings {
            return;
        }
        self.save_setting(SETTINGS_KEY, &settings.encode());
        self.wave_apply_settings(settings);
    }

    fn wave_apply_settings(&mut self, settings: WaveSettings) {
        self.wave.settings = settings;
        self.wave.error = None;
        if self.wave.loading.is_some() {
            return self.wave_start();
        }
        if self.wave.active {
            self.wave.drop_job();
            self.wave.pool.clear();
            self.wave.stale = Stale::Everything;
            self.wave_extend(SETTLE);
        }
    }

    // ------------------------------------------------------------------ события плеера и очереди

    /// Начался трек очереди.
    pub(super) fn wave_track_started(&mut self) {
        if self.wave.active {
            self.wave.judged = None;
            self.wave.ended = false;
            self.wave.heard.extend(self.queue.active_id().filter(|id| self.wave.queued.contains_key(id)));
            self.wave_extend(Duration::ZERO);
            self.wave_save_queue();
        }
    }

    /// Звук пошёл: счёт неудач заново.
    pub(super) fn wave_sounds(&mut self) {
        self.wave.failures = 0;
    }

    /// «Стоп»: ни новая волна, ни доигравшая сами уже не заиграют.
    pub(super) fn wave_halted(&mut self) {
        self.wave.ended = false;
        self.wave_cancel_start();
    }

    /// Волну включали в этом запуске (а не только восстановили её очередь).
    pub(super) fn wave_touched(&self) -> bool {
        self.wave.loading.is_some() || self.track_seq.is_some() || self.status != PlaybackStatus::Stopped
    }

    /// Активный трек оставляют: `finished` — доиграл, иначе слушатель перешёл дальше.
    pub(super) fn wave_leave(&mut self, finished: bool) {
        let Some(id) = self.queue.active_id() else { return };
        let playing = matches!(
            self.status,
            PlaybackStatus::Playing | PlaybackStatus::Paused | PlaybackStatus::PreparingPending
        );
        if !self.wave.active || self.wave.judged == Some(id) || !(playing && self.track_seq.is_some()) {
            return;
        }
        let Some(cand) = self.wave.queued.get(&id) else { return };
        self.wave.judged = Some(id);
        let (position, duration) = (self.current_position(), self.duration_ms.unwrap_or(0));
        let signal = left_signal(finished, position, duration);
        let heard = if finished && duration > 0 { duration } else { position };
        // Вернулся назад и идёт вперёд через уже слышанное: говорит что-то, лишь если дослушал ещё раз.
        if !self.wave.rated.insert(id) && signal != Some(Signal::Finish) {
            return;
        }
        if signal.is_some() {
            self.wave.stale = self.wave.stale.max(Stale::AfterNext);
        }
        self.wave_judge(&cand.clone(), signal, Some((heard, duration)));
    }

    /// Как слушатель принял трек: в общий журнал аккаунта, а оттуда — в подбор.
    fn wave_judge(&mut self, cand: &Cand, signal: Option<Signal>, heard: Option<(u64, u64)>) {
        let now = unix_ms();
        let reaction = cand.reaction(now, signal, heard);
        self.wave.picker.signal(&reaction, cand);
        self.react_with(reaction);
        self.wave.picker.adopt(self.reactions.profile(now));
    }

    /// Выбрали вхождение очереди: переход вперёд — тоже уход с трека.
    pub(super) fn wave_jump(&mut self, to: QueueEntryId) {
        let order = self.queue.play_order();
        let at = |id: QueueEntryId| order.iter().position(|e| *e == id);
        if self.queue.active_id().and_then(at) < at(to) {
            self.radio_leave(false);
            self.wave_leave(false);
        }
    }

    /// Очередь доиграла до конца.
    pub(super) fn wave_ran_out(&mut self) {
        if self.wave.active {
            self.wave.ended = true;
            self.wave_extend(Duration::ZERO);
        }
    }

    /// Запись добавили в избранное.
    pub(super) fn wave_liked(&mut self, recording: RecordingId) {
        let ours = |e: &&crate::queue::QueueEntry| e.recording_id == recording && self.wave.queued.contains_key(&e.entry_id);
        let Some(id) = self.queue.entries().iter().find(ours).map(|e| e.entry_id) else { return };
        if self.wave.active && self.wave.liked.insert(recording) {
            self.wave_judge(&self.wave.queued[&id].clone(), Some(Signal::Like), None);
            self.wave.stale = self.wave.stale.max(Stale::AfterNext);
            self.wave_extend(Duration::ZERO);
        }
    }

    fn wave_dislike(&mut self) {
        let Some(id) = self.wave_playing() else { return };
        let w = &mut self.wave;
        let cand = &w.queued[&id];
        w.disliked.insert(cand.key.clone());
        w.disliked_forms.extend(cand.forms.iter().cloned());
        let cand = cand.clone();
        w.judged = self.queue.active_id();
        w.stale = w.stale.max(Stale::AfterNext);
        self.wave_judge(&cand, Some(Signal::Dislike), None);
        // От отвергнутого трека, даже если он ещё готовился, а звучал прежний.
        let next = |core: &Self| {
            let order = core.queue.play_order();
            order.iter().position(|e| *e == id).and_then(|i| order.get(i + 1).copied())
        };
        if next(self).is_none() {
            self.wave_extend(Duration::ZERO);
        }
        match next(self) {
            Some(to) => self.play_entry(to),
            None => {
                self.abandon_pending();
                self.queue.set_active(Some(id));
                self.advance(false);
            }
        }
        // Следующий ещё загружается: отвергнутый трек не должен звучать всё это время. Готовый файл уже открыт
        // плеером (статус тоже «готовится»), и пауза остановила бы его самого.
        if self.pending.is_some() || self.resolving.is_some() {
            let _ = self.player.pause();
        }
        // Ждущие за ним подбираем уже сейчас.
        if self.wave.stale != Stale::Nothing {
            self.wave_extend(Duration::ZERO);
        }
    }

    /// Пропустит ли волна это вхождение, если оно не сыграло.
    fn wave_will_skip(&self, id: QueueEntryId) -> bool {
        self.wave.active && self.wave.queued.contains_key(&id) && self.wave.failures + 1 < MAX_FAILURES
    }

    /// Ошибка воспроизведения вхождения. О треке, который волна сейчас пропустит, на экран не сообщаем.
    pub(super) fn entry_error(&self, id: QueueEntryId, message: String) {
        if self.wave_will_skip(id) {
            log::warn!("волна: трек не играет, берём следующий: {message}");
        } else {
            self.error(message);
        }
    }

    /// Трек не сыграл: волна идёт дальше, но не больше `MAX_FAILURES` неудач подряд. Это не сигнал о вкусе.
    /// `paused` — пока трек готовился, нажали паузу.
    pub(super) fn wave_skip_failed(&mut self, id: QueueEntryId, paused: bool) {
        if !self.wave.active || !self.wave.queued.contains_key(&id) {
            return;
        }
        let skip = self.wave_will_skip(id);
        self.wave.failures += 1;
        // Дальше — от этого трека, а не от последнего игравшего.
        self.queue.set_active(Some(id));
        self.wave.judged = Some(id);
        if !skip {
            self.persist_queue();
            return self.playback_changed();
        }
        let Some(next) = self.queue.next_after_active(false) else {
            return self.wave_ran_out();
        };
        self.play_entry(next);
        if paused {
            if self.pending.is_some() || self.resolving.is_some() {
                self.pending_paused = true;
                self.playback_changed();
            } else {
                let _ = self.player.pause();
            }
        }
    }

    /// Состав очереди изменился: если от волны в ней ничего не осталось — волна кончилась.
    pub(super) fn wave_queue_changed(&mut self) {
        if !self.wave.active {
            return;
        }
        let queue = &self.queue;
        self.wave.queued.retain(|id, _| queue.get(*id).is_some());
        self.wave.heard.retain(|id| queue.get(*id).is_some());
        self.wave.rated.retain(|id| queue.get(*id).is_some());
        if self.wave.queued.is_empty() {
            self.wave_stop();
        } else {
            self.wave_save_queue();
            self.wave_changed();
        }
    }

    /// Адаптеры ответили: если старт ждал Deezer — начать.
    pub(super) fn wave_sources_changed(&mut self) {
        if self.wave.waiting && (self.wave_net() || !self.adapters.checking()) {
            self.wave_start();
        }
    }

    /// Сеть молчит слишком долго: волна начинается со своих треков, ответ пополнит её потом.
    pub(super) fn wave_tick(&mut self) {
        if self.wave.loading.is_some_and(|since| since.elapsed() >= PATIENCE)
            && (self.wave.waiting || self.wave.free().next().is_some())
        {
            log::info!("волна: Deezer отвечает долго, начинаем со своих треков");
            self.wave_begin();
        }
    }

    // ------------------------------------------------------------------ подбор

    /// Пополняет запас и ставит треки впереди. Если новых ещё ждать, а следующий трек есть, подбор — по ответу.
    fn wave_extend(&mut self, delay: Duration) {
        if !self.wave.active || self.wave.loading.is_some() {
            return;
        }
        let mut wait = false;
        if !self.wave.busy {
            let net = self.wave_net();
            let mut gather = false;
            let low = self.wave.free().count() < POOL_LOW;
            // Вокруг понравившейся новинки ищем сразу, пока слушателю этого хочется.
            if low || (net && self.wave.picker.found_something()) {
                self.wave_gather_own(!net);
                gather = net && self.wave.settings.familiarity != Some(WaveFamiliarity::Favorite);
            }
            let listen = if self.online_metadata { LISTEN } else { 0 };
            wait = self.wave_spawn(gather, listen, LISTEN_BUDGET, delay) && gather;
        } else if self.wave.pool.is_empty() {
            // Настройки только что сменили: ответ уже в пути.
            wait = true;
        }
        let order = self.queue.play_order();
        let at = self.wave_current().and_then(|id| order.iter().position(|e| *e == id));
        if wait && at.is_some_and(|i| i + 1 < order.len()) {
            return;
        }
        self.wave_plan();
    }

    /// Меняет треки, которые больше не подходят, и дополняет очередь.
    fn wave_plan(&mut self) {
        let order = self.queue.play_order();
        let Some(at) = self.wave_current().and_then(|id| order.iter().position(|e| *e == id)) else { return };
        let ahead = &order[at + 1..];
        let remaining = self.duration_ms.map(|d| d.saturating_sub(self.current_position()));
        let handover = self.status == PlaybackStatus::Playing
            && remaining.is_some_and(|r| r < u64::from(self.crossfade_ms) + HANDOVER_MS);
        let w = &self.wave;
        // Слушатель вернулся назад: сыгранное впереди остаётся как было, подбирается лишь то, что ещё не звучало.
        let edge = order.iter().rposition(|id| w.heard.contains(id)).map_or(at, |i| i.max(at));
        let fresh = &order[edge + 1..];
        let next_fits = fresh.first().is_some_and(|id| w.queued.get(id).is_none_or(|c| !c.forms.iter().any(|f| w.disliked_forms.contains(f))));
        let keep = usize::from(handover || (w.stale != Stale::Everything && next_fits));
        let outdated: Vec<QueueEntryId> = match w.stale {
            Stale::Nothing => Vec::new(),
            _ => fresh.iter().skip(keep).copied().filter(|id| w.queued.contains_key(id)).collect(),
        };
        let stays: Vec<QueueEntryId> =
            order.iter().copied().filter(|id| w.queued.contains_key(id) && !outdated.contains(id)).collect();
        let waiting = fresh.iter().filter(|id| stays.contains(id)).count();
        let before: Vec<Cand> = stays.iter().map(|id| w.queued[id].clone()).collect();
        // Ждущие и текущий: их нельзя повторить, даже когда избранное пошло по второму кругу.
        let mut near: HashSet<TrackKey> =
            ahead.iter().filter(|id| stays.contains(id)).flat_map(|id| w.queued[id].forms.clone()).collect();
        if !w.ended {
            near.extend(w.queued.get(&order[at]).into_iter().flat_map(|c| c.forms.clone()));
        }
        let back: Vec<Cand> = outdated.iter().map(|id| w.queued[id].clone()).collect();
        for key in back.iter().flat_map(|c| c.forms.iter().chain([&c.key])) {
            self.wave.used.remove(key);
        }
        if self.wave.stale == Stale::AfterNext {
            self.wave.pool_add(back.clone());
        }
        let need = AHEAD.saturating_sub(waiting);
        let picks = self.wave_choose(&before, &near, need);
        let ready = self.wave_ready(picks);
        if ready.is_empty() {
            back.iter().for_each(|c| self.wave.mark_used(c));
            if self.wave.stale == Stale::Everything && !self.wave.busy {
                self.wave.error = Some(self.wave_empty_text());
                self.wave_changed();
            }
            return;
        }
        self.wave.stale = Stale::Nothing;
        self.wave.error = None;
        let first = self.wave_append(ready);
        for id in outdated {
            self.queue.remove(id);
        }
        if at > 2 * KEEP_PLAYED {
            for id in order[..at - KEEP_PLAYED].iter().filter(|id| self.wave.queued.contains_key(id)) {
                self.queue.remove(*id);
            }
        }
        self.queue_reset();
        if self.wave.ended
            && let Some(next) = self.queue.next_after_active(false).or(first)
        {
            self.wave.ended = false;
            self.play_entry(next);
        }
    }

    /// Следующие `count` треков. `near` — что нельзя повторить ни в коем случае.
    fn wave_choose(&mut self, before: &[Cand], near: &HashSet<TrackKey>, count: usize) -> Vec<Cand> {
        if count == 0 {
            return Vec::new();
        }
        let pick = |w: &mut WaveRuntime, before: &[Cand], count| {
            let (used, disliked) = (&w.used, &w.disliked_forms);
            w.picker.choose(&w.pool, &w.taste, &w.settings, |c| offered(used, disliked, c), before, count)
        };
        let mut picks = pick(&mut self.wave, before, count);
        let net = self.wave_net();
        if picks.len() < count && (!net || self.wave.settings.familiarity == Some(WaveFamiliarity::Favorite)) {
            // Избранное и своя фонотека конечны: когда прозвучало всё, музыка идёт по второму кругу.
            self.wave.used = near.iter().cloned().chain(picks.iter().flat_map(|c| c.forms.clone())).collect();
            self.wave_gather_own(!net);
            let before: Vec<Cand> = before.iter().chain(&picks).cloned().collect();
            picks.extend(pick(&mut self.wave, &before, count - picks.len()));
        }
        picks
    }

    /// Записи выбранных треков; трек каталога сохраняется в базе, обложка докачивается в фоне.
    fn wave_ready(&mut self, picks: Vec<Cand>) -> Vec<(Cand, RecordingId, Option<CandidateId>)> {
        let mut out = Vec::with_capacity(picks.len());
        for mut c in picks {
            let (recording, candidate, cover) = match &c.item {
                Item::Record(r, copy) => (*r, *copy, None),
                Item::Remote(t) => {
                    let (pid, name, _) = self.net_provider(t);
                    let track = t.remote();
                    let url = track.cover_url.clone();
                    match self.remote.register_tracks(&self.db, vec![track], &pid, &name, Vec::new()).pop() {
                        Some(row) => (row.recording_id, None, url.filter(|_| row.cover_key.is_none()).map(|url| (pid, name, url))),
                        None => continue,
                    }
                }
            };
            // Не сохранилось — не предлагаем снова; об ошибке уже сказано.
            self.wave.mark_used(&c);
            let Some((recording, candidate)) = self.promote_for_queue(recording, candidate) else { continue };
            if let Some((pid, name, url)) = cover {
                self.remote.fetch_saved_covers(&pid, &name, vec![(recording, url)]);
            }
            c.item = Item::Record(recording, candidate);
            out.push((c, recording, candidate));
        }
        self.apply_promoted_covers();
        out
    }

    /// Ставит в конец очереди; возвращает первое вхождение.
    fn wave_append(&mut self, ready: Vec<(Cand, RecordingId, Option<CandidateId>)>) -> Option<QueueEntryId> {
        let mut first = None;
        for (cand, recording, candidate) in ready {
            let id = self.queue.append(recording, candidate);
            self.wave.queued.insert(id, cand);
            first.get_or_insert(id);
        }
        first
    }

    /// Перечитывает вкус и добавляет в запас свои треки. `alone` — новых из сети не будет.
    fn wave_gather_own(&mut self, alone: bool) {
        match self.wave_own(alone) {
            Ok(list) => self.wave.pool_add(list),
            Err(e) => log::warn!("волна: вкус не прочитан: {e}"),
        }
    }

    fn wave_own(&mut self, alone: bool) -> storage::Result<Vec<Cand>> {
        let now = unix_ms();
        let listens = self.db.mix_listens(now, HISTORY_LIMIT)?;
        let favorites = self.db.mix_favorites(now, FAVORITES_LIMIT)?;
        let mut ids: Vec<RecordingId> = listens.iter().map(|l| l.recording_id).chain(favorites.iter().copied()).collect();
        ids.sort_unstable_by_key(|r| r.0);
        ids.dedup();
        let rows: HashMap<RecordingId, (TrackKey, MixTrackRow)> = self
            .db
            .mix_tracks(&ids)?
            .into_iter()
            .map(|r| (r.recording_id, (song_key(&r.title, &r.artist), r)))
            .collect();
        let plays = listens
            .iter()
            .filter(|l| l.completed || l.listened_ms >= COUNTED_MS)
            .filter_map(|l| rows.get(&l.recording_id).map(|r| (&r.0, l.played_at_ms)));
        let liked = favorites.iter().filter_map(|id| rows.get(id)).map(|r| &r.0);
        let songs: HashMap<RecordingId, Landmark> = rows
            .iter()
            .filter_map(|(id, (_, r))| {
                let key = song_forms(&r.title, &r.artist).into_iter().next()?;
                let (title, artist) = (r.title.clone(), main_artist(&r.artist).to_owned());
                Some((*id, Landmark { key, title, artist, duration_ms: r.duration_ms.map(u64::from), video: None }))
            })
            .collect();
        let counted = |l: &&storage::MixListen| l.completed || l.listened_ms >= COUNTED_MS;
        let loved = listens.iter().filter(counted).filter_map(|l| Some((songs.get(&l.recording_id)?, l.played_at_ms)));
        self.wave.taste = WaveTaste::new(plays, liked, now)
            .with_songs(loved, favorites.iter().filter_map(|id| songs.get(id)), now);
        // Своё — избранное, файлы и то, что включали не раз; остальное из истории — недавние новинки.
        let mut times: HashMap<RecordingId, usize> = HashMap::new();
        for l in listens.iter().filter(counted) {
            *times.entry(l.recording_id).or_default() += 1;
        }
        let settled = |r: &MixTrackRow| {
            r.favorite_at_ms.is_some() || r.source.is_none() || times.get(&r.recording_id).is_some_and(|n| *n >= 2)
        };
        let resting = self.reactions.resting(now);

        let familiarity = self.wave.settings.familiarity;
        let mut own: Vec<RecordingId> = Vec::new();
        let (with_heard, limit) = match familiarity {
            Some(WaveFamiliarity::Favorite) => (false, OWN_ONLY),
            None => (true, if alone { OWN_ONLY } else { OWN_BLEND }),
            Some(WaveFamiliarity::Popular) if alone => (true, OWN_ONLY),
            // Своё здесь ни к чему: нужны незнакомые или известные всем.
            _ => (false, 0),
        };
        if limit > 0 {
            own.extend(&favorites);
        }
        let mut seen: HashSet<RecordingId> = own.iter().copied().collect();
        if with_heard {
            own.extend(listens.iter().map(|l| l.recording_id).filter(|r| seen.insert(*r)).take(HEARD));
        }
        let mut list: Vec<(TrackKey, MixTrackRow)> = own.iter().filter_map(|id| rows.get(id).cloned()).collect();
        if with_heard && (alone || list.is_empty()) {
            let extra = self.db.wave_library(LIBRARY)?;
            list.extend(extra.into_iter().filter(|r| !seen.contains(&r.recording_id)).map(|r| (song_key(&r.title, &r.artist), r)));
        }
        self.wave.known.clear();
        for (_, r) in rows.values() {
            for form in song_forms(&r.title, &r.artist) {
                self.wave.known.entry(form).or_insert(r.recording_id);
            }
        }
        shuffle(&mut list, &mut Rng::from_clock());
        let mut out = Vec::new();
        for (_, r) in list {
            if out.len() >= limit {
                break;
            }
            let mut c = Cand::new(&r.title, &r.artist, r.duration_ms.map(u64::from), Item::Record(r.recording_id, None));
            if r.candidate_id.is_none() || self.wave.offered(&c) {
                continue;
            }
            let Some(copy) = self.playable_copy(r.recording_id) else { continue };
            c.item = Item::Record(r.recording_id, Some(copy));
            // Избранное слушатель выбрал сам: там отдых ни к чему.
            c.resting = familiarity != Some(WaveFamiliarity::Favorite) && resting(&c.forms, settled(&r));
            c.known = true;
            c.local = self.wave_is_local(copy);
            out.push(c);
        }
        Ok(out)
    }

    fn wave_is_local(&self, copy: CandidateId) -> bool {
        !self.is_remote(copy) || self.downloads.is_cached(copy)
    }

    /// Треки из сети → запас. Известная песня играет своей копией, под каким бы названием её ни дал каталог.
    fn wave_absorb(&mut self, tracks: Vec<Advice>) {
        let resting = self.reactions.resting(unix_ms());
        let mut library: HashMap<String, HashMap<TrackKey, RecordingId>> = HashMap::new();
        let mut out = Vec::with_capacity(tracks.len());
        for Advice { track, rank, source } in tracks {
            let (title, artist, duration) = (track.title().to_owned(), track.artist().to_owned(), track.duration_ms());
            let mut c = Cand::new(&title, &artist, duration, Item::Remote(Box::new(track)));
            if self.wave.offered(&c) {
                continue;
            }
            let files = library.entry(c.key.1.clone()).or_insert_with(|| {
                let rows = self.db.mix_artist_tracks(&normalize(&c.artist), ARTIST_TRACKS).unwrap_or_default();
                rows.iter().flat_map(|r| song_forms(&r.title, &r.artist).into_iter().map(|f| (f, r.recording_id))).collect()
            });
            let own = c.forms.iter().find_map(|f| files.get(f).or_else(|| self.wave.known.get(f))).copied();
            c.rank = rank;
            c.known = own.is_some();
            c.sources.extend(source.map(|(key, near)| (Source::Song(key), near)));
            c.resting = resting(&c.forms, c.known);
            // Незнакомому незачем ждать своей очереди: новинок хватает.
            if c.resting && !c.known {
                continue;
            }
            if let Some(rec) = own
                && let Some(copy) = self.playable_copy(rec)
            {
                c.local = self.wave_is_local(copy);
                c.item = Item::Record(rec, Some(copy));
            }
            out.push(c);
        }
        self.wave.pool_add(out);
    }

    /// Задание рабочему потоку: искать новое (`gather`) и узнать звучание до `listen` треков.
    /// `false` — делать нечего.
    fn wave_spawn(&mut self, gather: bool, listen: usize, budget: Duration, delay: Duration) -> bool {
        // Найденное в YouTube Music играет через свой сервис адаптера.
        let songs = self.ytmusic_provider().2.then(|| self.song_radios.clone());
        let w = &mut self.wave;
        // Когда идём за новыми, большая часть вопросов — о них.
        let ask = if listen == 0 { Vec::new() } else { w.to_ask(if gather { listen / 4 } else { listen }) };
        let mut gather = gather.then(|| {
            let popular = w.settings.familiarity == Some(WaveFamiliarity::Popular);
            Gather {
                lots: w.picker.lots(&w.taste, SEEDS),
                wish: wish(&w.settings),
                ids: HashMap::new(),
                popular,
                songs,
                listen: listen.saturating_sub(ask.len()),
                skip: w.used.iter().chain(&w.disliked).chain(&w.asked).cloned().collect(),
            }
        });
        if gather.is_none() && ask.is_empty() {
            return false;
        }
        w.busy = true;
        if let Some(g) = gather.as_mut().filter(|g| g.wish.is_some()) {
            let known = lock(&self.wave.memo);
            let new = g.lots.songs.iter().map(|s| &s.0.key).filter(|k| known.sound(k).is_none());
            let id = |k: &TrackKey| {
                let rows = self.db.candidate_rows_for_recording(*self.wave.known.get(k)?).ok()?;
                let row = rows.into_iter().find(|r| r.provider_key.ends_with("/deezer"))?;
                Some((k.clone(), row.external_id.parse().ok()?))
            };
            g.ids = new.filter_map(id).collect();
        }
        let w = &mut self.wave;
        let job = Job { cancel: w.cancel.clone(), delay, gather, ask, budget };
        let (epoch, memo) = (w.epoch, w.memo.clone());
        let (http, custom, tx) = (self.online_http.clone(), self.mix_catalog.clone(), self.self_tx.clone());
        let spawned = thread::Builder::new().name("wave".into()).spawn(move || {
            let net = NetCatalog::new(http);
            let cat: &dyn MixCatalog = custom.as_deref().unwrap_or(&net);
            let found = catalog::run(cat, &memo, job);
            let _ = tx.send(Msg::Wave(WaveMsg { epoch, found }));
        });
        if let Err(e) = spawned {
            log::warn!("поток волны не запущен: {e}");
            self.wave.busy = false;
            return false;
        }
        true
    }

    /// Звучание любимых песен узнаём один раз: дальше «Засыпаю» и прочие настройки ищут сразу.
    fn wave_remember_sounds(&mut self, learned: Vec<(TrackKey, Option<f32>)>) {
        if learned.is_empty() {
            return;
        }
        let sounds = &mut self.wave.sounds;
        sounds.retain(|s| learned.iter().all(|l| l.0 != s.0));
        sounds.extend(learned);
        sounds.drain(..sounds.len().saturating_sub(SOUNDS_LIMIT));
        match serde_json::to_string(&self.wave.sounds) {
            Ok(json) => self.save_setting(SOUNDS_KEY, &json),
            Err(e) => log::warn!("звучание песен не сохранено: {e}"),
        }
    }

    /// Ответ рабочего потока.
    pub(super) fn finish_wave(&mut self, msg: WaveMsg) {
        if msg.epoch != self.wave.epoch {
            return;
        }
        self.wave.busy = false;
        let heard = !msg.found.asked.is_empty();
        self.wave.asked.extend(msg.found.asked);
        self.wave.picker.looked_around(&msg.found.seeds);
        self.wave_remember_sounds(msg.found.learned);
        let silent = msg.found.failed && msg.found.tracks.is_empty();
        self.wave_absorb(msg.found.tracks);
        // Новых нет: дальше — своя музыка, а без связи лучше та, что играет без сети.
        if self.wave.free().count() <= AHEAD {
            self.wave_gather_own(true);
        }
        if silent && self.wave.free().any(|c| c.local) {
            self.wave.pool.retain(|c| c.local);
        }
        if self.wave.loading.is_some() {
            self.wave_begin();
        } else if self.wave.active {
            // Узнали звучание: ждущие треки можно подобрать точнее, если есть к чему стремиться.
            if heard && self.wave.picker.target(&self.wave.settings).is_some() {
                self.wave.stale = self.wave.stale.max(Stale::AfterNext);
            }
            self.wave_plan();
        }
        self.wave_changed();
    }
}
