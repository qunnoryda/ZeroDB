//! Перенос музыки между устройствами (ADR 0004): тот же трек, то же место, та же очередь.
//!
//! Переносит новое устройство: просит очередь у активного, находит текущий трек у себя (или замену в сети) и
//! готовит его. Прежнее играет, пока здесь не зазвучало: до первого звука остальные видят это устройство стоящим.

use std::collections::VecDeque;
use std::path::Path;
use std::time::{Duration, Instant};

use cloud::{SharedQueue, SharedTrack};
use core_model::i18n::{tr, trf};
use core_model::{CandidateId, PlaybackStatus, QueueEntryId, RecordingId, RepeatMode, UiCommand};
use storage::TrackRef;

use super::{Core, Msg};
use crate::queue::QueueEntry;
use crate::substitute::{Substitute, find_substitute};

/// Сколько треков очереди передаём: до текущего и после него.
const BEFORE: usize = 20;
const AFTER: usize = 180;
/// Ответ с очередью.
const QUEUE_WAIT: Duration = Duration::from_secs(5);
/// На весь перенос — сюда или на другое устройство. Позже музыка не начинается: её уже не ждут.
const MOVE_WAIT: Duration = Duration::from_secs(30);
/// Первые секунды трека проще сыграть заново, чем ждать файл целиком.
const FROM_START_MS: u64 = 3_000;
/// Наибольшая разница длительностей, при которой файл с тем же названием — тот же трек.
const DURATION_SLACK_MS: u64 = 7_000;
/// Не начинать в последней секунде трека.
const TAIL_MS: u64 = 1_000;

#[derive(Default)]
pub(super) struct Handoffs {
    /// Музыка идёт сюда.
    here: Option<Handoff>,
    /// Музыку попросили забрать другое устройство: кто и до каких пор ждём.
    there: Option<(String, Instant)>,
    /// Треки принятой очереди без копии на этом устройстве: замену ищем по одному.
    missing: VecDeque<(QueueEntryId, RecordingId)>,
    searching: bool,
}

struct Handoff {
    id: String,
    source: String,
    /// До каких пор ждём первого звука.
    until: Instant,
    step: Step,
}

enum Step {
    /// Ждём очередь.
    Asked { until: Instant },
    /// Ищем замену текущему треку.
    Searching(Prepared),
    /// Очередь поставлена, трек готовится.
    Starting { entry: QueueEntryId, position_ms: u64, track: SharedTrack },
}

struct Prepared {
    tracks: Vec<(SharedTrack, RecordingId)>,
    index: usize,
    position_ms: u64,
    repeat: RepeatMode,
    /// Номера треков «Моей волны».
    wave: Vec<usize>,
}

/// Ответ поиска замены: текущему треку переноса или треку принятой очереди.
pub(super) struct CopyMsg {
    target: CopyFor,
    recording: RecordingId,
    found: Option<Substitute>,
}

enum CopyFor {
    Handoff(String),
    Entry(QueueEntryId),
}

impl Core {
    /// Нажали на устройство в списке: перенести музыку туда.
    pub(super) fn move_music(&mut self, device: &str) {
        if device == self.devices.me() {
            self.pull_music();
            return;
        }
        if self.devices.active().is_none_or(|active| active == device) {
            return;
        }
        self.cancel_handoff();
        self.devices.send_take(device);
        self.handoff.there = Some((device.to_owned(), Instant::now() + MOVE_WAIT));
        self.emit_devices();
    }

    /// Забрать музыку с активного устройства.
    pub(super) fn pull_music(&mut self) {
        let Some(source) = self.devices.active_other().map(str::to_owned) else { return };
        if self.handoff.here.as_ref().is_some_and(|h| h.source == source) {
            return;
        }
        self.cancel_handoff();
        let id = crate::account::random_id();
        self.devices.ask_queue(&source, &id);
        self.handoff.here = Some(Handoff { id, source, until: Instant::now() + MOVE_WAIT, step: Step::Asked { until: Instant::now() + QUEUE_WAIT } });
        self.emit_devices();
    }

    fn cancel_handoff(&mut self) {
        self.handoff.there = None;
        if let Some(h) = self.handoff.here.take()
            && matches!(h.step, Step::Starting { .. })
        {
            self.abandon_pending();
        }
    }

    fn fail_handoff(&mut self, message: String) {
        self.handoff.here = None;
        self.error(message);
        self.emit_devices();
    }

    /// На какое устройство сейчас переносится музыка.
    pub(super) fn moving_to(&self) -> Option<String> {
        if self.handoff.here.is_some() {
            return Some(self.devices.me().to_owned());
        }
        self.handoff.there.as_ref().map(|(id, _)| id.clone())
    }

    /// Вхождение, которое готовится, чтобы продолжить чужую музыку.
    pub(super) fn handoff_entry(&self) -> Option<QueueEntryId> {
        match self.handoff.here.as_ref()?.step {
            Step::Starting { entry, .. } => Some(entry),
            _ => None,
        }
    }

    /// С какого места начать: где трек сейчас на прежнем устройстве. `None` — с начала.
    pub(super) fn handoff_position(&self) -> Option<u64> {
        let h = self.handoff.here.as_ref()?;
        let Step::Starting { position_ms, track, .. } = &h.step else { return None };
        let same = self.devices.track_on(&h.source).is_some_and(|t| same_track(t, track));
        let now = self.devices.position_on(&h.source, Instant::now()).filter(|_| same).unwrap_or(*position_ms);
        start_position(now, track.duration_ms)
    }

    /// Сроки и итог переноса. Вызывается после каждого сообщения ядра.
    pub(super) fn handoff_tick(&mut self) {
        let now = Instant::now();
        if let Some((device, until)) = &self.handoff.there {
            let device = device.clone();
            if self.devices.active() == Some(device.as_str()) {
                self.handoff.there = None;
                self.emit_devices();
            } else if now >= *until {
                self.handoff.there = None;
                let name = self.devices.name_of(&device);
                self.error(trf("{} не отвечает", &[&name]));
                self.emit_devices();
            }
        }
        let Some(h) = &self.handoff.here else { return };
        if self.devices.active_other() != Some(h.source.as_str()) {
            // Музыка ушла на третье устройство, пропала вместе с прежним или включена здесь.
            let here = self.status == PlaybackStatus::Playing;
            if here || self.devices.active_other().is_some() {
                self.cancel_handoff();
                self.emit_devices();
                if here {
                    self.next_missing_copy();
                }
                return;
            }
        }
        if now >= h.until {
            self.abandon_pending();
            self.fail_handoff(tr("Недоступно здесь: трек не загрузился").to_owned());
            return;
        }
        match h.step {
            Step::Asked { until } if now >= until => {
                let name = self.devices.name_of(&h.source);
                self.fail_handoff(trf("{} не отвечает", &[&name]));
            }
            Step::Starting { entry, .. } => {
                let current = self.pending.map(|p| p.entry_id).or(self.resolving.map(|r| r.entry_id)).or(self.queue.active_id());
                let failed = !matches!(self.status, PlaybackStatus::PreparingPending | PlaybackStatus::Playing);
                if current != Some(entry) {
                    // Выбрали здесь другой трек.
                    self.handoff.here = None;
                    self.emit_devices();
                } else if failed {
                    self.fail_handoff(tr("Недоступно здесь: трек не загрузился").to_owned());
                } else if self.status == PlaybackStatus::Playing {
                    self.handoff.here = None;
                    self.emit_devices();
                    self.next_missing_copy();
                }
            }
            _ => {}
        }
    }

    /// Другое устройство забирает музыку: отдать очередь, не прерывая игру.
    pub(super) fn give_queue(&mut self, to: &str, id: String) {
        let order: Vec<QueueEntry> = self.queue.play_order().into_iter().filter_map(|id| self.queue.get(id).cloned()).collect();
        let Some(at) = order.iter().position(|e| Some(e.entry_id) == self.queue.active_id()) else { return };
        let window = at.saturating_sub(BEFORE)..(at + 1 + AFTER).min(order.len());
        let mut index = 0;
        let mut wave = Vec::new();
        let mut tracks = Vec::with_capacity(window.len());
        for i in window {
            if i == at {
                index = tracks.len();
            }
            let duration = if i == at { self.duration_ms } else { None };
            match self.shared_track(order[i].recording_id, duration) {
                Some(t) if !t.title.trim().is_empty() => {
                    if self.wave_owns(order[i].entry_id) {
                        wave.push(tracks.len());
                    }
                    tracks.push(t);
                }
                // Без описания текущего трека переносить нечего.
                _ if i == at => return,
                _ => {}
            }
        }
        let repeat = self.queue.repeat().as_setting().to_owned();
        let position_ms = self.current_position();
        self.devices.send_queue(&SharedQueue { to: to.to_owned(), id, index, position_ms, repeat: Some(repeat), wave, tracks });
    }

    /// Пришла очередь: найти треки у себя и начать с текущего.
    pub(super) fn take_queue(&mut self, from: &str, queue: SharedQueue) {
        let expected = self
            .handoff
            .here
            .as_ref()
            .is_some_and(|h| h.source == from && h.id == queue.id && matches!(h.step, Step::Asked { .. }));
        if !expected || queue.tracks.len() > BEFORE + AFTER + 1 {
            return;
        }
        let index = match current_index(&queue.tracks, queue.index, self.devices.track_on(from)) {
            Current::At(index) => index,
            Current::Moved => {
                // Там включили другую музыку, пока шёл ответ: просим очередь заново.
                let id = crate::account::random_id();
                self.devices.ask_queue(from, &id);
                if let Some(h) = &mut self.handoff.here {
                    h.id = id;
                    h.step = Step::Asked { until: Instant::now() + QUEUE_WAIT };
                }
                return;
            }
            Current::Broken => return self.fail_handoff(tr("Недоступно здесь: очередь пуста").to_owned()),
        };
        // Активное ушло на другой трек, пока шёл ответ: место возьмём из его `state`.
        let position_ms = if index == queue.index { queue.position_ms } else { 0 };
        let mut tracks = Vec::with_capacity(queue.tracks.len());
        for t in queue.tracks {
            match self.own_recording(&t) {
                Ok(recording) => tracks.push((t, recording)),
                Err(e) => {
                    log::warn!("перенос: трек не найден и не записан: {e}");
                    return self.fail_handoff(tr("Недоступно здесь: очередь не принята").to_owned());
                }
            }
        }
        let recording = tracks[index].1;
        let repeat = queue.repeat.as_deref().and_then(RepeatMode::from_setting).unwrap_or(RepeatMode::Off);
        let prepared = Prepared { tracks, index, position_ms, repeat, wave: queue.wave };
        match self.playable_copy(recording) {
            Some(candidate) => self.start_handoff(prepared, candidate),
            None => {
                let Some(h) = &mut self.handoff.here else { return };
                let target = CopyFor::Handoff(h.id.clone());
                let track = prepared.tracks[index].0.clone();
                h.step = Step::Searching(prepared);
                if !self.search_copy(target, recording, &track.title, &track.artist, track.duration_ms) {
                    self.fail_handoff(not_here());
                }
            }
        }
    }

    /// Своя запись чужого трека; нет — создаётся: с сетевой копией, если она известна, иначе только описание.
    pub(super) fn own_recording(&mut self, t: &SharedTrack) -> storage::Result<RecordingId> {
        let copy = t.provider.as_deref().zip(t.external_id.as_deref());
        let known = self.db.find_shared_recording(t.uid.as_deref(), copy, t.isrc.as_deref())?;
        // Известная запись может быть без копии (пришла синхронизацией), а файл — лежать под другой.
        if let Some(id) = known
            && self.playable_copy(id).is_some()
        {
            return Ok(id);
        }
        let files = self.db.recordings_with_file(&t.title, &t.artist, t.duration_ms, DURATION_SLACK_MS)?;
        if let Some(id) = files.into_iter().find(|id| self.playable_copy(*id).is_some()) {
            return Ok(id);
        }
        if let Some(id) = known {
            return Ok(id);
        }
        self.db.resolve_track_ref(&TrackRef {
            title: t.title.clone(),
            artist: t.artist.clone(),
            album: t.album.clone().unwrap_or_default(),
            duration_ms: t.duration_ms.and_then(|d| u32::try_from(d).ok()),
            isrc: t.isrc.clone(),
            path: None,
            provider: t.provider.clone(),
            external_id: t.external_id.clone(),
        })
    }

    /// Копия, которая играет на этом устройстве: свой файл, скачанная или из включённого источника.
    pub(super) fn playable_copy(&self, recording: RecordingId) -> Option<CandidateId> {
        let rows = self.db.candidate_rows_for_recording(recording).ok()?;
        let file = |c: CandidateId| self.db.local_path_for_candidate(c).ok().flatten();
        if let Some(own) = rows.iter().find(|r| file(r.candidate_id).is_some_and(|p| Path::new(&p).exists())) {
            return Some(own.candidate_id);
        }
        let network = || rows.iter().filter(|r| file(r.candidate_id).is_none());
        network()
            .find(|r| self.downloads.is_cached(r.candidate_id))
            .or_else(|| network().find(|r| self.remote.source_enabled(&r.provider_key)))
            .map(|r| r.candidate_id)
    }

    /// Заменить очередь принятой и готовить текущий трек.
    fn start_handoff(&mut self, prepared: Prepared, candidate: CandidateId) {
        self.handle_ui(UiCommand::Stop);
        self.radio_stop();
        self.wave_stop();
        self.queue.set_shuffle(false);
        self.queue.set_repeat(prepared.repeat);
        self.queue.clear(false);
        self.handoff.missing.clear();
        let mut start = None;
        let mut entries = Vec::with_capacity(prepared.tracks.len());
        for (i, (track, recording)) in prepared.tracks.iter().enumerate() {
            if i == prepared.index {
                start = Some((self.queue.append(*recording, Some(candidate)), track.clone()));
                entries.extend(start.as_ref().map(|s| (s.0, Some(candidate))));
                continue;
            }
            let copy = self.playable_copy(*recording);
            let entry = self.queue.append(*recording, copy);
            entries.push((entry, copy));
            if copy.is_none() && i > prepared.index {
                self.handoff.missing.push_back((entry, *recording));
            }
        }
        let Some((entry, track)) = start else { return };
        let wave = prepared.wave.iter().filter_map(|i| {
            let ((track, recording), (entry, copy)) = (prepared.tracks.get(*i)?, *entries.get(*i)?);
            Some((entry, track, *recording, copy))
        });
        self.wave_take(entry, wave.collect());
        if let Some(h) = &mut self.handoff.here {
            h.step = Step::Starting { entry, position_ms: prepared.position_ms, track };
        }
        self.queue_reset();
        self.play_entry(entry);
    }

    fn search_copy(&mut self, target: CopyFor, recording: RecordingId, title: &str, artist: &str, duration_ms: Option<u64>) -> bool {
        let sources = self.remote.substitute_sources("");
        if sources.is_empty() {
            return false;
        }
        let (title, artist, tx) = (title.to_owned(), artist.to_owned(), self.self_tx.clone());
        std::thread::Builder::new()
            .name("handoff-copy".into())
            .spawn(move || {
                let found = find_substitute(&sources, &title, &artist, duration_ms);
                let _ = tx.send(Msg::HandoffCopy(CopyMsg { target, recording, found }));
            })
            .is_ok()
    }

    pub(super) fn finish_handoff_copy(&mut self, msg: CopyMsg) {
        let attached = msg.found.and_then(|sub| {
            self.remote
                .attach_remote(&mut self.db, msg.recording, sub.track, sub.provider_id, sub.provider_name)
                .inspect_err(|e| log::warn!("перенос: копия не сохранена: {e}"))
                .ok()
        });
        match msg.target {
            CopyFor::Handoff(id) => {
                let waiting = self.handoff.here.as_ref().is_some_and(|h| h.id == id && matches!(h.step, Step::Searching(_)));
                if !waiting {
                    return;
                }
                let Some(candidate) = attached else { return self.fail_handoff(not_here()) };
                let Some(Handoff { id, source, until, step: Step::Searching(prepared) }) = self.handoff.here.take() else { return };
                self.handoff.here = Some(Handoff { id, source, until, step: Step::Asked { until } });
                self.start_handoff(prepared, candidate);
            }
            CopyFor::Entry(entry) => {
                self.handoff.searching = false;
                if let Some(candidate) = attached
                    && self.queue.get(entry).is_some_and(|e| e.recording_id == msg.recording)
                {
                    self.queue.set_candidate(entry, candidate);
                    self.queue_reset();
                } else {
                    self.room_copy_missing(entry);
                }
                self.next_missing_copy();
            }
        }
    }

    /// Найти в сети копии вхождениям, у которых здесь ничего не играет.
    pub(super) fn find_copies(&mut self, entries: impl IntoIterator<Item = (QueueEntryId, RecordingId)>) {
        self.handoff.missing.extend(entries);
        self.next_missing_copy();
    }

    /// Замена следующему треку принятой очереди, у которого здесь нет копии.
    fn next_missing_copy(&mut self) {
        while !self.handoff.searching
            && let Some((entry, recording)) = self.handoff.missing.pop_front()
        {
            if self.queue.get(entry).is_none() {
                continue;
            }
            let Some(meta) = self.db.recording_meta(recording).ok().flatten() else { continue };
            self.handoff.searching =
                self.search_copy(CopyFor::Entry(entry), recording, &meta.title, &meta.artist, meta.duration_ms);
            if !self.handoff.searching {
                self.handoff.missing.clear();
                self.room_copy_missing(entry);
            }
        }
    }
}

pub(super) fn not_here() -> String {
    tr("Недоступно здесь: такого трека нет ни среди файлов, ни в сети").to_owned()
}

pub(super) fn same_track(a: &SharedTrack, b: &SharedTrack) -> bool {
    match (&a.uid, &b.uid) {
        (Some(x), Some(y)) => x == y,
        _ => a.title == b.title && a.artist == b.artist,
    }
}

/// Место начала; `None` — с начала: трек только начался или уже закончился.
fn start_position(now: u64, duration_ms: Option<u64>) -> Option<u64> {
    let ended = duration_ms.is_some_and(|d| now.saturating_add(TAIL_MS) >= d);
    Some(now).filter(|p| *p > FROM_START_MS && !ended)
}

#[derive(Debug, PartialEq, Eq)]
enum Current {
    At(usize),
    /// Играет трек не из этой очереди.
    Moved,
    /// `index` вне очереди.
    Broken,
}

/// Какой трек очереди текущий: `index`, а если устройство уже перешло на другой — он.
fn current_index(tracks: &[SharedTrack], index: usize, playing: Option<&SharedTrack>) -> Current {
    let Some(given) = tracks.get(index) else { return Current::Broken };
    let Some(now) = playing.filter(|t| !same_track(t, given)) else { return Current::At(index) };
    let after = (index + 1..tracks.len()).chain(0..index);
    after.into_iter().find(|i| same_track(&tracks[*i], now)).map_or(Current::Moved, Current::At)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(title: &str) -> SharedTrack {
        SharedTrack { title: title.into(), artist: "И".into(), ..Default::default() }
    }

    #[test]
    fn follows_the_device_that_moved_on() {
        let tracks = [track("а"), track("б"), track("в"), track("б")];
        assert_eq!(current_index(&tracks, 0, Some(&track("а"))), Current::At(0));
        assert_eq!(current_index(&tracks, 0, Some(&track("б"))), Current::At(1), "перешло на следующий");
        assert_eq!(current_index(&tracks, 2, Some(&track("б"))), Current::At(3), "сначала ищем впереди");
        assert_eq!(current_index(&tracks, 2, Some(&track("чужой"))), Current::Moved);
        assert_eq!(current_index(&tracks, 2, None), Current::At(2));
        assert_eq!(current_index(&tracks, 9, None), Current::Broken);
        assert_eq!(start_position(61_500, Some(200_000)), Some(61_500));
        assert_eq!(start_position(1_000, Some(200_000)), None, "только начался");
        assert_eq!(start_position(199_500, Some(200_000)), None, "закончился — с начала");
        assert_eq!(start_position(61_500, None), Some(61_500));
        let with_uid = |uid: &str| SharedTrack { uid: Some(uid.into()), ..track("а") };
        assert!(!same_track(&with_uid("1"), &with_uid("2")), "одно название — разные записи");
        assert!(same_track(&with_uid("1"), &track("а")));
    }
}
