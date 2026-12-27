//! Устройства аккаунта в сети: закрытый канал Supabase Realtime (протокол и формат — ADR 0004).
//!
//! [`DeviceLink::start`] запускает поток, который держит одно соединение: входит в канал
//! `devices:<user_id>`, сообщает о себе через Presence, шлёт пульс и переподключается после обрыва.
//! Поток спит, пока нет данных, команды или срока пульса, — в простое процессор не тратится.
//! Итог приходит через [`LinkEvent`]; остановка — [`Drop`] у [`DeviceLink`].

use std::collections::BTreeMap;
use std::io;
use std::net::ToSocketAddrs;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use mio::net::TcpStream;
use mio::{Events, Interest, Poll, Token, Waker};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tungstenite::client::IntoClientRequest;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Connector, HandshakeError, Message, WebSocket, client_tls_with_config};

use crate::{Config, SyncError};

/// Версия формата сообщений (ADR 0004).
const FORMAT: u32 = 1;
/// Пульс: сервер закрывает соединение, если его нет дольше.
const HEARTBEAT: Duration = Duration::from_secs(25);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// Срок рукопожатия и ответа на вход в канал.
const REPLY_TIMEOUT: Duration = Duration::from_secs(15);
/// Паузы перед переподключением; дальше — последняя.
const BACKOFF: [Duration; 5] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(30),
];
/// Сервер не пускает в канал (не применён SQL 0004): проверять редко.
const DENIED_RETRY: Duration = Duration::from_secs(10 * 60);
/// Ждём новый токен от ядра не дольше этого, затем пробуем прежний.
const TOKEN_WAIT: Duration = Duration::from_secs(120);
const MAX_MESSAGE: usize = 1024 * 1024;
/// Длина имени устройства.
pub const NAME_MAX: usize = 64;

const SOCKET: Token = Token(0);
const WAKE: Token = Token(1);

/// Устройство аккаунта.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// Устойчивый идентификатор установки.
    pub id: String,
    pub name: String,
    /// `windows`, `android`; незнакомое значение — обычное устройство.
    pub platform: String,
    /// Версия программы.
    pub app: String,
    /// Ведущий комнаты (ADR 0006); в канале устройств — всегда `false`.
    pub host: bool,
}

/// Что играет на устройстве: сообщение `state` (ADR 0004).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlaybackState {
    /// Растёт у отправителя; сообщение с номером не больше прежнего устарело.
    #[serde(default)]
    pub seq: i64,
    pub status: SharedStatus,
    #[serde(default)]
    pub position_ms: u64,
    #[serde(default = "one")]
    pub speed: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<f64>,
    /// Сколько мс прошло с начала воспроизведения на устройстве; `None` — с запуска здесь ничего не включали.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<SharedTrack>,
}

fn one() -> f64 {
    1.0
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SharedStatus {
    Playing,
    Paused,
    Loading,
    Stopped,
}

/// Трек в сообщении `state`. Путей к файлам здесь нет никогда.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedTrack {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    pub title: String,
    pub artist: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Адрес обложки, если отправитель его знает.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_url: Option<String>,
}

/// Команда пульта: сообщение `command` (ADR 0004).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RemoteCommand {
    /// Кому.
    pub to: String,
    /// Случайный: повтор команды не выполняется.
    pub id: String,
    #[serde(flatten)]
    pub action: RemoteAction,
}

#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "name", rename_all = "snake_case")]
pub enum RemoteAction {
    Play,
    Pause,
    Next,
    Previous,
    Seek { position_ms: i64 },
    Volume { volume: f64 },
    /// Забрать музыку себе с активного устройства.
    Take,
}

/// Очередь для переноса музыки: сообщение `queue` (ADR 0004). Треки — в порядке воспроизведения.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SharedQueue {
    pub to: String,
    /// `id` вопроса `queue_ask`, на который это ответ.
    pub id: String,
    /// Номер текущего трека в `tracks`.
    pub index: usize,
    #[serde(default)]
    pub position_ms: u64,
    /// `off`, `all`, `one`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat: Option<String>,
    /// Номера треков, которые поставила «Моя волна»: на новом устройстве она продолжается (ADR 0005).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wave: Vec<usize>,
    pub tracks: Vec<SharedTrack>,
}

/// Комната глазами ведущего: сообщение `room` (ADR 0006).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RoomInfo {
    /// Гости управляют музыкой.
    #[serde(default)]
    pub everyone: bool,
    /// Следующие треки: гости загружают их заранее.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub next: Vec<SharedTrack>,
    /// Ведущий закрыл комнату.
    #[serde(default)]
    pub closed: bool,
}

/// Гость предлагает трек: сообщение `suggest` (ADR 0006).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Suggestion {
    pub to: String,
    pub track: SharedTrack,
    /// Включить сразу, а не добавить в очередь.
    #[serde(default)]
    pub play: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
struct QueueAsk {
    to: String,
    id: String,
}

/// Что произошло с каналом.
#[derive(Clone, Debug, PartialEq)]
pub enum LinkEvent {
    /// Вошли в канал.
    Online,
    /// Кто в сети (вместе с этим устройством), по `id`.
    Devices(Vec<Device>),
    /// Другое устройство изменило коллекцию в облаке: забрать новое.
    Changed,
    /// Что играет на другом устройстве.
    Playback { from: String, state: PlaybackState },
    /// Другое устройство спрашивает, что играет здесь.
    Ask,
    /// Другое устройство управляет этим.
    Command(RemoteCommand),
    /// Устройство `from` просит очередь, чтобы продолжить её у себя.
    QueueAsk { from: String, id: String },
    /// Очередь, которую просили мы.
    Queue { from: String, queue: SharedQueue },
    /// Ведущий рассказал о комнате.
    Room { from: String, info: RoomInfo },
    /// Гость предлагает трек этому участнику (ведущему).
    Suggest(Suggestion),
    /// Связь потеряна; поток переподключается сам.
    Offline,
    /// Сервер не пускает в канал: не применён SQL 0004.
    Denied,
    /// Токен доступа не принят: нужен новый ([`DeviceLink::set_token`]).
    TokenRejected,
}

enum Command {
    Token(String),
    /// Сообщить другим устройствам, что в облаке есть новое.
    Changed,
    /// Сообщение, которое имеет смысл только сейчас: канал закрыт — пропадает.
    Send { event: &'static str, payload: Value },
    Stop,
}

/// Соединение с каналом устройств. Живёт в своём потоке, пока значение не уничтожено.
pub struct DeviceLink {
    tx: Sender<Command>,
    waker: Arc<Waker>,
}

impl DeviceLink {
    pub fn start(
        config: Config,
        user_id: String,
        token: String,
        me: Device,
        notify: impl Fn(LinkEvent) + Send + 'static,
    ) -> io::Result<Self> {
        Self::open(config, format!("realtime:devices:{user_id}"), token, me, notify)
    }

    /// Канал комнаты (ADR 0006): тот же протокол, другой топик. `code` — без дефиса.
    pub fn start_room(
        config: Config,
        code: &str,
        token: String,
        me: Device,
        notify: impl Fn(LinkEvent) + Send + 'static,
    ) -> io::Result<Self> {
        Self::open(config, format!("realtime:room:{code}"), token, me, notify)
    }

    fn open(config: Config, topic: String, token: String, me: Device, notify: impl Fn(LinkEvent) + Send + 'static) -> io::Result<Self> {
        let poll = Poll::new()?;
        let waker = Arc::new(Waker::new(poll.registry(), WAKE)?);
        let (tx, rx) = mpsc::channel();
        let worker = Worker { config, topic, token, me, rx, poll, notify, announce: false };
        std::thread::Builder::new().name("devices".into()).spawn(move || worker.run())?;
        Ok(Self { tx, waker })
    }

    /// Сессия продлена: новый токен доступа для открытого канала.
    pub fn set_token(&self, token: String) {
        self.send(Command::Token(token));
    }

    /// В облаке есть новое от этого устройства. Канал закрыт — сообщение уйдёт сразу после входа.
    pub fn announce_change(&self) {
        self.send(Command::Changed);
    }

    /// Рассказать, что играет здесь.
    pub fn send_state(&self, state: &PlaybackState) {
        if let Ok(payload) = serde_json::to_value(state) {
            self.send(Command::Send { event: "state", payload });
        }
    }

    /// Команда другому устройству.
    pub fn send_command(&self, command: &RemoteCommand) {
        if let Ok(payload) = serde_json::to_value(command) {
            self.send(Command::Send { event: "command", payload });
        }
    }

    /// Попросить очередь у устройства `to`.
    pub fn ask_queue(&self, to: &str, id: &str) {
        self.send(Command::Send { event: "queue_ask", payload: json!({ "to": to, "id": id }) });
    }

    pub fn send_queue(&self, queue: &SharedQueue) {
        if let Ok(payload) = serde_json::to_value(queue) {
            self.send(Command::Send { event: "queue", payload });
        }
    }

    pub fn send_room(&self, info: &RoomInfo) {
        if let Ok(payload) = serde_json::to_value(info) {
            self.send(Command::Send { event: "room", payload });
        }
    }

    pub fn send_suggestion(&self, suggestion: &Suggestion) {
        if let Ok(payload) = serde_json::to_value(suggestion) {
            self.send(Command::Send { event: "suggest", payload });
        }
    }

    /// Спросить остальных, что у них играет.
    pub fn ask_state(&self) {
        self.send(Command::Send { event: "ask", payload: json!({}) });
    }

    fn send(&self, command: Command) {
        if self.tx.send(command).is_ok()
            && let Err(e) = self.waker.wake()
        {
            log::warn!("устройства: поток не разбужен: {e}");
        }
    }
}

impl Drop for DeviceLink {
    fn drop(&mut self) {
        self.send(Command::Stop);
    }
}

/// Чем закончилось соединение.
#[derive(Debug, PartialEq, Eq)]
enum End {
    Stopped,
    Lost(String),
    Denied(String),
    BadToken(String),
}

type Socket = WebSocket<MaybeTlsStream<TcpStream>>;

struct Worker<F> {
    config: Config,
    topic: String,
    token: String,
    me: Device,
    rx: Receiver<Command>,
    poll: Poll,
    notify: F,
    /// Сообщение `changed` ждёт входа в канал.
    announce: bool,
}

impl<F: Fn(LinkEvent)> Worker<F> {
    fn run(mut self) {
        let mut failures = 0usize;
        loop {
            let mut joined = false;
            let end = self.session(&mut joined);
            if joined {
                failures = 0;
            }
            let (pause, until_token) = match end {
                End::Stopped => return,
                End::Lost(why) => {
                    log::info!("устройства: связь потеряна: {why}");
                    (self.notify)(LinkEvent::Offline);
                    let pause = BACKOFF[failures.min(BACKOFF.len() - 1)];
                    failures += 1;
                    (pause, false)
                }
                End::Denied(why) => {
                    log::warn!("устройства: сервер не пускает в канал: {why}");
                    (self.notify)(LinkEvent::Denied);
                    (DENIED_RETRY, false)
                }
                End::BadToken(why) => {
                    log::info!("устройства: токен не принят: {why}");
                    (self.notify)(LinkEvent::TokenRejected);
                    (TOKEN_WAIT, true)
                }
            };
            if !self.pause(pause, until_token) {
                return;
            }
        }
    }

    /// Пауза между подключениями; `false` — пора закончить.
    fn pause(&mut self, pause: Duration, until_token: bool) -> bool {
        let deadline = Instant::now() + pause;
        loop {
            match self.rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(Command::Token(token)) => {
                    self.token = token;
                    if until_token {
                        return true;
                    }
                }
                Ok(Command::Changed) => self.announce = true,
                Ok(Command::Send { .. }) => {}
                Ok(Command::Stop) | Err(RecvTimeoutError::Disconnected) => return false,
                Err(RecvTimeoutError::Timeout) => return true,
            }
        }
    }

    /// Одно соединение: от подключения до обрыва.
    fn session(&mut self, joined: &mut bool) -> End {
        let mut ws = match connect(&self.config, &mut self.poll) {
            Ok(ws) => ws,
            Err(e) => return End::Lost(e),
        };
        let end = self.talk(&mut ws, joined);
        // Уходим сами — закрываем вежливо: на других устройствах список обновится сразу.
        if end == End::Stopped {
            let _ = ws.close(None);
            let _ = ws.flush();
        }
        end
    }

    fn talk(&mut self, ws: &mut Socket, joined: &mut bool) -> End {
        let mut events = Events::with_capacity(8);
        let mut online = Presence::default();
        let mut next_ref = 2u64;
        let mut beat_at = Instant::now() + HEARTBEAT;
        let mut beat_ref: Option<String> = None;
        let join_deadline = Instant::now() + REPLY_TIMEOUT;
        if let Err(e) = send(ws, &join_frame(&self.topic, &self.token, &self.me.id)) {
            return End::Lost(e);
        }
        loop {
            loop {
                match self.rx.try_recv() {
                    Ok(Command::Token(token)) => {
                        self.token = token;
                        if *joined {
                            let frame =
                                channel_frame(&self.topic, "access_token", json!({ "access_token": self.token }), &mut next_ref);
                            if let Err(e) = send(ws, &frame) {
                                return End::Lost(e);
                            }
                        }
                    }
                    Ok(Command::Changed) => self.announce = true,
                    Ok(Command::Send { event, payload }) => {
                        if *joined {
                            let body = broadcast_payload(event, &self.me.id, payload);
                            if let Err(e) = send(ws, &channel_frame(&self.topic, "broadcast", body, &mut next_ref)) {
                                return End::Lost(e);
                            }
                        }
                    }
                    Ok(Command::Stop) | Err(TryRecvError::Disconnected) => return End::Stopped,
                    Err(TryRecvError::Empty) => break,
                }
            }
            // Читать до `WouldBlock`: mio сообщает о новых данных один раз.
            loop {
                let text = match ws.read() {
                    Ok(Message::Text(text)) => text,
                    Ok(_) => continue,
                    Err(tungstenite::Error::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return End::Lost(e.to_string()),
                };
                match parse(&text, &self.topic) {
                    Incoming::Joined => {
                        *joined = true;
                        let track = channel_frame(&self.topic, "presence", track_payload(&self.me), &mut next_ref);
                        if let Err(e) = send(ws, &track) {
                            return End::Lost(e);
                        }
                        (self.notify)(LinkEvent::Online);
                    }
                    Incoming::State(payload) => {
                        online.replace(&payload);
                        (self.notify)(LinkEvent::Devices(online.devices()));
                    }
                    Incoming::Diff(payload) => {
                        online.apply(&payload);
                        (self.notify)(LinkEvent::Devices(online.devices()));
                    }
                    Incoming::Changed => (self.notify)(LinkEvent::Changed),
                    Incoming::Ask => (self.notify)(LinkEvent::Ask),
                    Incoming::Command(c) if c.to == self.me.id => (self.notify)(LinkEvent::Command(c)),
                    Incoming::QueueAsk { from, to, id } if to == self.me.id => (self.notify)(LinkEvent::QueueAsk { from, id }),
                    Incoming::Queue { from, queue } if queue.to == self.me.id => (self.notify)(LinkEvent::Queue { from, queue }),
                    Incoming::Room { from, info } => (self.notify)(LinkEvent::Room { from, info }),
                    Incoming::Suggest(s) if s.to == self.me.id => (self.notify)(LinkEvent::Suggest(s)),
                    Incoming::Command(_) | Incoming::QueueAsk { .. } | Incoming::Queue { .. } | Incoming::Suggest(_) => {}
                    Incoming::Playback { from, state } => (self.notify)(LinkEvent::Playback { from, state }),
                    Incoming::Beat(r) => {
                        if beat_ref.as_deref() == Some(r.as_str()) {
                            beat_ref = None;
                        }
                    }
                    Incoming::Ended(end) => return end,
                    Incoming::Other => {}
                }
            }
            if *joined && std::mem::take(&mut self.announce) {
                let frame = channel_frame(&self.topic, "broadcast", broadcast_payload("changed", &self.me.id, json!({})), &mut next_ref);
                if let Err(e) = send(ws, &frame) {
                    self.announce = true;
                    return End::Lost(e);
                }
            }
            let now = Instant::now();
            if !*joined && now >= join_deadline {
                return End::Lost("нет ответа на вход в канал".into());
            }
            if now >= beat_at {
                if beat_ref.is_some() {
                    return End::Lost("нет ответа на пульс".into());
                }
                let r = next_ref.to_string();
                next_ref += 1;
                let beat = json!({ "topic": "phoenix", "event": "heartbeat", "payload": {}, "ref": r });
                beat_ref = Some(r);
                beat_at = now + HEARTBEAT;
                if let Err(e) = send(ws, &beat) {
                    return End::Lost(e);
                }
            }
            // Недописанное (сокет был занят) дописываем, когда он освободится.
            if let Err(e) = settle(ws.flush()) {
                return End::Lost(e);
            }
            let until = if *joined { beat_at } else { beat_at.min(join_deadline) };
            if let Err(e) = self.poll.poll(&mut events, Some(until.saturating_duration_since(Instant::now())))
                && e.kind() != io::ErrorKind::Interrupted
            {
                return End::Lost(e.to_string());
            }
        }
    }
}

/// `WouldBlock` — не ошибка: данные остались в буфере и уйдут при следующем `flush`.
fn settle(result: Result<(), tungstenite::Error>) -> Result<(), String> {
    match result {
        Err(tungstenite::Error::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => Ok(()),
        other => other.map_err(|e| e.to_string()),
    }
}

fn send(ws: &mut Socket, frame: &Value) -> Result<(), String> {
    settle(ws.send(Message::text(frame.to_string())))
}

fn socket_url(config: &Config) -> String {
    let base = match config.url.split_once("://") {
        Some(("http", rest)) => format!("ws://{rest}"),
        Some((_, rest)) => format!("wss://{rest}"),
        None => format!("wss://{}", config.url),
    };
    format!("{base}/realtime/v1/websocket?apikey={}&vsn=1.0.0", config.key)
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    static TLS: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    Arc::clone(TLS.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        // Поставщик шифров задан явно: общего на процесс никто не выбирает, а в сборке их может быть два.
        let builder = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("aws-lc поддерживает TLS 1.2 и 1.3");
        Arc::new(builder.with_root_certificates(roots).with_no_client_auth())
    }))
}

/// TCP, TLS и рукопожатие WebSocket. Сокет неблокирующий и записан в `poll`.
fn connect(config: &Config, poll: &mut Poll) -> Result<Socket, String> {
    let request = socket_url(config).into_client_request().map_err(|e| e.to_string())?;
    let uri = request.uri();
    let host = uri.host().ok_or("в адресе сервера нет имени")?.trim_matches(['[', ']']).to_owned();
    let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("ws") { 80 } else { 443 });
    let mut last = String::from("адрес сервера не найден");
    let mut tcp = None;
    for addr in (host.as_str(), port).to_socket_addrs().map_err(|e| e.to_string())? {
        match std::net::TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(stream) => {
                tcp = Some(stream);
                break;
            }
            Err(e) => last = e.to_string(),
        }
    }
    let tcp = tcp.ok_or(last)?;
    let _ = tcp.set_nodelay(true);
    tcp.set_nonblocking(true).map_err(|e| e.to_string())?;
    let mut stream = TcpStream::from_std(tcp);
    poll.registry()
        .register(&mut stream, SOCKET, Interest::READABLE | Interest::WRITABLE)
        .map_err(|e| e.to_string())?;

    let limits = WebSocketConfig::default().max_message_size(Some(MAX_MESSAGE));
    let deadline = Instant::now() + REPLY_TIMEOUT;
    let mut events = Events::with_capacity(8);
    let mut step = client_tls_with_config(request, stream, Some(limits), Some(Connector::Rustls(tls_config())));
    loop {
        match step {
            Ok((ws, _)) => return Ok(ws),
            Err(HandshakeError::Failure(e)) => return Err(e.to_string()),
            Err(HandshakeError::Interrupted(mid)) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err("сервер не ответил на подключение".into());
                }
                match poll.poll(&mut events, Some(left)) {
                    Err(e) if e.kind() != io::ErrorKind::Interrupted => return Err(e.to_string()),
                    _ => step = mid.handshake(),
                }
            }
        }
    }
}

// ---------------------------------------------------------------- сообщения

fn join_frame(topic: &str, token: &str, key: &str) -> Value {
    json!({
        "topic": topic,
        "event": "phx_join",
        "payload": {
            "config": {
                "broadcast": { "ack": false, "self": false },
                "presence": { "enabled": true, "key": key },
                "postgres_changes": [],
                "private": true,
            },
            "access_token": token,
        },
        "ref": "1",
        "join_ref": "1",
    })
}

fn channel_frame(topic: &str, event: &str, payload: Value, next_ref: &mut u64) -> Value {
    let r = next_ref.to_string();
    *next_ref += 1;
    json!({ "topic": topic, "event": event, "payload": payload, "ref": r, "join_ref": "1" })
}

fn track_payload(me: &Device) -> Value {
    let mut about = json!({ "v": FORMAT, "name": me.name, "platform": me.platform, "app": me.app });
    if me.host {
        about["host"] = json!(true);
    }
    json!({ "type": "presence", "event": "track", "payload": about })
}

/// Сообщение остальным устройствам: к полям `payload` добавляются версия и отправитель.
fn broadcast_payload(event: &str, from: &str, mut payload: Value) -> Value {
    payload["v"] = json!(FORMAT);
    payload["from"] = json!(from);
    json!({ "type": "broadcast", "event": event, "payload": payload })
}

fn parse_broadcast(mut message: Value) -> Incoming {
    let mut data = message["payload"].take();
    if data["v"].as_u64().is_none_or(|v| v > u64::from(FORMAT)) {
        return Incoming::Other;
    }
    match message["event"].as_str() {
        Some("changed") => Incoming::Changed,
        Some("ask") => Incoming::Ask,
        Some("queue_ask") => {
            let Value::String(from) = data["from"].take() else { return Incoming::Other };
            serde_json::from_value::<QueueAsk>(data)
                .map_or(Incoming::Other, |ask| Incoming::QueueAsk { from, to: ask.to, id: ask.id })
        }
        Some("queue") => {
            let Value::String(from) = data["from"].take() else { return Incoming::Other };
            match serde_json::from_value::<SharedQueue>(data) {
                Ok(queue) => Incoming::Queue { from, queue },
                Err(e) => {
                    log::info!("устройства: очередь не разобрана: {e}");
                    Incoming::Other
                }
            }
        }
        Some("room") => {
            let Value::String(from) = data["from"].take() else { return Incoming::Other };
            match serde_json::from_value::<RoomInfo>(data) {
                Ok(info) => Incoming::Room { from, info },
                Err(e) => {
                    log::info!("комната: сообщение не разобрано: {e}");
                    Incoming::Other
                }
            }
        }
        Some("suggest") => serde_json::from_value::<Suggestion>(data).map_or(Incoming::Other, Incoming::Suggest),
        Some("command") => match serde_json::from_value::<RemoteCommand>(data) {
            Ok(command) => Incoming::Command(command),
            Err(e) => {
                log::info!("устройства: команда не разобрана: {e}");
                Incoming::Other
            }
        },
        Some("state") => {
            let Value::String(from) = data["from"].take() else { return Incoming::Other };
            match serde_json::from_value::<PlaybackState>(data) {
                Ok(state) => Incoming::Playback { from, state },
                Err(e) => {
                    log::info!("устройства: сообщение state не разобрано: {e}");
                    Incoming::Other
                }
            }
        }
        _ => Incoming::Other,
    }
}

#[derive(Debug, PartialEq)]
enum Incoming {
    Joined,
    State(Value),
    Diff(Value),
    Changed,
    Ask,
    Command(RemoteCommand),
    QueueAsk { from: String, to: String, id: String },
    Queue { from: String, queue: SharedQueue },
    Room { from: String, info: RoomInfo },
    Suggest(Suggestion),
    Playback { from: String, state: PlaybackState },
    /// Ответ на пульс с этим `ref`.
    Beat(String),
    Ended(End),
    Other,
}

fn parse(text: &str, topic: &str) -> Incoming {
    let Ok(mut frame) = serde_json::from_str::<Value>(text) else { return Incoming::Other };
    let payload = frame["payload"].take();
    let from = frame["topic"].as_str().unwrap_or("");
    let reference = frame["ref"].as_str().unwrap_or("");
    let event = frame["event"].as_str().unwrap_or("");
    if from == "phoenix" {
        return if event == "phx_reply" { Incoming::Beat(reference.to_owned()) } else { Incoming::Other };
    }
    if from != topic {
        return Incoming::Other;
    }
    match event {
        "phx_reply" if payload["status"] == "ok" && reference == "1" => Incoming::Joined,
        "phx_reply" if reference == "1" => {
            Incoming::Ended(refusal(payload["response"]["reason"].as_str().unwrap_or("вход в канал отклонён")))
        }
        "phx_reply" if payload["status"] == "error" => {
            log::warn!("устройства: сервер отклонил сообщение: {}", payload["response"]);
            Incoming::Other
        }
        "presence_state" => Incoming::State(payload),
        "presence_diff" => Incoming::Diff(payload),
        "broadcast" => parse_broadcast(payload),
        "system" if payload["status"] == "error" => {
            Incoming::Ended(refusal(payload["message"].as_str().unwrap_or("ошибка канала")))
        }
        "phx_close" | "phx_error" => Incoming::Ended(End::Lost("сервер закрыл канал".into())),
        _ => Incoming::Other,
    }
}

/// Причина отказа сервера: токен, права или временная неполадка.
fn refusal(reason: &str) -> End {
    let low = reason.to_lowercase();
    if ["token", "jwt", "expired"].iter().any(|w| low.contains(w)) {
        End::BadToken(reason.to_owned())
    } else if ["unauthorized", "permission"].iter().any(|w| low.contains(w)) {
        End::Denied(reason.to_owned())
    } else {
        End::Lost(reason.to_owned())
    }
}

/// Кто в сети: у ключа может быть несколько соединений (переподключился раньше, чем сервер заметил обрыв).
#[derive(Default)]
struct Presence {
    /// `id` устройства → (`phx_ref` соединения, данные).
    by_key: BTreeMap<String, Vec<(String, Device)>>,
}

impl Presence {
    fn replace(&mut self, state: &Value) {
        self.by_key.clear();
        self.join(state);
    }

    fn apply(&mut self, diff: &Value) {
        // Сначала вошедшие: обновление данных приходит парой «вошёл новый — вышел прежний».
        self.join(&diff["joins"]);
        for (key, refs) in entries(&diff["leaves"]) {
            if let Some(known) = self.by_key.get_mut(key) {
                known.retain(|(r, _)| !refs.iter().any(|m| m["phx_ref"].as_str() == Some(r)));
                if known.is_empty() {
                    self.by_key.remove(key);
                }
            }
        }
    }

    fn join(&mut self, joins: &Value) {
        for (key, metas) in entries(joins) {
            let known = self.by_key.entry(key.to_owned()).or_default();
            for meta in metas {
                let r = meta["phx_ref"].as_str().unwrap_or("").to_owned();
                known.retain(|(old, _)| *old != r);
                known.push((r, device(key, meta)));
            }
        }
        self.by_key.retain(|_, metas| !metas.is_empty());
    }

    fn devices(&self) -> Vec<Device> {
        self.by_key.values().filter_map(|metas| metas.last()).map(|(_, d)| d.clone()).collect()
    }
}

fn entries(map: &Value) -> impl Iterator<Item = (&str, &[Value])> {
    map.as_object()
        .into_iter()
        .flatten()
        .map(|(key, v)| (key.as_str(), v["metas"].as_array().map(Vec::as_slice).unwrap_or_default()))
}

fn device(id: &str, meta: &Value) -> Device {
    let text = |key: &str| meta[key].as_str().unwrap_or("").trim().chars().take(NAME_MAX).collect::<String>();
    Device { id: id.to_owned(), name: text("name"), platform: text("platform"), app: text("app"), host: meta["host"] == true }
}

/// Записать устройство в таблицу `devices`; «был в сети» ставит сервер.
pub fn register_device(config: &Config, token: &str, me: &Device) -> Result<(), SyncError> {
    let url = format!("{}/rest/v1/devices?on_conflict=user_id,id", config.url);
    let body = json!([{ "id": me.id, "name": me.name, "platform": me.platform }]).to_string();
    let mut resp = crate::shared_agent()
        .post(url.as_str())
        .header("apikey", config.key.as_str())
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .header("Prefer", "resolution=merge-duplicates,return=minimal")
        .send(body)
        .map_err(|e| SyncError::Network(e.to_string()))?;
    let status = resp.status().as_u16();
    if (200..300).contains(&status) {
        return Ok(());
    }
    let text = resp.body_mut().read_to_string().map_err(|e| SyncError::Network(e.to_string()))?;
    Err(crate::sync::parse_error(status, &text))
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;

    const TOPIC: &str = "realtime:devices:u1";

    fn me() -> Device {
        Device { id: "pc".into(), name: "ПК".into(), platform: "windows".into(), app: "2.0.0".into(), host: false }
    }

    fn metas(list: &[(&str, &str)]) -> Value {
        json!({ "metas": list.iter().map(|(r, name)| json!({ "phx_ref": r, "name": name, "platform": "android" })).collect::<Vec<_>>() })
    }

    fn names(p: &Presence) -> Vec<String> {
        p.devices().into_iter().map(|d| d.name).collect()
    }

    #[test]
    fn url_follows_scheme() {
        assert_eq!(
            socket_url(&Config::new("https://x.supabase.co", "k")),
            "wss://x.supabase.co/realtime/v1/websocket?apikey=k&vsn=1.0.0"
        );
        assert!(socket_url(&Config::new("http://127.0.0.1:9", "k")).starts_with("ws://127.0.0.1:9/realtime/"));
    }

    #[test]
    fn presence_joins_leaves_and_updates() {
        let mut p = Presence::default();
        p.replace(&json!({ "a": metas(&[("1", "A")]) }));
        p.apply(&json!({ "joins": { "b": metas(&[("2", "B")]) }, "leaves": {} }));
        assert_eq!(names(&p), ["A", "B"]);
        // новое имя: вошло новое соединение, вышло прежнее
        p.apply(&json!({ "joins": { "a": metas(&[("3", "A2")]) }, "leaves": { "a": metas(&[("1", "A")]) } }));
        assert_eq!(names(&p), ["A2", "B"]);
        p.apply(&json!({ "joins": {}, "leaves": { "b": metas(&[("2", "B")]) } }));
        assert_eq!(names(&p), ["A2"]);
    }

    #[test]
    fn reconnected_device_is_listed_once_and_survives_old_leave() {
        let mut p = Presence::default();
        p.replace(&json!({ "a": metas(&[("1", "A")]) }));
        p.apply(&json!({ "joins": { "a": metas(&[("2", "A")]) }, "leaves": {} }));
        assert_eq!(names(&p), ["A"]);
        p.apply(&json!({ "joins": {}, "leaves": { "a": metas(&[("1", "A")]) } }));
        assert_eq!(names(&p), ["A"], "вышло только прежнее соединение");
    }

    #[test]
    fn refusals_are_classified() {
        let reply = |reason: &str| {
            json!({ "topic": TOPIC, "event": "phx_reply", "ref": "1",
                    "payload": { "status": "error", "response": { "reason": reason } } })
            .to_string()
        };
        let end = |reason: &str| match parse(&reply(reason), TOPIC) {
            Incoming::Ended(end) => end,
            other => panic!("{other:?}"),
        };
        let denied = "Unauthorized: You do not have permissions to read from this Channel topic: devices:u1";
        assert!(matches!(end(denied), End::Denied(_)));
        assert!(matches!(end("InvalidJWTToken: Token has expired 10 seconds ago"), End::BadToken(_)));
        assert!(matches!(end("ConnectionRateLimitReached: Too many connected users"), End::Lost(_)));
        assert_eq!(parse("не json", TOPIC), Incoming::Other);
        assert_eq!(parse(r#"{"topic":"realtime:other","event":"phx_close","payload":{}}"#, TOPIC), Incoming::Other);
    }

    #[test]
    fn change_signal_is_recognised_and_newer_format_ignored() {
        let frame = |event: &str, v: Value| {
            json!({ "topic": TOPIC, "event": "broadcast", "payload": { "type": "broadcast", "event": event, "payload": { "v": v, "from": "x" } } })
                .to_string()
        };
        assert_eq!(parse(&frame("changed", json!(1)), TOPIC), Incoming::Changed);
        assert_eq!(parse(&frame("changed", json!(2)), TOPIC), Incoming::Other);
        assert_eq!(parse(&frame("state", json!(1)), TOPIC), Incoming::Other, "без статуса");
        assert_eq!(parse(&frame("ask", json!(1)), TOPIC), Incoming::Ask);
        assert_eq!(parse(&frame("command", json!(1)), TOPIC), Incoming::Other, "без адресата");
    }

    #[test]
    fn queue_messages_match_the_agreed_format() {
        let wrap = |event: &str, payload: Value| {
            json!({ "topic": TOPIC, "event": "broadcast", "payload": broadcast_payload(event, "phone", payload) }).to_string()
        };
        assert_eq!(
            parse(&wrap("queue_ask", json!({ "to": "pc", "id": "7" })), TOPIC),
            Incoming::QueueAsk { from: "phone".into(), to: "pc".into(), id: "7".into() }
        );
        let queue = SharedQueue {
            to: "pc".into(),
            id: "7".into(),
            index: 0,
            position_ms: 61_500,
            repeat: Some("all".into()),
            wave: vec![0],
            tracks: vec![SharedTrack { title: "Т".into(), artist: "И".into(), ..Default::default() }],
        };
        let sent = serde_json::to_value(&queue).unwrap();
        assert_eq!(sent["tracks"][0], json!({ "title": "Т", "artist": "И" }), "пустые поля не едут");
        assert_eq!(sent["wave"], json!([0]));
        let mut old = sent.clone();
        old.as_object_mut().unwrap().remove("wave");
        assert!(matches!(parse(&wrap("queue", old), TOPIC), Incoming::Queue { queue, .. } if queue.wave.is_empty()), "прежняя версия");
        assert_eq!(parse(&wrap("queue", sent), TOPIC), Incoming::Queue { from: "phone".into(), queue });
        assert_eq!(parse(&wrap("queue", json!({ "to": "pc", "id": "7" })), TOPIC), Incoming::Other);
    }

    #[test]
    fn room_messages_match_the_agreed_format() {
        let wrap = |event: &str, payload: Value| {
            json!({ "topic": TOPIC, "event": "broadcast", "payload": broadcast_payload(event, "a", payload) }).to_string()
        };
        let track = SharedTrack { title: "Т".into(), artist: "И".into(), ..Default::default() };
        let info = RoomInfo { everyone: true, next: vec![track.clone()], closed: false };
        assert_eq!(parse(&wrap("room", serde_json::to_value(&info).unwrap()), TOPIC), Incoming::Room { from: "a".into(), info });
        assert_eq!(parse(&wrap("room", json!({})), TOPIC), Incoming::Room { from: "a".into(), info: RoomInfo::default() });
        let s = Suggestion { to: "pc".into(), track, play: true };
        assert_eq!(parse(&wrap("suggest", serde_json::to_value(&s).unwrap()), TOPIC), Incoming::Suggest(s));
        assert_eq!(parse(&wrap("suggest", json!({ "to": "pc" })), TOPIC), Incoming::Other);
        // Ведущий виден в Presence; у остальных поля нет.
        let host = Device { host: true, ..me() };
        assert_eq!(track_payload(&host)["payload"]["host"], true);
        assert!(track_payload(&me())["payload"].get("host").is_none());
        assert!(device("x", &json!({ "name": "А", "host": true })).host);
    }

    #[test]
    fn commands_match_the_agreed_format() {
        let wrap = |payload: Value| {
            json!({ "topic": TOPIC, "event": "broadcast", "payload": broadcast_payload("command", "phone", payload) }).to_string()
        };
        let seek = RemoteCommand { to: "pc".into(), id: "1".into(), action: RemoteAction::Seek { position_ms: 90_000 } };
        let sent = serde_json::to_value(&seek).unwrap();
        assert_eq!(sent, json!({ "to": "pc", "id": "1", "name": "seek", "position_ms": 90_000 }));
        assert_eq!(parse(&wrap(sent), TOPIC), Incoming::Command(seek));
        for (name, action) in [("play", RemoteAction::Play), ("pause", RemoteAction::Pause), ("next", RemoteAction::Next), ("previous", RemoteAction::Previous), ("take", RemoteAction::Take)] {
            let got = parse(&wrap(json!({ "to": "pc", "id": "2", "name": name, "new": 1 })), TOPIC);
            assert_eq!(got, Incoming::Command(RemoteCommand { to: "pc".into(), id: "2".into(), action }));
        }
        // Целое вместо дробного и незнакомая команда.
        let Incoming::Command(c) = parse(&wrap(json!({ "to": "pc", "id": "3", "name": "volume", "volume": 1 })), TOPIC) else { panic!() };
        assert_eq!(c.action, RemoteAction::Volume { volume: 1.0 });
        assert_eq!(parse(&wrap(json!({ "to": "pc", "id": "4", "name": "dance" })), TOPIC), Incoming::Other);
    }

    #[test]
    fn state_survives_the_trip_and_tolerates_unknown_fields() {
        let state = PlaybackState {
            seq: 5,
            status: SharedStatus::Playing,
            position_ms: 61_500,
            speed: 1.25,
            volume: Some(0.8),
            active_ms: Some(61_600),
            track: Some(SharedTrack { title: "Т".into(), artist: "И".into(), duration_ms: Some(215_000), ..Default::default() }),
        };
        let wrap = |payload: Value| {
            json!({ "topic": TOPIC, "event": "broadcast", "payload": broadcast_payload("state", "phone", payload) }).to_string()
        };
        let got = parse(&wrap(serde_json::to_value(&state).unwrap()), TOPIC);
        assert_eq!(got, Incoming::Playback { from: "phone".into(), state });
        // Самое короткое сообщение и поля из будущего.
        let short = wrap(json!({ "seq": 1, "status": "stopped", "mood": "ok", "track": null }));
        let Incoming::Playback { state, .. } = parse(&short, TOPIC) else { panic!() };
        assert_eq!((state.status, state.speed, state.track), (SharedStatus::Stopped, 1.0, None));
        assert_eq!(parse(&wrap(json!({ "seq": 1, "status": "flying" })), TOPIC), Incoming::Other);
    }

    /// Сервер на одно соединение: проверяет вход и отвечает списком устройств.
    #[test]
    fn link_joins_tracks_renews_token_and_leaves() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let config = Config::new(&format!("http://{}", listener.local_addr().unwrap()), "k");
        let (seen_tx, seen) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            while let Ok(msg) = ws.read() {
                let Message::Text(text) = msg else { continue };
                let v: Value = serde_json::from_str(&text).unwrap();
                if v["event"] == "phx_join" {
                    for reply in [
                        json!({ "topic": TOPIC, "event": "phx_reply", "ref": "1", "payload": { "status": "ok", "response": {} } }),
                        json!({ "topic": TOPIC, "event": "presence_state", "payload": { "phone": metas(&[("1", "Pixel")]) } }),
                    ] {
                        ws.send(Message::text(reply.to_string())).unwrap();
                    }
                }
                seen_tx.send(v).unwrap();
            }
        });
        let (tx, rx) = mpsc::channel();
        let link = DeviceLink::start(config, "u1".into(), "t1".into(), me(), move |e| {
            let _ = tx.send(e);
        })
        .unwrap();
        let wait = Duration::from_secs(5);
        let join = seen.recv_timeout(wait).unwrap();
        assert_eq!((join["topic"].as_str(), join["payload"]["access_token"].as_str()), (Some(TOPIC), Some("t1")));
        assert_eq!(join["payload"]["config"]["private"], true);
        assert_eq!(join["payload"]["config"]["presence"]["key"], "pc");
        assert_eq!(rx.recv_timeout(wait).unwrap(), LinkEvent::Online);
        let LinkEvent::Devices(list) = rx.recv_timeout(wait).unwrap() else { panic!("ждали список") };
        assert_eq!((list.len(), list[0].id.as_str(), list[0].name.as_str()), (1, "phone", "Pixel"));
        let track = seen.recv_timeout(wait).unwrap();
        assert_eq!((track["event"].as_str(), track["payload"]["payload"]["name"].as_str()), (Some("presence"), Some("ПК")));

        // Команда будит спящий поток, а не ждёт пульса.
        link.set_token("t2".into());
        let renewed = seen.recv_timeout(wait).unwrap();
        assert_eq!((renewed["event"].as_str(), renewed["payload"]["access_token"].as_str()), (Some("access_token"), Some("t2")));
        link.announce_change();
        let signal = seen.recv_timeout(wait).unwrap();
        assert_eq!((signal["event"].as_str(), signal["payload"]["event"].as_str()), (Some("broadcast"), Some("changed")));
        assert_eq!(signal["payload"]["payload"], json!({ "v": 1, "from": "pc" }));
        drop(link);
        server.join().unwrap();
        assert!(rx.recv_timeout(wait).is_err(), "остановка — не обрыв связи");
    }

    /// Настоящий сервер, открытый канал с публичным ключом: TLS, вход, Presence двух устройств и уход.
    /// Запуск вручную: `cargo test -p cloud live_server -- --ignored --nocapture`.
    #[test]
    #[ignore = "нужен интернет"]
    fn live_server_speaks_this_protocol() {
        let config = Config::from_env();
        let topic = "realtime:zerodb-protocol-check";
        let open = |key: &str| {
            let mut poll = Poll::new().unwrap();
            let mut ws = connect(&config, &mut poll).unwrap();
            let mut join = join_frame(topic, "", key);
            join["payload"]["config"]["private"] = json!(false);
            join["payload"].as_object_mut().unwrap().remove("access_token");
            send(&mut ws, &join).unwrap();
            (ws, poll, Presence::default(), Device { id: key.into(), name: key.into(), ..me() })
        };
        let pump = |c: &mut (Socket, Poll, Presence, Device), want: usize| {
            let began = Instant::now();
            let mut events = Events::with_capacity(8);
            while began.elapsed() < Duration::from_secs(20) {
                loop {
                    let text = match c.0.read() {
                        Ok(Message::Text(t)) => t,
                        Ok(_) => continue,
                        Err(tungstenite::Error::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => panic!("{e}"),
                    };
                    println!("{} ← {text}", c.3.id);
                    match parse(&text, topic) {
                        Incoming::Joined => {
                            send(&mut c.0, &channel_frame(topic, "presence", track_payload(&c.3), &mut 2)).unwrap();
                        }
                        Incoming::State(v) => c.2.replace(&v),
                        Incoming::Diff(v) => c.2.apply(&v),
                        Incoming::Ended(end) => panic!("{end:?}"),
                        _ => {}
                    }
                }
                if c.2.devices().len() == want {
                    return began.elapsed();
                }
                c.1.poll(&mut events, Some(Duration::from_millis(200))).unwrap();
            }
            panic!("в сети {:?}, ждали {want}", c.2.devices());
        };
        let mut a = open("a");
        pump(&mut a, 1);
        let mut b = open("b");
        pump(&mut b, 2);
        println!("a увидел b через {:?}", pump(&mut a, 2));
        drop(b);
        println!("a заметил уход b через {:?}", pump(&mut a, 1));
    }
}
