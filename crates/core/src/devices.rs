//! Устройства аккаунта в сети (ADR 0004): когда держать соединение с каналом и кто в нём сейчас.
//! Само соединение — `cloud::realtime`; поток канала присылает события ядру через [`DevicesMsg`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cloud::{Config, Device, DeviceLink, LinkEvent, PlaybackState, RemoteAction, RemoteCommand, SharedQueue, SharedStatus, SharedTrack};
use core_model::{
    DeviceAction, DevicePlatform, DevicePlayStatus, DevicePlaying, DeviceRow, DevicesLink, DevicesStatus, QueueEntryId,
};

/// `state` не чаще этого; последнее изменение не теряется, а ждёт.
const SHARE_GAP: Duration = Duration::from_millis(300);
/// Сверка позиции, пока играет.
const SHARE_EVERY: Duration = Duration::from_secs(25);
/// Насколько позиция может разойтись с той, что считает получатель.
const SHARE_DRIFT_MS: u64 = 500;
/// Сколько ждать появления в списке устройства, которое уже рассказало о себе.
const EARLY_STATE: Duration = Duration::from_secs(30);
/// Начала воспроизведения ближе этого считаются одновременными.
const SAME_START_MS: u64 = 500;
/// Сколько ждать `state` в ответ на команду.
const REPLY_WAIT: Duration = Duration::from_secs(3);
/// Команды громкости — не чаще этого, последняя не теряется.
const VOLUME_GAP: Duration = Duration::from_millis(200);
/// Ответ на команду, которая ничего не изменила: плееру нужно время, чтобы состояние успело смениться.
const ACK_DELAY: Duration = Duration::from_millis(400);
/// Сколько `id` выполненных команд помнить.
const SEEN_COMMANDS: usize = 32;
/// Длина названия и исполнителя чужого трека на экране.
const TEXT_MAX: usize = 200;

/// Событие канала; `generation` отсекает события прежнего соединения (выход, другой аккаунт).
pub struct DevicesMsg {
    generation: u64,
    event: LinkEvent,
}

/// Что играет здесь — без описания трека: по нему решаем, пора ли слать `state`.
#[derive(Clone, Debug, PartialEq)]
pub struct Share {
    pub entry: Option<QueueEntryId>,
    pub status: SharedStatus,
    pub speed: f32,
    pub volume: f32,
    /// Начало воспроизведения здесь ([`DevicesRuntime::note_local`]).
    pub started: Option<i64>,
}

/// Претендент на «музыка сейчас здесь».
#[derive(Clone, Copy, Debug)]
struct Player<'a> {
    id: &'a str,
    running: bool,
    /// Начало воспроизведения, мс по своим часам.
    started: i64,
}

/// Играющие важнее стоящих, затем — начавший позже всех; среди начавших почти одновременно с ним — у кого `id` больше.
/// Сравнение с самым поздним, а не попарно: иначе у трёх устройств итог зависел бы от порядка.
fn pick_active<'a>(players: &[Player<'a>]) -> Option<&'a str> {
    let running = players.iter().any(|p| p.running);
    let rivals = players.iter().filter(|p| p.running == running);
    let latest = rivals.clone().map(|p| p.started).max()?;
    rivals.filter(|p| latest.abs_diff(p.started) < SAME_START_MS).map(|p| p.id).max_by_key(|id| id.as_bytes())
}

fn is_running(status: SharedStatus) -> bool {
    matches!(status, SharedStatus::Playing | SharedStatus::Loading)
}

/// Отправленное в последний раз.
struct Sent {
    share: Share,
    position_ms: u64,
    at: Instant,
}

/// Команда ждёт ответа: что показывали до неё и до каких пор ждём.
struct Waiting {
    before: (PlaybackState, Instant),
    until: Instant,
}

/// Что сделать ядру после события.
#[derive(Debug, Default, PartialEq)]
pub struct AfterEvent {
    /// Список или состояние связи изменились: показать.
    pub changed: bool,
    /// Токен не принят: продлить сессию.
    pub refresh_token: bool,
    /// В облаке может быть новое: запустить синхронизацию.
    pub sync: bool,
    /// Команда пульта этому устройству.
    pub command: Option<RemoteAction>,
    /// Устройство просит нашу очередь: кто и `id` вопроса.
    pub queue_ask: Option<(String, String)>,
    /// Пришла очередь: от кого и что в ней.
    pub queue: Option<(String, SharedQueue)>,
}

pub struct DevicesRuntime {
    config: Config,
    me: Device,
    notify: Arc<dyn Fn(DevicesMsg) + Send + Sync>,
    link: Option<DeviceLink>,
    generation: u64,
    /// Чей канал открыт.
    user: String,
    /// Токен, который уже знает поток канала.
    token: String,
    status: DevicesStatus,
    /// Последнее чужое `state` по `id` устройства и когда оно пришло.
    playing: HashMap<String, (PlaybackState, Instant)>,
    /// Номер последнего своего `state`.
    seq: i64,
    sent: Option<Sent>,
    /// Другое устройство спросило, что играет: ответить, даже если ничего не изменилось.
    asked: bool,
    /// Выполнена команда пульта: ответить `state` в этот момент, если состояние не сменилось раньше.
    ack_at: Option<Instant>,
    /// Изменение ждёт `SHARE_GAP`: ядру проснуться скоро, а не через секунду.
    held: bool,
    waiting: HashMap<String, Waiting>,
    /// Не ответили на команду; до следующего `state`.
    silent: HashSet<String>,
    /// Когда ушла последняя команда громкости и та, что ждёт своей очереди.
    volume_sent: Option<Instant>,
    volume_next: Option<(String, f32)>,
    seen: VecDeque<String>,
    /// Точка отсчёта для [`Self::clock`].
    epoch: Instant,
    /// Здесь есть трек; он играет или готовится; когда это началось.
    local_track: bool,
    local_running: bool,
    local_started: Option<i64>,
}

/// Имя компьютера для списка устройств.
fn computer_name() -> String {
    let name = std::env::var("COMPUTERNAME").unwrap_or_default();
    let name: String = name.trim().chars().take(cloud::realtime::NAME_MAX).collect();
    if name.is_empty() { "Windows".to_owned() } else { name }
}

impl DevicesRuntime {
    pub fn new(config: Config, device_id: String, notify: Arc<dyn Fn(DevicesMsg) + Send + Sync>) -> Self {
        let me = Device {
            id: device_id,
            name: computer_name(),
            platform: "windows".into(),
            app: env!("CARGO_PKG_VERSION").into(),
            host: false,
        };
        Self {
            config,
            me,
            notify,
            link: None,
            generation: 0,
            user: String::new(),
            token: String::new(),
            status: DevicesStatus::default(),
            playing: HashMap::new(),
            // С текущего времени: номер больше, чем в прошлом запуске.
            seq: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .and_then(|d| i64::try_from(d.as_millis()).ok())
                .unwrap_or(0),
            sent: None,
            asked: false,
            ack_at: None,
            held: false,
            waiting: HashMap::new(),
            silent: HashSet::new(),
            volume_sent: None,
            volume_next: None,
            seen: VecDeque::new(),
            epoch: Instant::now(),
            local_track: false,
            local_running: false,
            local_started: None,
        }
    }

    fn clock(&self, at: Instant) -> i64 {
        i64::try_from(at.saturating_duration_since(self.epoch).as_millis()).unwrap_or(i64::MAX)
    }

    /// Что происходит здесь. Переход из «не играет» в «играет» — начало воспроизведения; возвращает его.
    pub fn note_local(&mut self, track: bool, running: bool, now: Instant) -> Option<i64> {
        if running && !self.local_running {
            self.local_started = Some(self.clock(now));
        }
        self.local_running = running;
        self.local_track = track;
        self.local_started
    }

    /// Устройство, на котором музыка аккаунта; `None` — нигде.
    pub fn active(&self) -> Option<&str> {
        let here = self.local_started.filter(|_| self.local_track).map(|started| Player {
            id: &self.me.id,
            running: self.local_running,
            started,
        });
        let others = self.status.devices.iter().filter(|d| !d.this).filter_map(|d| {
            let (state, at) = self.playing.get(&d.id)?;
            state.track.as_ref()?;
            let started = self.clock(*at).saturating_sub(state.active_ms?);
            (state.status != SharedStatus::Stopped).then_some(Player { id: &d.id, running: is_running(state.status), started })
        });
        pick_active(&here.into_iter().chain(others).collect::<Vec<_>>())
    }

    /// Музыка аккаунта на другом устройстве.
    pub fn active_other(&self) -> Option<&str> {
        self.active().filter(|id| *id != self.me.id)
    }

    pub fn me(&self) -> &str {
        &self.me.id
    }

    /// Имя устройства из списка.
    pub fn name_of(&self, id: &str) -> String {
        self.status.devices.iter().find(|d| d.id == id).map(|d| d.name.clone()).unwrap_or_default()
    }

    pub fn ask_queue(&self, to: &str, id: &str) {
        if let Some(link) = &self.link {
            link.ask_queue(to, id);
        }
    }

    pub fn send_queue(&self, queue: &SharedQueue) {
        if let Some(link) = &self.link {
            link.send_queue(queue);
        }
    }

    /// Попросить устройство забрать музыку себе.
    pub fn send_take(&self, to: &str) {
        self.send_command(to, RemoteAction::Take);
    }

    /// Где сейчас трек на устройстве.
    pub fn position_on(&self, id: &str, now: Instant) -> Option<u64> {
        let (state, at) = self.playing.get(id)?;
        Some(shown(state, *at)?.position_at(now))
    }

    /// Описание трека на устройстве из его последнего `state`.
    pub fn track_on(&self, id: &str) -> Option<&SharedTrack> {
        self.playing.get(id)?.0.track.as_ref()
    }

    /// Здесь играет, но музыка аккаунта уже играет на другом устройстве: пора замолчать.
    pub fn must_yield(&self) -> bool {
        self.local_running
            && self.active_other().and_then(|id| self.playing.get(id)).is_some_and(|(s, _)| is_running(s.status))
    }

    /// Команда пульта. Новое состояние показываем сразу; `true` — экран изменился.
    pub fn command(&mut self, id: &str, action: DeviceAction, now: Instant) -> bool {
        let Some((state, at)) = self.playing.get(id) else { return false };
        let Some(shown_now) = shown(state, *at) else { return false };
        let before = (state.clone(), *at);
        let passed = i64::try_from(now.saturating_duration_since(*at).as_millis()).unwrap_or(i64::MAX);
        let mut next = PlaybackState {
            position_ms: shown_now.position_at(now),
            // Начало воспроизведения прежнее, хотя отсчёт теперь от `now`.
            active_ms: state.active_ms.map(|ms| ms.saturating_add(passed)),
            ..state.clone()
        };
        match action {
            DeviceAction::Play => next.status = SharedStatus::Playing,
            DeviceAction::Pause => next.status = SharedStatus::Paused,
            DeviceAction::Seek { position_ms } => next.position_ms = shown_now.duration_ms.map_or(position_ms, |d| position_ms.min(d)),
            DeviceAction::SetVolume { volume } => next.volume = Some(f64::from(volume.clamp(0.0, 1.0))),
            // Какой трек будет следующим, знает только само устройство.
            DeviceAction::Next | DeviceAction::Previous => {}
        }
        self.playing.insert(id.to_owned(), (next, now));
        self.waiting.entry(id.to_owned()).or_insert(Waiting { before, until: now + REPLY_WAIT });
        match action {
            DeviceAction::SetVolume { volume } => {
                self.volume_next = Some((id.to_owned(), volume.clamp(0.0, 1.0)));
                self.flush_volume(now);
            }
            DeviceAction::Play => self.send_command(id, RemoteAction::Play),
            DeviceAction::Pause => self.send_command(id, RemoteAction::Pause),
            DeviceAction::Next => self.send_command(id, RemoteAction::Next),
            DeviceAction::Previous => self.send_command(id, RemoteAction::Previous),
            DeviceAction::Seek { position_ms } => {
                self.send_command(id, RemoteAction::Seek { position_ms: i64::try_from(position_ms).unwrap_or(i64::MAX) });
            }
        }
        self.set(self.status.clone())
    }

    fn send_command(&self, to: &str, action: RemoteAction) {
        if let Some(link) = &self.link {
            link.send_command(&RemoteCommand { to: to.to_owned(), id: crate::account::random_id(), action });
        }
    }

    fn flush_volume(&mut self, now: Instant) {
        if self.volume_sent.is_some_and(|t| now.saturating_duration_since(t) < VOLUME_GAP) {
            return;
        }
        if let Some((to, volume)) = self.volume_next.take() {
            self.volume_sent = Some(now);
            self.send_command(&to, RemoteAction::Volume { volume: (f64::from(volume) * 100.0).round() / 100.0 });
        }
    }

    /// Отложенная громкость и команды без ответа. `true` — экран изменился.
    pub fn commands_tick(&mut self, now: Instant) -> bool {
        self.flush_volume(now);
        let late: Vec<String> = self.waiting.iter().filter(|(_, w)| now >= w.until).map(|(id, _)| id.clone()).collect();
        if late.is_empty() {
            return false;
        }
        for id in late {
            if let Some(w) = self.waiting.remove(&id) {
                self.playing.insert(id.clone(), w.before);
                self.silent.insert(id);
            }
        }
        self.set(self.status.clone())
    }

    /// Что-то ждёт долей секунды: ядру не спать целую.
    pub fn in_hurry(&self) -> bool {
        self.held || self.volume_next.is_some() || self.ack_at.is_some()
    }

    /// Команда этому устройству ещё не выполнялась.
    fn is_new_command(&mut self, id: &str) -> bool {
        if self.seen.iter().any(|s| s == id) {
            return false;
        }
        if self.seen.len() >= SEEN_COMMANDS {
            self.seen.pop_front();
        }
        self.seen.push_back(id.to_owned());
        true
    }

    /// Пора ли рассказать остальным, что играет здесь.
    pub fn share_due(&mut self, share: &Share, position_ms: u64, now: Instant) -> bool {
        self.held = false;
        if self.ack_at.is_some_and(|t| now >= t) {
            self.ack_at = None;
            self.asked = true;
        }
        let others = self.status.devices.iter().any(|d| !d.this);
        if !self.is_live() || !(others || self.asked) {
            // Некому: следующему устройству расскажем заново.
            self.sent = None;
            return false;
        }
        let Some(sent) = &self.sent else {
            // О тишине, которой никто не видел, не сообщаем.
            self.asked &= share.entry.is_some();
            return share.entry.is_some();
        };
        let passed = now.saturating_duration_since(sent.at);
        let playing = share.status == SharedStatus::Playing;
        let expected = sent.position_ms
            + if playing { (passed.as_millis() as f64 * f64::from(sent.share.speed)) as u64 } else { 0 };
        let due = self.asked && share.entry.is_some()
            || *share != sent.share
            || expected.abs_diff(position_ms) > SHARE_DRIFT_MS
            || playing && passed >= SHARE_EVERY;
        self.held = due && passed < SHARE_GAP;
        due && !self.held
    }

    /// Отправить `state`. `track` — описание трека `share.entry`.
    pub fn share(&mut self, share: Share, position_ms: u64, track: Option<SharedTrack>, now: Instant) {
        self.seq += 1;
        let round = |v: f32| (f64::from(v) * 100.0).round() / 100.0;
        if let Some(link) = &self.link {
            link.send_state(&PlaybackState {
                seq: self.seq,
                status: share.status,
                position_ms,
                speed: round(share.speed),
                volume: Some(round(share.volume)),
                active_ms: share.started.map(|s| self.clock(now).saturating_sub(s).max(0)),
                track,
            });
        }
        self.asked = false;
        self.ack_at = None;
        self.sent = Some(Sent { share, position_ms, at: now });
    }

    pub fn status(&self) -> &DevicesStatus {
        &self.status
    }

    /// Привести соединение в соответствие со входом: открыть, передать новый токен или закрыть.
    /// `token` пуст, пока сессия не продлена: открытое соединение это не трогает. `true` — состояние изменилось.
    pub fn tick(&mut self, token: Option<&str>, user: Option<&str>) -> bool {
        let Some(user) = user else { return self.stop() };
        let mut changed = false;
        if self.link.is_some() && self.user != user {
            changed = self.stop();
        }
        let Some(token) = token else { return changed };
        if let Some(link) = &self.link {
            if self.token != token {
                self.token = token.to_owned();
                link.set_token(self.token.clone());
            }
            return changed;
        }
        self.generation += 1;
        let generation = self.generation;
        let notify = Arc::clone(&self.notify);
        match DeviceLink::start(self.config.clone(), user.to_owned(), token.to_owned(), self.me.clone(), move |event| {
            notify(DevicesMsg { generation, event });
        }) {
            Ok(link) => {
                self.link = Some(link);
                self.user = user.to_owned();
                self.token = token.to_owned();
                self.set(DevicesStatus { link: DevicesLink::Connecting, devices: Vec::new(), active: None, moving: None })
            }
            Err(e) => {
                log::warn!("устройства: канал не запущен: {e}");
                changed
            }
        }
    }

    /// Отправка этого устройства изменила данные в облаке: сообщить остальным.
    pub fn announce_change(&self) {
        if let Some(link) = &self.link {
            link.announce_change();
        }
    }

    /// Канал открыт: о чужих изменениях узнаём сразу.
    pub fn is_live(&self) -> bool {
        self.status.link == DevicesLink::Online
    }

    /// Закрыть соединение (выход из аккаунта).
    pub fn stop(&mut self) -> bool {
        self.link = None;
        self.generation += 1;
        self.user.clear();
        self.token.clear();
        self.set(DevicesStatus::default())
    }

    pub fn on_msg(&mut self, msg: DevicesMsg) -> AfterEvent {
        if msg.generation != self.generation {
            return AfterEvent::default();
        }
        let mut after = AfterEvent::default();
        let next = match msg.event {
            LinkEvent::QueueAsk { from, id } => {
                after.queue_ask = Some((from, id));
                return after;
            }
            LinkEvent::Queue { from, queue } => {
                after.queue = Some((from, queue));
                return after;
            }
            // Сообщения комнат (ADR 0006): в канале устройств их не бывает.
            LinkEvent::Room { .. } | LinkEvent::Suggest(_) => return after,
            LinkEvent::Ask => {
                self.asked = true;
                return after;
            }
            LinkEvent::Command(c) => {
                if self.is_new_command(&c.id) {
                    after.command = Some(c.action);
                    self.ack_at = Some(Instant::now() + ACK_DELAY);
                }
                return after;
            }
            LinkEvent::Playback { from, state } => {
                if from == self.me.id || self.playing.get(&from).is_some_and(|(old, _)| state.seq <= old.seq) {
                    return after;
                }
                self.waiting.remove(&from);
                self.silent.remove(&from);
                self.playing.insert(from, (state, Instant::now()));
                self.status.clone()
            }
            LinkEvent::Changed => {
                after.sync = true;
                return after;
            }
            LinkEvent::Online => {
                self.register();
                if let Some(link) = &self.link {
                    link.ask_state();
                }
                self.sent = None;
                // Сигналы, пока нас не было в канале, пропущены.
                after.sync = true;
                DevicesStatus { link: DevicesLink::Online, devices: self.status.devices.clone(), active: None, moving: None }
            }
            LinkEvent::Devices(list) => DevicesStatus { link: DevicesLink::Online, devices: self.rows(&list), active: None, moving: None },
            LinkEvent::Offline => DevicesStatus { link: DevicesLink::Connecting, ..Default::default() },
            LinkEvent::Denied => DevicesStatus { link: DevicesLink::NotSetUp, ..Default::default() },
            LinkEvent::TokenRejected => {
                after.refresh_token = true;
                // Тот же токен больше не годится: следующий придёт через `tick`.
                self.token.clear();
                DevicesStatus { link: DevicesLink::Connecting, ..Default::default() }
            }
        };
        after.changed = self.set(next);
        after
    }

    fn set(&mut self, mut next: DevicesStatus) -> bool {
        // Ушедшее устройство забываем: вернётся — расскажет о себе заново.
        // `state` может обогнать появление устройства в списке: такое ждёт его ещё немного.
        let before = &self.status.devices;
        self.playing.retain(|id, (_, at)| {
            next.devices.iter().any(|d| d.id == *id)
                || !before.iter().any(|d| d.id == *id) && at.elapsed() < EARLY_STATE
        });
        self.waiting.retain(|id, _| self.playing.contains_key(id));
        self.silent.retain(|id| self.playing.contains_key(id));
        for row in &mut next.devices {
            row.playing = if row.this { None } else { self.playing.get(&row.id).and_then(|(s, at)| shown(s, *at)) };
            if let Some(p) = &mut row.playing {
                p.silent = self.silent.contains(&row.id);
            }
        }
        let changed = self.status != next;
        self.status = next;
        changed
    }

    /// Строки списка: это устройство первым, остальные по имени.
    fn rows(&self, list: &[Device]) -> Vec<DeviceRow> {
        let mut rows: Vec<DeviceRow> = list
            .iter()
            .map(|d| DeviceRow {
                id: d.id.clone(),
                name: d.name.clone(),
                platform: match d.platform.as_str() {
                    "windows" => DevicePlatform::Windows,
                    "android" => DevicePlatform::Android,
                    _ => DevicePlatform::Other,
                },
                this: d.id == self.me.id,
                active: false,
                playing: None,
            })
            .collect();
        rows.sort_by_cached_key(|r| (!r.this, r.name.to_lowercase(), r.id.clone()));
        rows
    }

    /// Запись в таблице `devices`: имя, платформа, «был в сети».
    fn register(&self) {
        let (config, token, me) = (self.config.clone(), self.token.clone(), self.me.clone());
        let spawned = std::thread::Builder::new().name("device-register".into()).spawn(move || {
            if let Err(e) = cloud::register_device(&config, &token, &me) {
                log::info!("устройства: запись не обновлена: {e:?}");
            }
        });
        if let Err(e) = spawned {
            log::warn!("устройства: запись не обновлена: {e}");
        }
    }
}

/// Чужое состояние для экрана; ничего не играет — `None`.
fn shown(state: &PlaybackState, at: Instant) -> Option<DevicePlaying> {
    let track = state.track.as_ref()?;
    let text = |s: &str| s.trim().chars().take(TEXT_MAX).collect::<String>();
    Some(DevicePlaying {
        title: text(&track.title),
        artist: text(&track.artist),
        status: match state.status {
            SharedStatus::Playing => DevicePlayStatus::Playing,
            SharedStatus::Paused => DevicePlayStatus::Paused,
            SharedStatus::Loading => DevicePlayStatus::Loading,
            SharedStatus::Stopped => return None,
        },
        position_ms: state.position_ms,
        duration_ms: track.duration_ms.filter(|d| *d > 0),
        volume: state.volume.filter(|v| v.is_finite()).map(|v| v.clamp(0.0, 1.0) as f32),
        silent: false,
        speed: if state.speed.is_finite() { state.speed.clamp(0.1, 10.0) } else { 1.0 },
        at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Сервера по адресу нет: соединение не откроется, события подаём сами.
    fn runtime() -> DevicesRuntime {
        DevicesRuntime::new(Config::new("http://127.0.0.1:1", "k"), "me".into(), Arc::new(|_| {}))
    }

    fn device(id: &str, name: &str, platform: &str) -> Device {
        Device { id: id.into(), name: name.into(), platform: platform.into(), app: String::new(), host: false }
    }

    fn event(r: &DevicesRuntime, event: LinkEvent) -> DevicesMsg {
        DevicesMsg { generation: r.generation, event }
    }

    #[test]
    fn connects_only_when_signed_in_with_token() {
        let mut r = runtime();
        assert!(!r.tick(None, None));
        assert!(!r.tick(None, Some("u")), "сессия ещё не продлена");
        assert_eq!(r.status().link, DevicesLink::SignedOut);
        assert!(r.tick(Some("t"), Some("u")));
        assert_eq!(r.status().link, DevicesLink::Connecting);
        assert!(!r.tick(None, Some("u")), "токен продлевается — соединение остаётся");
        assert!(r.link.is_some());
        assert!(r.tick(None, None), "выход закрывает канал");
        assert!(r.link.is_none());
        assert_eq!(*r.status(), DevicesStatus::default());
    }

    #[test]
    fn list_puts_this_device_first_and_empties_when_offline() {
        let mut r = runtime();
        r.tick(Some("t"), Some("u"));
        let list = vec![device("a", "Планшет", "ios"), device("b", "pixel", "android"), device("me", "ЯПК", "windows")];
        let msg = event(&r, LinkEvent::Devices(list.clone()));
        assert!(r.on_msg(msg).changed);
        let got: Vec<_> = r.status().devices.iter().map(|d| (d.name.as_str(), d.platform, d.this)).collect();
        assert_eq!(
            got,
            [
                ("ЯПК", DevicePlatform::Windows, true),
                ("pixel", DevicePlatform::Android, false),
                ("Планшет", DevicePlatform::Other, false)
            ]
        );
        let again = event(&r, LinkEvent::Devices(list));
        assert!(!r.on_msg(again).changed, "тот же список не перерисовывается");
        let off = event(&r, LinkEvent::Offline);
        assert!(r.on_msg(off).changed);
        assert!(r.status().devices.is_empty());
    }

    fn online_with_phone() -> DevicesRuntime {
        let mut r = runtime();
        r.tick(Some("t"), Some("u"));
        let list = event(&r, LinkEvent::Devices(vec![device("me", "ПК", "windows"), device("phone", "Pixel", "android")]));
        r.on_msg(list);
        r
    }

    fn playing_state(seq: i64, status: SharedStatus, position_ms: u64) -> PlaybackState {
        let track = SharedTrack { title: "Песня".into(), artist: "Автор".into(), duration_ms: Some(10_000), ..Default::default() };
        PlaybackState { seq, status, position_ms, speed: 2.0, volume: None, active_ms: Some(1_000), track: Some(track) }
    }

    #[test]
    fn foreign_playback_is_shown_ordered_and_forgotten() {
        let mut r = online_with_phone();
        let send = |r: &mut DevicesRuntime, from: &str, state| {
            let msg = event(r, LinkEvent::Playback { from: from.into(), state });
            r.on_msg(msg).changed
        };
        assert!(send(&mut r, "phone", playing_state(5, SharedStatus::Playing, 4_000)));
        assert!(!send(&mut r, "phone", playing_state(5, SharedStatus::Paused, 0)), "повтор");
        assert!(!send(&mut r, "phone", playing_state(4, SharedStatus::Paused, 0)), "старое");
        assert!(!send(&mut r, "чужой", playing_state(9, SharedStatus::Playing, 0)), "ещё не в списке — не видно");
        assert!(!send(&mut r, "me", playing_state(9, SharedStatus::Playing, 0)));
        let p = r.status().devices[1].playing.clone().unwrap();
        assert_eq!((p.title.as_str(), p.position_at(p.at)), ("Песня", 4_000));
        assert_eq!(p.position_at(p.at + Duration::from_secs(1)), 6_000, "скорость 2×");
        assert_eq!(p.position_at(p.at + Duration::from_secs(60)), 10_000, "не дальше конца");
        assert!(send(&mut r, "phone", playing_state(6, SharedStatus::Paused, 5_000)));
        let p = r.status().devices[1].playing.clone().unwrap();
        assert_eq!(p.position_at(p.at + Duration::from_secs(9)), 5_000, "пауза стоит");
        let gone = event(&r, LinkEvent::Devices(vec![device("me", "ПК", "windows")]));
        r.on_msg(gone);
        let back = event(&r, LinkEvent::Devices(vec![device("me", "ПК", "windows"), device("phone", "Pixel", "android")]));
        r.on_msg(back);
        assert!(r.status().devices[1].playing.is_none());
        assert!(send(&mut r, "phone", playing_state(1, SharedStatus::Playing, 0)), "номера начались заново");
        let late = event(&r, LinkEvent::Devices(vec![device("me", "ПК", "windows"), device("чужой", "Планшет", "android")]));
        r.on_msg(late);
        assert!(r.status().devices[1].playing.is_some(), "рассказал раньше, чем появился в списке");
    }

    #[test]
    fn remote_shows_result_at_once_and_returns_when_silent() {
        let mut r = online_with_phone();
        let msg = event(&r, LinkEvent::Playback { from: "phone".into(), state: playing_state(5, SharedStatus::Playing, 4_000) });
        r.on_msg(msg);
        let t0 = r.playing["phone"].1;
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let row = |r: &DevicesRuntime| r.status().devices[1].playing.clone().unwrap();
        assert!(!r.command("нет такого", DeviceAction::Pause, at(0)));
        assert!(r.command("phone", DeviceAction::Pause, at(1_000)));
        assert_eq!((row(&r).status, row(&r).position_ms), (DevicePlayStatus::Paused, 6_000), "замерло там, где было");
        assert!(r.command("phone", DeviceAction::Seek { position_ms: 99_000 }, at(1_100)));
        assert_eq!(row(&r).position_ms, 10_000, "не дальше конца");
        assert!(!r.commands_tick(at(3_900)));
        assert!(r.commands_tick(at(4_000)), "3 с от первой команды без ответа");
        assert_eq!((row(&r).status, row(&r).silent), (DevicePlayStatus::Playing, true));
        assert_eq!(row(&r).position_at(at(1_000)), 6_000, "как до команд");
        let reply = event(&r, LinkEvent::Playback { from: "phone".into(), state: playing_state(6, SharedStatus::Paused, 1_000) });
        r.on_msg(reply);
        assert!(!row(&r).silent);
        assert!(!r.commands_tick(at(9_000)));
    }

    #[test]
    fn volume_commands_are_spaced_and_last_one_survives() {
        let mut r = online_with_phone();
        let msg = event(&r, LinkEvent::Playback { from: "phone".into(), state: playing_state(5, SharedStatus::Paused, 0) });
        r.on_msg(msg);
        let t0 = Instant::now();
        r.command("phone", DeviceAction::SetVolume { volume: 0.2 }, t0);
        assert!(r.volume_next.is_none(), "первая ушла сразу");
        r.command("phone", DeviceAction::SetVolume { volume: 0.5 }, t0 + Duration::from_millis(50));
        r.command("phone", DeviceAction::SetVolume { volume: 3.0 }, t0 + Duration::from_millis(100));
        assert_eq!(r.volume_next, Some(("phone".into(), 1.0)));
        assert!(r.in_hurry());
        r.commands_tick(t0 + Duration::from_millis(250));
        assert!(r.volume_next.is_none());
        assert_eq!(r.status().devices[1].playing.as_ref().unwrap().volume, Some(1.0));
    }

    #[test]
    fn command_runs_once_and_is_always_answered() {
        let mut r = online_with_phone();
        let paused = Share { entry: Some(QueueEntryId(1)), status: SharedStatus::Paused, speed: 1.0, volume: 0.5, started: Some(0) };
        let t0 = Instant::now();
        r.share(paused.clone(), 100, None, t0 - Duration::from_secs(5));
        let command = |id: &str| LinkEvent::Command(RemoteCommand { to: "me".into(), id: id.into(), action: RemoteAction::Pause });
        let first = event(&r, command("1"));
        assert_eq!(r.on_msg(first).command, Some(RemoteAction::Pause));
        let again = event(&r, command("1"));
        assert_eq!(r.on_msg(again).command, None);
        assert!(!r.share_due(&paused, 100, t0), "даём плееру время");
        assert!(r.in_hurry());
        assert!(r.share_due(&paused, 100, Instant::now() + ACK_DELAY), "пауза на паузе — тоже ответ");
        r.share(paused.clone(), 100, None, Instant::now());
        assert!(!r.in_hurry());
    }

    #[test]
    fn own_playback_is_shared_only_when_it_matters() {
        let mut r = online_with_phone();
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let play = Share { entry: Some(QueueEntryId(1)), status: SharedStatus::Playing, speed: 1.0, volume: 0.5, started: Some(0) };
        let silence = Share { entry: None, status: SharedStatus::Stopped, ..play.clone() };
        assert!(!r.share_due(&silence, 0, at(0)), "тишину не объявляем");
        assert!(r.share_due(&play, 0, at(0)));
        r.share(play.clone(), 0, None, at(0));
        assert!(!r.share_due(&play, 5_000, at(5_000)), "идёт как ожидалось");
        assert!(r.share_due(&play, 40_000, at(5_000)), "перемотка");
        assert!(r.share_due(&play, 25_000, at(25_000)), "сверка");
        let paused = Share { status: SharedStatus::Paused, ..play.clone() };
        assert!(!r.share_due(&paused, 100, at(100)), "слишком часто");
        assert!(r.share_due(&paused, 100, at(400)), "но не потеряно");
        r.share(paused.clone(), 100, None, at(400));
        assert!(!r.share_due(&paused, 100, at(60_000)), "на паузе сверка не нужна");
        let ask = event(&r, LinkEvent::Ask);
        r.on_msg(ask);
        assert!(r.share_due(&paused, 100, at(61_000)), "спросили");
        r.share(paused.clone(), 100, None, at(61_000));
        assert!(r.share_due(&silence, 0, at(62_000)), "остановку сообщаем");
        let alone = event(&r, LinkEvent::Devices(vec![device("me", "ПК", "windows")]));
        r.on_msg(alone);
        assert!(!r.share_due(&play, 0, at(70_000)), "некому");
    }

    fn say(r: &mut DevicesRuntime, from: &str, seq: i64, status: SharedStatus, active_ms: Option<i64>) {
        let state = PlaybackState { active_ms, ..playing_state(seq, status, 0) };
        let msg = event(r, LinkEvent::Playback { from: from.into(), state });
        r.on_msg(msg);
    }

    #[test]
    fn music_is_where_it_started_last() {
        let mut r = online_with_phone();
        assert_eq!(r.active(), None);
        say(&mut r, "phone", 1, SharedStatus::Paused, None);
        assert_eq!(r.active(), None, "трек есть, но с запуска его не включали");
        say(&mut r, "phone", 2, SharedStatus::Playing, Some(5_000));
        assert_eq!(r.active_other(), Some("phone"));
        assert!(!r.must_yield(), "здесь и так тихо");

        // Включили здесь: музыка здесь, телефон замолчит сам.
        let now = Instant::now();
        assert!(r.note_local(true, true, now).is_some());
        assert_eq!((r.active(), r.active_other(), r.must_yield()), (Some("me"), None, false));
        // Соседний трек и перемотка — не новое начало.
        let started = r.local_started;
        r.note_local(true, true, now + Duration::from_secs(60));
        assert_eq!(r.local_started, started);

        // Включили на телефоне позже нас.
        r.local_started = Some(r.clock(Instant::now()) - 60_000);
        say(&mut r, "phone", 3, SharedStatus::Loading, Some(0));
        assert!(r.must_yield());
        r.note_local(true, false, now);
        assert_eq!(r.active_other(), Some("phone"));
        // Телефон на паузе, здесь не играет: музыка по-прежнему у него.
        say(&mut r, "phone", 4, SharedStatus::Paused, Some(1_000));
        assert_eq!(r.active_other(), Some("phone"));
        assert!(!r.must_yield());
        // Ушёл из сети — снова своё.
        let gone = event(&r, LinkEvent::Devices(vec![device("me", "ПК", "windows")]));
        r.on_msg(gone);
        assert_eq!(r.active(), Some("me"));
    }

    #[test]
    fn three_near_simultaneous_starts_do_not_depend_on_order() {
        let p = |id, started| Player { id, running: true, started };
        // «a» ближе 0,5 с к «b», «b» — к «c», но «a» от самого позднего далеко.
        let (a, b, c) = (p("z", 0), p("b", 400), p("a", 800));
        for order in [[a, b, c], [c, b, a], [b, a, c], [a, c, b]] {
            assert_eq!(pick_active(&order), Some("b"));
        }
        assert_eq!(pick_active(&[]), None);
    }

    #[test]
    fn playing_beats_paused_and_ties_go_by_id() {
        let mut r = online_with_phone();
        r.note_local(true, true, Instant::now());
        // Играем давно, телефон недавно играл, но стоит: музыка здесь.
        r.local_started = Some(r.clock(Instant::now()) - 3_600_000);
        say(&mut r, "phone", 1, SharedStatus::Paused, Some(10_000));
        assert_eq!(r.active(), Some("me"));
        // Начали одновременно: решает id («phone» больше «me»), и оба устройства решат одинаково.
        r.local_started = Some(r.clock(Instant::now()));
        say(&mut r, "phone", 2, SharedStatus::Playing, Some(200));
        assert_eq!(r.active(), Some("phone"));
        // Команда не сдвигает начало.
        let before = r.playing["phone"].clone();
        r.command("phone", DeviceAction::Pause, before.1 + Duration::from_secs(5));
        assert_eq!(r.playing["phone"].0.active_ms, Some(5_200));
    }

    #[test]
    fn stale_events_are_ignored_and_rejected_token_asks_for_new() {
        let mut r = runtime();
        r.tick(Some("t"), Some("u"));
        let old = event(&r, LinkEvent::Devices(vec![device("x", "Чужое", "windows")]));
        r.tick(Some("t"), Some("другой"));
        assert_eq!(r.on_msg(old), AfterEvent::default());
        assert!(r.status().devices.is_empty());
        let rejected = event(&r, LinkEvent::TokenRejected);
        assert!(r.on_msg(rejected).refresh_token);
        let online = event(&r, LinkEvent::Online);
        assert!(r.on_msg(online).sync, "сигналы до входа пропущены");
        let changed = event(&r, LinkEvent::Changed);
        assert_eq!(r.on_msg(changed), AfterEvent { sync: true, ..Default::default() });
        let denied = event(&r, LinkEvent::Denied);
        r.on_msg(denied);
        assert_eq!(r.status().link, DevicesLink::NotSetUp);
    }
}
