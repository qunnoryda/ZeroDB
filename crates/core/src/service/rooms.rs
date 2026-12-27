//! Комнаты «Слушать вместе» (ADR 0006): несколько аккаунтов слушают одно и то же.
//!
//! Плеер и очередь ведущего — источник истины. Он рассказывает, что и где играет; гость находит тот же трек у
//! себя и держится того же места. Своя очередь гостя откладывается и возвращается после выхода.

use std::time::{Duration, Instant};

use cloud::{Config, Device, DeviceLink, LinkEvent, PlaybackState, RemoteAction, RemoteCommand, RoomInfo, SharedStatus, SharedTrack, Suggestion};
use core_model::i18n::tr;
use core_model::{
    CoreEvent, EnqueueMode, HomeCommand, LibraryCommand, PlaybackStatus, PlaylistCommand, QueueEntryId, RecordingId, RepeatMode,
    RoomCommand, RoomMember, RoomStatus, UiCommand, WaveCommand,
};

use super::devices::Here;
use super::handoff::{not_here, same_track};
use super::{Core, Msg};
use crate::queue::{Queue, QueueEntry};

/// Не дальше этого трек начинается по мере загрузки; дальше — ждём файл целиком.
pub(super) const LIVE_JOIN_MS: u64 = 3_000;
/// `state` не чаще этого; последнее изменение ждёт.
const SHARE_GAP: Duration = Duration::from_millis(300);
/// Сверка места, пока играет.
const SHARE_EVERY: Duration = Duration::from_secs(10);
/// Насколько место может разойтись с тем, что считают гости.
const SHARE_DRIFT_MS: u64 = 500;
/// Гость перематывает, если разошёлся больше, и не чаще `SEEK_GAP`.
const FOLLOW_DRIFT_MS: u64 = 700;
const SEEK_GAP: Duration = Duration::from_secs(5);
/// Ближе к концу трека не перематываем: сейчас будет следующий.
const TAIL_MS: u64 = 2_000;
/// Гость перешёл к следующему треку раньше ведущего не больше чем на столько — это не ошибка.
const AHEAD_MS: u64 = 6_000;
/// Сколько следующих треков ведущий сообщает гостям.
const NEXT: usize = 5;
/// Нет ведущего: сразу после входа и пропал во время игры.
const FIND_HOST: Duration = Duration::from_secs(10);
const LOST_HOST: Duration = Duration::from_secs(60);
/// Сколько ждать входа в аккаунт после запуска.
const TOKEN_WAIT: Duration = Duration::from_secs(20);
const NAME_MAX: usize = 40;

/// Событие канала; `generation` отсекает прежнюю комнату.
pub struct RoomMsg {
    generation: u64,
    event: LinkEvent,
}

pub(super) struct Room {
    code: String,
    link: DeviceLink,
    /// Токен, который знает поток канала.
    token: String,
    me: String,
    online: bool,
    everyone: bool,
    members: Vec<Device>,
    side: Side,
}

enum Side {
    Host(Box<Host>),
    Guest(Box<Guest>),
}

#[derive(Default)]
struct Host {
    seq: i64,
    sent: Option<Sent>,
    /// Следующие треки, о которых уже рассказали.
    next: Vec<QueueEntryId>,
    /// Вошёл гость: рассказать всё, даже если ничего не изменилось.
    asked: bool,
    /// Изменение ждёт `SHARE_GAP`.
    held: bool,
}

struct Sent {
    entry: Option<QueueEntryId>,
    status: SharedStatus,
    speed: f32,
    position_ms: u64,
    at: Instant,
}

pub(super) struct Guest {
    host: Option<String>,
    /// Когда ведущий был в сети последний раз.
    host_seen: Instant,
    /// Ведущего хоть раз видели.
    found: bool,
    state: Option<(PlaybackState, Instant)>,
    next: Vec<SharedTrack>,
    /// Что стоит в очереди: треки ведущего.
    entries: Vec<(QueueEntryId, SharedTrack)>,
    /// Вхождение, которое уже включали: не загрузилось — не повторять по кругу.
    started: Option<QueueEntryId>,
    /// Остановили здесь сами: музыка ведущего не включается, пока не нажмут «Играть».
    held: bool,
    /// На паузу поставил ведущий.
    paused_by_host: bool,
    seek_at: Option<Instant>,
    /// Очередь очистили перед «играть список»: остаток списка ведущему не предлагаем.
    skip_rest: bool,
    /// `None` — ведущий ещё не ответил: своя музыка не тронута.
    saved: Option<Saved>,
}

impl Guest {
    fn new() -> Self {
        Self {
            host: None,
            host_seen: Instant::now(),
            found: false,
            state: None,
            next: Vec::new(),
            entries: Vec::new(),
            started: None,
            held: false,
            paused_by_host: false,
            seek_at: None,
            skip_rest: false,
            saved: None,
        }
    }
}

/// Своё, что вернётся после выхода.
struct Saved {
    queue: Vec<QueueEntry>,
    active: Option<QueueEntryId>,
    repeat: RepeatMode,
    shuffle: bool,
    speed: f32,
}

/// Где трек сейчас у ведущего.
fn position_at(state: &PlaybackState, at: Instant, now: Instant) -> u64 {
    let mut position = state.position_ms;
    if state.status == SharedStatus::Playing && state.speed.is_finite() {
        position = position.saturating_add((now.saturating_duration_since(at).as_millis() as f64 * state.speed.clamp(0.1, 10.0)) as u64);
    }
    match state.track.as_ref().and_then(|t| t.duration_ms).filter(|d| *d > 0) {
        Some(d) => position.min(d),
        None => position,
    }
}

/// Какое вхождение соответствует треку ведущего: текущее, затем ближайшее впереди, затем любое.
fn find_entry(entries: &[(QueueEntryId, SharedTrack)], current: Option<QueueEntryId>, track: &SharedTrack) -> Option<QueueEntryId> {
    let from = entries.iter().position(|(id, _)| Some(*id) == current).unwrap_or(0);
    let (before, ahead) = entries.split_at(from);
    ahead.iter().chain(before).find(|(_, t)| same_track(t, track)).map(|(id, _)| *id)
}

/// Гость уже на следующем треке, а ведущий доигрывает предыдущий: ждём его, а не возвращаемся.
fn slightly_ahead(
    entries: &[(QueueEntryId, SharedTrack)],
    current: Option<QueueEntryId>,
    target: QueueEntryId,
    position_ms: u64,
    duration_ms: Option<u64>,
) -> bool {
    let at = |id: QueueEntryId| entries.iter().position(|(e, _)| *e == id);
    let next = current.and_then(at).zip(at(target)).is_some_and(|(cur, tar)| cur == tar + 1);
    next && duration_ms.is_some_and(|d| position_ms.saturating_add(AHEAD_MS) >= d)
}

/// Имя для чужих людей. Почта вместо имени наружу не уходит.
fn public_name(name: &str) -> String {
    let name: String = name.trim().chars().take(NAME_MAX).collect();
    if name.is_empty() || name.contains('@') { tr("Слушатель") } else { name }
}

impl Core {
    /// Гость, который уже слушает ведущего.
    pub(super) fn room_guest(&self) -> Option<&Guest> {
        match &self.room.as_ref()?.side {
            Side::Guest(g) => g.saved.is_some().then_some(&**g),
            Side::Host(_) => None,
        }
    }

    fn guest_mut(&mut self) -> Option<&mut Guest> {
        match &mut self.room.as_mut()?.side {
            Side::Guest(g) => g.saved.is_some().then_some(&mut **g),
            Side::Host(_) => None,
        }
    }

    pub(super) fn room_in_hurry(&self) -> bool {
        matches!(self.room.as_ref().map(|r| &r.side), Some(Side::Host(h)) if h.held)
    }

    pub(super) fn emit_room(&self) {
        let status = self.room.as_ref().map(|r| {
            let mut members: Vec<RoomMember> = r
                .members
                .iter()
                .map(|d| RoomMember { name: public_name(&d.name), host: d.host, this: d.id == r.me })
                .collect();
            members.sort_by_cached_key(|m| (!m.host, m.name.to_lowercase()));
            RoomStatus { code: r.code.clone(), online: r.online, hosting: matches!(r.side, Side::Host(_)), everyone: r.everyone, members }
        });
        self.emit(CoreEvent::Room(status.unwrap_or_default()));
    }

    pub(super) fn handle_room(&mut self, cmd: RoomCommand) {
        match cmd {
            RoomCommand::Create => {
                let random = (0..4).map(|_| crate::account::random_id()).collect::<String>();
                let bytes = (0..random.len() / 2).filter_map(|i| u8::from_str_radix(random.get(i * 2..i * 2 + 2)?, 16).ok());
                if let Some(code) = core_model::room_code_from(bytes) {
                    self.open_room(code, true);
                }
            }
            RoomCommand::Join { code } => match core_model::parse_room_code(&code) {
                Some(code) if self.room.as_ref().is_some_and(|r| r.code == code) => {}
                Some(code) => self.open_room(code, false),
                None => self.error(tr("Такого кода комнаты не бывает: в нём 8 букв и цифр")),
            },
            RoomCommand::Leave => self.leave_room(None),
            RoomCommand::SetEveryone { on } => {
                if let Some(room) = &mut self.room
                    && let Side::Host(h) = &mut room.side
                {
                    room.everyone = on;
                    h.asked = true;
                    self.emit_room();
                }
            }
        }
    }

    fn open_room(&mut self, code: String, host: bool) {
        let Some(token) = self.account.access_token().map(str::to_owned) else {
            if self.account.user_id().is_some() {
                // Открыли по ссылке сразу после запуска: сессия ещё продлевается.
                self.room_wait.get_or_insert((code, host, Instant::now() + TOKEN_WAIT));
            } else {
                self.error(tr("Чтобы слушать вместе, войдите в аккаунт ZeroDB"));
            }
            return;
        };
        self.room_wait = None;
        self.leave_room(None);
        self.room_gen += 1;
        let (generation, tx) = (self.room_gen, self.self_tx.clone());
        let me = Device {
            id: crate::account::random_id(),
            name: public_name(self.account.chosen_name().unwrap_or_default()),
            platform: "windows".into(),
            app: env!("CARGO_PKG_VERSION").into(),
            host,
        };
        let link = DeviceLink::start_room(Config::from_env(), &code, token.clone(), me.clone(), move |event| {
            let _ = tx.send(Msg::Room(RoomMsg { generation, event }));
        });
        let link = match link {
            Ok(link) => link,
            Err(e) => {
                log::warn!("комната: канал не запущен: {e}");
                return self.error(tr("Нет связи с сервером ZeroDB. Попробуйте ещё раз"));
            }
        };
        let side = if host { Side::Host(Box::default()) } else { Side::Guest(Box::new(Guest::new())) };
        self.room = Some(Room { code, link, token, me: me.id, online: false, everyone: true, members: Vec::new(), side });
        self.emit_room();
    }

    /// Ведущий ответил: отложить свою очередь и настройки.
    fn become_guest(&mut self) {
        self.handle_ui(UiCommand::Stop);
        self.radio_stop();
        self.wave_stop();
        self.persist_queue();
        let saved = Saved {
            queue: self.queue.entries().to_vec(),
            active: self.queue.active_id(),
            repeat: self.queue.repeat(),
            shuffle: self.queue.shuffle(),
            speed: self.speed,
        };
        if let Some(Room { side: Side::Guest(g), .. }) = &mut self.room {
            g.saved = Some(saved);
        }
        self.queue.set_shuffle(false);
        self.queue.set_repeat(RepeatMode::Off);
        self.queue.clear(false);
        self.queue_reset();
        self.playback_changed();
    }

    /// Выйти; `why` — если не по своей воле.
    pub(super) fn leave_room(&mut self, why: Option<String>) {
        let guest = self.room_guest().is_some();
        if guest {
            self.handle_ui(UiCommand::Stop);
        }
        let Some(room) = self.room.take() else { return };
        self.room_gen += 1;
        match room.side {
            Side::Host(_) => room.link.send_room(&RoomInfo { closed: true, ..Default::default() }),
            Side::Guest(g) => if let Some(saved) = g.saved {
                self.queue = Queue::restore(saved.queue, saved.active);
                self.queue.set_repeat(saved.repeat);
                self.queue.set_shuffle(saved.shuffle);
                self.set_room_speed(saved.speed);
                self.restore_active_position();
                self.queue_reset();
                self.playback_changed();
                if let Some(rec) = self.queue.active().map(|e| e.recording_id) {
                    self.on_track_started(rec);
                }
            }
        }
        if let Some(why) = why {
            self.error(why);
        }
        self.emit_room();
    }

    pub(super) fn finish_room(&mut self, msg: RoomMsg) {
        if msg.generation != self.room_gen {
            return;
        }
        let Some(room) = &mut self.room else { return };
        let now = Instant::now();
        match msg.event {
            LinkEvent::Online => {
                room.online = true;
                match &mut room.side {
                    Side::Host(h) => h.asked = true,
                    Side::Guest(g) => {
                        g.host_seen = now;
                        room.link.ask_state();
                    }
                }
                self.emit_room();
            }
            LinkEvent::Offline => {
                room.online = false;
                self.emit_room();
            }
            LinkEvent::TokenRejected => {
                room.online = false;
                room.token.clear();
                self.account.force_refresh();
                self.emit_room();
            }
            LinkEvent::Denied => self.leave_room(Some(tr("Сервер ZeroDB пока не поддерживает комнаты"))),
            LinkEvent::Devices(list) => {
                if let Side::Guest(g) = &mut room.side {
                    if g.host.is_none() {
                        g.host = list.iter().find(|d| d.host).map(|d| d.id.clone());
                    }
                    if g.host.as_ref().is_some_and(|h| list.iter().any(|d| d.id == *h)) {
                        g.host_seen = now;
                        g.found = true;
                    }
                }
                room.members = list;
                self.emit_room();
            }
            LinkEvent::Ask => {
                if let Side::Host(h) = &mut room.side {
                    h.asked = true;
                }
            }
            LinkEvent::Playback { from, state } => {
                if let Side::Guest(g) = &mut room.side
                    && g.host.as_ref().is_none_or(|h| *h == from)
                    && g.state.as_ref().is_none_or(|(old, _)| state.seq > old.seq)
                {
                    g.host = Some(from);
                    g.state = Some((state, now));
                }
            }
            LinkEvent::Room { from, info } => {
                let Side::Guest(g) = &mut room.side else { return };
                if g.host.as_ref().is_some_and(|h| *h != from) {
                    return;
                }
                if info.closed {
                    return self.leave_room(Some(tr("Ведущий закрыл комнату")));
                }
                g.host = Some(from);
                g.next = info.next.into_iter().take(NEXT).collect();
                room.everyone = info.everyone;
                self.emit_room();
            }
            LinkEvent::Command(c) if room.everyone && matches!(room.side, Side::Host(_)) => {
                let command = match c.action {
                    RemoteAction::Play => UiCommand::Resume,
                    RemoteAction::Pause if !matches!(self.status, PlaybackStatus::Playing | PlaybackStatus::PreparingPending) => return,
                    RemoteAction::Pause => UiCommand::Pause,
                    RemoteAction::Next => UiCommand::NextTrack,
                    RemoteAction::Previous => UiCommand::PreviousTrack,
                    RemoteAction::Seek { position_ms } if self.queue.active().is_some() => {
                        let position = u64::try_from(position_ms).unwrap_or(0);
                        UiCommand::Seek { position_ms: self.duration_ms.map_or(position, |d| position.min(d)) }
                    }
                    _ => return,
                };
                self.handle_ui(command);
            }
            LinkEvent::Suggest(s) if room.everyone && matches!(room.side, Side::Host(_)) => self.accept_suggestion(s),
            _ => {}
        }
    }

    /// Гость предложил трек.
    fn accept_suggestion(&mut self, s: Suggestion) {
        let recording = match self.own_recording(&s.track) {
            Ok(recording) => recording,
            Err(e) => return log::warn!("комната: предложенный трек не записан: {e}"),
        };
        let copy = self.playable_copy(recording);
        // Трек уже в очереди — включаем его, а не второй такой же.
        let known = self.queue.entries().iter().find(|e| e.recording_id == recording).map(|e| e.entry_id);
        match (s.play && copy.is_some(), known) {
            (true, Some(entry_id)) => self.handle_ui(UiCommand::PlayQueueEntry { entry_id, candidate_override: None }),
            (true, None) => {
                self.handle_ui(UiCommand::PlayRecording { recording_id: recording, candidate_id: copy, enqueue_mode: EnqueueMode::PlayNow });
            }
            (false, _) => {
                let entry = if s.play { self.queue.insert_next(recording, copy) } else { self.queue.append(recording, copy) };
                self.queue_reset();
                if copy.is_none() {
                    self.find_copies([(entry, recording)]);
                }
            }
        }
    }

    // ------------------------------------------------------------------ команды гостя

    /// Команда, которую в комнате выполняет не этот плеер. `true` — дальше она не идёт.
    pub(super) fn room_takes(&mut self, cmd: &UiCommand) -> bool {
        use UiCommand as C;
        let everyone = self.room.as_ref().is_some_and(|r| r.everyone);
        let Some(g) = self.guest_mut() else { return false };
        let running = g.state.as_ref().is_some_and(|(s, _)| s.status == SharedStatus::Playing);
        let skip_rest = std::mem::take(&mut g.skip_rest);
        let action = match cmd {
            C::Resume => {
                g.held = false;
                if running {
                    // Ведущий играет, а здесь тихо: догоняем.
                    g.paused_by_host = true;
                    g.started = None;
                    return true;
                }
                RemoteAction::Play
            }
            C::Pause | C::Stop if !everyone => {
                g.held = true;
                self.handle_ui(C::Pause);
                return true;
            }
            C::Pause | C::Stop => RemoteAction::Pause,
            C::NextTrack => RemoteAction::Next,
            C::PreviousTrack => RemoteAction::Previous,
            C::Seek { position_ms } => RemoteAction::Seek { position_ms: i64::try_from(*position_ms).unwrap_or(i64::MAX) },
            C::PlayRecording { recording_id, candidate_id, enqueue_mode: mode }
            | C::EnqueueRecording { recording_id, candidate_id, mode } => {
                g.skip_rest = skip_rest;
                if self.guest_may() {
                    if let Some((recording, _)) = self.promote_for_queue(*recording_id, *candidate_id) {
                        self.suggest(recording, *mode == EnqueueMode::PlayNow);
                    }
                }
                return true;
            }
            C::EnqueueRecordings { recording_ids, .. } => {
                // «Играть список» — очередь ведущего одним нажатием не заваливаем: уходит выбранный трек.
                if !skip_rest && self.guest_may() {
                    for id in recording_ids.iter().take(NEXT * 4) {
                        if let Some((recording, _)) = self.promote_for_queue(*id, None) {
                            self.suggest(recording, false);
                        }
                    }
                }
                return true;
            }
            C::PlayQueueEntry { entry_id, .. } => {
                let track = g.entries.iter().find(|(id, _)| id == entry_id).map(|(_, t)| t.clone());
                if let Some(track) = track
                    && self.guest_may()
                {
                    self.send_suggestion(track, true);
                }
                return true;
            }
            C::ClearQueue { keep_active: false } => {
                g.skip_rest = true;
                return true;
            }
            C::ClearQueue { .. }
            | C::RemoveQueueEntry { .. }
            | C::MoveQueueEntry { .. }
            | C::SelectEntryCandidate { .. }
            | C::SetRepeatMode { .. }
            | C::SetShuffle { .. }
            | C::SetSpeed { .. }
            | C::StartRadio { .. }
            | C::CancelPendingPlay
            | C::MoveMusic { .. }
            | C::Wave(WaveCommand::Start)
            | C::Home(HomeCommand::PlayMix { .. })
            | C::Playlist(PlaylistCommand::Play { .. })
            | C::Library(LibraryCommand::OpenPaths { .. }) => {
                self.error(tr("В комнате очередь ведёт ведущий. Чтобы включить своё, выйдите из комнаты"));
                return true;
            }
            _ => return false,
        };
        if self.guest_may()
            && let Some(room) = &self.room
            && let Some(to) = self.room_guest().and_then(|g| g.host.clone())
        {
            room.link.send_command(&RemoteCommand { to, id: crate::account::random_id(), action });
        }
        true
    }

    /// Гостям разрешено управлять; нет — сказать об этом.
    fn guest_may(&self) -> bool {
        let may = self.room.as_ref().is_some_and(|r| r.everyone);
        if !may {
            self.error(tr("Музыкой в этой комнате управляет только ведущий"));
        }
        may
    }

    fn suggest(&self, recording: RecordingId, play: bool) {
        if let Some(track) = self.room_track(recording, None) {
            self.send_suggestion(track, play);
        }
    }

    fn send_suggestion(&self, track: SharedTrack, play: bool) {
        if let Some(room) = &self.room
            && let Some(to) = self.room_guest().and_then(|g| g.host.clone())
        {
            room.link.send_suggestion(&Suggestion { to, track, play });
        }
    }

    /// Описание трека для людей с другими аккаунтами: `uid` за пределами своего ничего не значит.
    fn room_track(&self, recording: RecordingId, duration_ms: Option<u64>) -> Option<SharedTrack> {
        let track = self.shared_track(recording, duration_ms)?;
        (!track.title.trim().is_empty()).then_some(SharedTrack { uid: None, ..track })
    }

    // ------------------------------------------------------------------ после каждого сообщения ядра

    pub(super) fn room_tick(&mut self) {
        if let Some((code, host, until)) = self.room_wait.clone() {
            if self.account.access_token().is_some() {
                self.open_room(code, host);
            } else if Instant::now() >= until {
                self.room_wait = None;
                self.error(tr("Нет связи с сервером ZeroDB. Попробуйте ещё раз"));
            }
        }
        let Some(room) = &mut self.room else { return };
        if self.account.user_id().is_none() {
            return self.leave_room(Some(tr("Вы вышли из аккаунта, комната закрыта")));
        }
        if let Some(token) = self.account.access_token()
            && room.token != token
        {
            room.token = token.to_owned();
            room.link.set_token(room.token.clone());
        }
        match &room.side {
            Side::Host(_) => self.host_tick(),
            Side::Guest(g) => {
                let wait = if g.found { LOST_HOST } else { FIND_HOST };
                let here = g.host.as_ref().is_some_and(|h| room.members.iter().any(|d| d.id == *h));
                if room.online && !here && g.host_seen.elapsed() >= wait {
                    let why = if g.found { tr("Ведущий пропал, комната закрыта") } else { tr("Комната не найдена. Проверьте код") };
                    return self.leave_room(Some(why));
                }
                if g.state.is_none() {
                    return;
                }
                if g.saved.is_none() {
                    self.become_guest();
                }
                self.follow();
            }
        }
    }

    /// Рассказать гостям, что изменилось.
    fn host_tick(&mut self) {
        let Here { entry, status, position, preparing } = self.playing_here();
        let next: Vec<QueueEntryId> = {
            let order = self.queue.play_order();
            let from = entry.as_ref().and_then(|e| order.iter().position(|id| *id == e.entry_id)).map_or(0, |i| i + 1);
            let ahead: Vec<_> = order.into_iter().skip(from).take(NEXT).collect();
            // Конец очереди с повтором или повтор одного трека.
            if ahead.is_empty() || self.queue.repeat() == RepeatMode::One {
                self.queue.next_after_active(true).into_iter().collect()
            } else {
                ahead
            }
        };
        let (now, speed) = (Instant::now(), self.speed);
        let Some(Room { online, side: Side::Host(h), .. }) = &mut self.room else { return };
        h.held = false;
        if !*online {
            return;
        }
        let id = entry.as_ref().map(|e| e.entry_id);
        let due = h.asked
            || match &h.sent {
                None => true,
                Some(s) => {
                    let passed = now.saturating_duration_since(s.at);
                    let playing = s.status == SharedStatus::Playing;
                    let expected = s.position_ms + if playing { (passed.as_millis() as f64 * f64::from(s.speed)) as u64 } else { 0 };
                    (s.entry, s.status, s.speed) != (id, status, speed)
                        || expected.abs_diff(position) > SHARE_DRIFT_MS
                        || playing && passed >= SHARE_EVERY
                }
            };
        let next_changed = h.asked || h.next != next;
        if !due && !next_changed {
            return;
        }
        if h.sent.as_ref().is_some_and(|s| now.saturating_duration_since(s.at) < SHARE_GAP) {
            h.held = true;
            return;
        }
        h.asked = false;
        h.seq += 1;
        let seq = h.seq;
        h.sent = Some(Sent { entry: id, status, speed, position_ms: position, at: now });
        h.next = next.clone();
        let duration = if preparing { None } else { self.duration_ms };
        let track = entry.and_then(|e| self.room_track(e.recording_id, duration));
        let status = if track.is_none() { SharedStatus::Stopped } else { status };
        let info = next_changed.then(|| {
            let rows = next.iter().filter_map(|id| self.queue.get(*id)).filter_map(|e| self.room_track(e.recording_id, None));
            rows.collect::<Vec<_>>()
        });
        let Some(room) = &self.room else { return };
        room.link.send_state(&PlaybackState {
            seq,
            status,
            position_ms: position,
            speed: (f64::from(speed) * 100.0).round() / 100.0,
            volume: None,
            active_ms: None,
            track,
        });
        if let Some(next) = info {
            room.link.send_room(&RoomInfo { everyone: room.everyone, next, closed: false });
        }
    }

    // ------------------------------------------------------------------ гость идёт за ведущим

    /// Откуда начать вхождение, чтобы попасть в ритм ведущего.
    pub(super) fn room_position(&self, entry: QueueEntryId) -> Option<u64> {
        let g = self.room_guest()?;
        let (state, at) = g.state.as_ref()?;
        let (_, track) = g.entries.iter().find(|(id, _)| *id == entry)?;
        if !same_track(track, state.track.as_ref()?) {
            return None;
        }
        Some(position_at(state, *at, Instant::now())).filter(|p| *p > 300)
    }

    /// Копия трека ведущего не нашлась и в сети: прежний не играем, чтобы не слушать разное.
    pub(super) fn room_copy_missing(&mut self, entry: QueueEntryId) {
        let playing_now = self.room_guest().is_some_and(|g| {
            let track = g.state.as_ref().and_then(|(s, _)| s.track.as_ref());
            g.entries.iter().any(|(id, t)| *id == entry && track.is_some_and(|x| same_track(t, x)))
        });
        if playing_now {
            self.handle_ui(UiCommand::Stop);
            self.error(not_here());
        }
    }

    fn set_room_speed(&mut self, speed: f32) {
        if (self.speed - speed).abs() > 0.005 {
            self.position_ms = self.current_position();
            self.position_at_ms = self.now_ms();
            self.speed = speed;
            self.player.set_speed(speed);
            self.playback_changed();
        }
    }

    /// Поставить треки в конец очереди гостя.
    fn room_append(&mut self, tracks: Vec<SharedTrack>) {
        let mut missing = Vec::new();
        for track in tracks {
            let recording = match self.own_recording(&track) {
                Ok(recording) => recording,
                Err(e) => {
                    log::warn!("комната: трек не записан: {e}");
                    continue;
                }
            };
            let copy = self.playable_copy(recording);
            let entry = self.queue.append(recording, copy);
            if copy.is_none() {
                missing.push((entry, recording));
            }
            if let Some(g) = self.guest_mut() {
                g.entries.push((entry, track));
            }
        }
        self.find_copies(missing);
    }

    /// Очередь гостя: трек ведущего и следующие за ним, ничего больше.
    fn room_tidy(&mut self, target: QueueEntryId) {
        let Some(g) = self.guest_mut() else { return };
        let at = g.entries.iter().position(|(id, _)| *id == target).unwrap_or(0);
        let tail = g.entries.get(at + 1..).unwrap_or_default();
        let same = tail.len() == g.next.len() && tail.iter().zip(&g.next).all(|((_, a), b)| same_track(a, b));
        if same && at == 0 {
            return;
        }
        let next = if same { Vec::new() } else { g.next.clone() };
        let old = std::mem::take(&mut g.entries);
        g.entries = old.into_iter().enumerate().filter(|(i, _)| *i == at || same && *i > at).map(|(_, e)| e).collect();
        let keep: Vec<_> = g.entries.iter().map(|(id, _)| *id).collect();
        let drop: Vec<_> = self.queue.entries().iter().map(|e| e.entry_id).filter(|id| !keep.contains(id)).collect();
        for id in drop {
            self.queue.remove(id);
        }
        self.room_append(next);
        self.queue_reset();
    }

    fn follow(&mut self) {
        let now = Instant::now();
        let Some(g) = self.room_guest() else { return };
        let Some((state, at)) = g.state.clone() else { return };
        let held = g.held;
        let playing_or_preparing = matches!(self.status, PlaybackStatus::Playing | PlaybackStatus::PreparingPending);
        let Some(track) = state.track.clone().filter(|_| state.status != SharedStatus::Stopped) else {
            if playing_or_preparing {
                self.handle_ui(UiCommand::Stop);
            }
            return;
        };
        self.set_room_speed(if state.speed.is_finite() { (state.speed as f32).clamp(0.5, 2.0) } else { 1.0 });
        let current = self.pending.map(|p| p.entry_id).or(self.resolving.map(|r| r.entry_id)).or(self.queue.active_id());
        let position = position_at(&state, at, now);
        let target = match self.room_guest().and_then(|g| find_entry(&g.entries, current, &track)) {
            Some(id) => id,
            None => {
                self.room_append(vec![track.clone()]);
                self.queue_reset();
                match self.room_guest().and_then(|g| g.entries.last()) {
                    Some((id, t)) if same_track(t, &track) => *id,
                    _ => return,
                }
            }
        };
        if self.room_guest().is_some_and(|g| slightly_ahead(&g.entries, current, target, position, track.duration_ms)) {
            return;
        }
        // Ведущий уходил на другой трек: вернулся к прежнему — его снова можно включить.
        let Some(g) = self.guest_mut() else { return };
        g.started = g.started.filter(|id| *id == target);
        let started = g.started;
        if current == Some(target) {
            self.room_tidy(target);
        }
        let Some(entry) = self.queue.get(target).cloned() else { return };
        if entry.candidate_id.is_none() {
            // Копию ещё ищем: чужое время под прежний трек не подгоняем.
            return;
        }
        if current != Some(target) {
            match state.status {
                SharedStatus::Playing if !held && started != Some(target) => self.room_start(target),
                SharedStatus::Paused => {
                    // Ведущий выбрал трек, но музыка стоит: показать его, не включая.
                    self.handle_ui(UiCommand::Stop);
                    self.queue.set_active(Some(target));
                    self.duration_ms = track.duration_ms;
                    self.position_ms = position;
                    self.position_at_ms = self.now_ms();
                    self.on_track_started(entry.recording_id);
                    self.queue_reset();
                    self.playback_changed();
                    self.prefetch_remote(&entry);
                }
                // Ведущий ещё загружает: начинаем качать и мы.
                SharedStatus::Loading => self.prefetch_remote(&entry),
                _ => {}
            }
            return;
        }
        match (state.status, self.status) {
            (SharedStatus::Playing, PlaybackStatus::Playing) => {
                if let Some(g) = self.guest_mut() {
                    g.paused_by_host = false;
                }
                self.room_align(position, track.duration_ms, now);
            }
            (SharedStatus::Playing, PlaybackStatus::Paused) if !held => {
                let by_host = self.room_guest().is_some_and(|g| g.paused_by_host);
                if by_host {
                    self.handle_ui(UiCommand::Resume);
                } else if let Some(g) = self.guest_mut() {
                    // Остановились сами (таймер сна, отключили наушники): без «Играть» не продолжаем.
                    g.held = true;
                }
            }
            (SharedStatus::Playing, PlaybackStatus::PreparingPending) if self.pending_paused && !held => self.handle_ui(UiCommand::Resume),
            (SharedStatus::Playing, PlaybackStatus::Stopped | PlaybackStatus::Error) if !held && started != Some(target) => {
                self.room_start(target);
            }
            (SharedStatus::Paused, PlaybackStatus::Playing) => {
                if let Some(g) = self.guest_mut() {
                    g.paused_by_host = true;
                }
                self.handle_ui(UiCommand::Pause);
            }
            (SharedStatus::Paused, PlaybackStatus::PreparingPending) if !self.pending_paused => {
                if let Some(g) = self.guest_mut() {
                    g.paused_by_host = true;
                }
                self.handle_ui(UiCommand::Pause);
            }
            (SharedStatus::Paused, PlaybackStatus::Paused | PlaybackStatus::Stopped) => {
                self.room_align(position, track.duration_ms, now);
            }
            _ => {}
        }
    }

    fn room_start(&mut self, target: QueueEntryId) {
        if let Some(g) = self.guest_mut() {
            g.started = Some(target);
            g.paused_by_host = false;
        }
        self.play_entry(target);
    }

    /// Разошлись с ведущим — перемотать.
    fn room_align(&mut self, position: u64, duration_ms: Option<u64>, now: Instant) {
        let near_end = duration_ms.is_some_and(|d| position.saturating_add(TAIL_MS) >= d);
        if near_end || self.current_position().abs_diff(position) <= FOLLOW_DRIFT_MS || !self.live_seek_allowed(position) {
            return;
        }
        let Some(g) = self.guest_mut() else { return };
        if g.seek_at.is_some_and(|t| now.saturating_duration_since(t) < SEEK_GAP) {
            return;
        }
        g.seek_at = Some(now);
        self.handle_ui(UiCommand::Seek { position_ms: position });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(title: &str) -> SharedTrack {
        SharedTrack { title: title.into(), artist: "И".into(), duration_ms: Some(100_000), ..Default::default() }
    }

    fn entries(titles: &[&str]) -> Vec<(QueueEntryId, SharedTrack)> {
        titles.iter().enumerate().map(|(i, t)| (QueueEntryId(i as u64 + 1), track(t))).collect()
    }

    #[test]
    fn position_runs_only_while_playing_and_stops_at_the_end() {
        let at = Instant::now();
        let mut s = PlaybackState {
            seq: 1,
            status: SharedStatus::Playing,
            position_ms: 10_000,
            speed: 2.0,
            volume: None,
            active_ms: None,
            track: Some(track("а")),
        };
        assert_eq!(position_at(&s, at, at + Duration::from_secs(5)), 20_000);
        assert_eq!(position_at(&s, at, at + Duration::from_secs(500)), 100_000);
        s.status = SharedStatus::Paused;
        assert_eq!(position_at(&s, at, at + Duration::from_secs(5)), 10_000);
    }

    #[test]
    fn repeated_track_is_looked_for_here_then_ahead() {
        let e = entries(&["а", "б", "а"]);
        assert_eq!(find_entry(&e, Some(QueueEntryId(1)), &track("а")), Some(QueueEntryId(1)));
        assert_eq!(find_entry(&e, Some(QueueEntryId(2)), &track("а")), Some(QueueEntryId(3)));
        assert_eq!(find_entry(&e, Some(QueueEntryId(3)), &track("б")), Some(QueueEntryId(2)));
        assert_eq!(find_entry(&e, None, &track("в")), None);
    }

    #[test]
    fn guest_that_finished_first_waits_for_the_host() {
        let e = entries(&["а", "б", "в"]);
        let ahead = |current: u64, target: u64, ms: u64| slightly_ahead(&e, Some(QueueEntryId(current)), QueueEntryId(target), ms, Some(100_000));
        assert!(ahead(2, 1, 98_000));
        assert!(!ahead(2, 1, 50_000), "ведущий вернулся назад");
        assert!(!ahead(1, 1, 98_000));
        assert!(!ahead(3, 1, 98_000), "через трек — не случайность");
    }

    #[test]
    fn email_never_leaves_as_a_name() {
        assert_eq!(public_name("  Лена "), "Лена");
        assert!(!public_name("lena@mail.ru").contains("mail"));
        assert!(!public_name("").is_empty());
    }
}
