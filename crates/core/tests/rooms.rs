//! Комнаты «Слушать вместе» целиком: два ядра с разными аккаунтами и сервер каналов на 127.0.0.1.
//! Сервер для проверки в окнах программы: `cargo test -p phono-core --test rooms serve -- --ignored`, затем две копии с
//! `ZERODB_SUPABASE_URL=http://127.0.0.1:47900`; почта и пароль — любые.

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use core_model::*;
use phono_core::{
    ConfigSourceBuilder, CoreConfig, CoreHandle, DownloadDeps, HttpSource, MemoryCredentials, PlayerEvent, PlayerPort, SourcesOptions,
    spawn_with_sources,
};
use serde_json::{Value, json};
use tungstenite::Message;

// ---------------------------------------------------------------- сервер

struct Peer {
    topic: String,
    key: String,
    id: usize,
    meta: Option<Value>,
    tx: Sender<Value>,
}

type Hub = Arc<Mutex<Vec<Peer>>>;

fn serve(listener: TcpListener) {
    let hub = Hub::default();
    for (id, stream) in listener.incoming().flatten().enumerate() {
        let hub = Arc::clone(&hub);
        std::thread::spawn(move || {
            let mut head = [0u8; 16];
            let n = stream.peek(&mut head).unwrap_or(0);
            if head[..n].starts_with(b"GET /realtime") {
                channel(stream, &hub, id);
                let mut peers = hub.lock().unwrap();
                let Some(at) = peers.iter().position(|p| p.id == id) else { return };
                let gone = peers.remove(at);
                if let Some(meta) = gone.meta {
                    let leaves = json!({ gone.key: { "metas": [meta] } });
                    tell(&peers, &gone.topic, id, "presence_diff", &json!({ "joins": {}, "leaves": leaves }));
                }
            } else {
                rest(stream);
            }
        });
    }
}

fn tell(peers: &[Peer], topic: &str, except: usize, event: &str, payload: &Value) {
    for p in peers.iter().filter(|p| p.topic == topic && p.id != except) {
        let _ = p.tx.send(json!({ "topic": topic, "event": event, "payload": payload }));
    }
}

fn channel(stream: TcpStream, hub: &Hub, id: usize) {
    let Ok(mut ws) = tungstenite::accept(stream) else { return };
    let _ = ws.get_ref().set_read_timeout(Some(Duration::from_millis(10)));
    let (tx, rx) = mpsc::channel::<Value>();
    loop {
        for v in rx.try_iter() {
            if ws.send(Message::text(v.to_string())).is_err() {
                return;
            }
        }
        let text = match ws.read() {
            Ok(Message::Text(text)) => text,
            Ok(_) => continue,
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
            Err(_) => return,
        };
        let v: Value = serde_json::from_str(&text).unwrap();
        let topic = v["topic"].as_str().unwrap().to_owned();
        let ok = json!({ "topic": topic, "event": "phx_reply", "ref": v["ref"], "payload": { "status": "ok", "response": {} } });
        let mut peers = hub.lock().unwrap();
        match v["event"].as_str().unwrap() {
            "phx_join" => {
                let key = v["payload"]["config"]["presence"]["key"].as_str().unwrap().to_owned();
                let _ = tx.send(ok);
                let state: serde_json::Map<String, Value> = peers
                    .iter()
                    .filter(|p| p.topic == topic)
                    .filter_map(|p| Some((p.key.clone(), json!({ "metas": [p.meta.clone()?] }))))
                    .collect();
                let _ = tx.send(json!({ "topic": topic, "event": "presence_state", "payload": state }));
                peers.push(Peer { topic, key, id, meta: None, tx: tx.clone() });
            }
            "presence" => {
                let mut meta = v["payload"]["payload"].clone();
                meta["phx_ref"] = json!(id.to_string());
                let Some(me) = peers.iter_mut().find(|p| p.id == id) else { continue };
                me.meta = Some(meta.clone());
                let joins = json!({ me.key.clone(): { "metas": [meta] } });
                tell(&peers, &topic, usize::MAX, "presence_diff", &json!({ "joins": joins, "leaves": {} }));
            }
            "broadcast" => tell(&peers, &topic, id, "broadcast", &v["payload"]),
            _ => {
                let _ = tx.send(ok);
            }
        }
    }
}

/// Вход по любой почте: аккаунт — сама почта. Остальные запросы — пустой ответ.
fn rest(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut req = Vec::new();
    let mut buf = [0u8; 4096];
    let body = loop {
        let Ok(n) = stream.read(&mut buf) else { return };
        if n == 0 {
            return;
        }
        req.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&req).into_owned();
        let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
        let len = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:")?.trim().parse().ok()).unwrap_or(0);
        if body.len() >= len {
            break body.to_owned();
        }
    };
    let asked: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    let email = asked["email"].as_str().or(asked["refresh_token"].as_str()).unwrap_or("");
    let answer = if req.starts_with(b"POST /auth/v1/token") {
        let name = email.split('@').next();
        json!({ "access_token": format!("t-{email}"), "refresh_token": email, "expires_in": 36000,
                "user": { "id": email, "email": email, "user_metadata": { "name": name } } })
    } else {
        json!([])
    };
    let answer = answer.to_string();
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
        answer.len()
    );
}

#[test]
#[ignore = "сервер для проверки в окнах, работает 30 минут"]
fn serve_for_windows() {
    std::thread::spawn(|| serve(TcpListener::bind("127.0.0.1:47900").unwrap()));
    std::thread::sleep(Duration::from_secs(30 * 60));
}

// ---------------------------------------------------------------- плеер и ядро

type Sink = Arc<OnceLock<Box<dyn Fn(PlayerEvent) + Send + Sync>>>;

/// Отвечает событиями, как движок; звука нет.
struct FakePlayer {
    log: Arc<Mutex<Vec<String>>>,
    sink: Sink,
    seq: u64,
    open: u64,
    position: u64,
}

impl FakePlayer {
    fn note(&self, line: String) {
        self.log.lock().unwrap().push(line);
    }
    fn tell(&self, e: PlayerEvent) {
        if let Some(sink) = self.sink.get() {
            sink(e);
        }
    }
}

impl PlayerPort for FakePlayer {
    fn open(&mut self, path: &Path) -> anyhow::Result<u64> {
        self.note(format!("open {}", path.file_stem().unwrap().to_string_lossy()));
        self.seq += 1;
        self.open = self.seq;
        self.position = 0;
        Ok(self.seq)
    }
    fn play(&mut self) -> anyhow::Result<()> {
        self.note("play".into());
        self.tell(PlayerEvent::Playing { seq: self.open, position_ms: self.position, duration_ms: Some(60_000) });
        Ok(())
    }
    fn pause(&mut self) -> anyhow::Result<()> {
        self.note("pause".into());
        self.tell(PlayerEvent::Paused { seq: self.open, position_ms: self.position, no_device: false });
        Ok(())
    }
    fn stop(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn seek(&mut self, position_ms: u64) -> anyhow::Result<()> {
        self.note("seek".into());
        self.position = position_ms;
        Ok(())
    }
    fn set_volume(&mut self, _: f32) {}
    fn set_muted(&mut self, _: bool) {}
    fn preload(&mut self, _: &Path, _: f32, _: u32) -> anyhow::Result<u64> {
        self.seq += 1;
        Ok(self.seq)
    }
}

/// 60 с тишины, 8 кГц, 8 бит.
fn write_wav(path: &Path) {
    let len = 480_000u32;
    let mut b = Vec::with_capacity(44 + len as usize);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + len).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    for v in [1u16, 1] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    for v in [8_000u32, 8_000] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    for v in [1u16, 8] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b.extend_from_slice(b"data");
    b.extend_from_slice(&len.to_le_bytes());
    b.resize(44 + len as usize, 128);
    std::fs::write(path, b).unwrap();
}

struct User {
    core: CoreHandle,
    rx: Receiver<CoreEvent>,
    log: Arc<Mutex<Vec<String>>>,
    playback: Option<PlaybackSnapshot>,
    queue: Vec<QueueRow>,
    room: RoomStatus,
    errors: Vec<String>,
    _dir: tempfile::TempDir,
}

impl User {
    fn new(name: &str, files: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let music = dir.path().join("music");
        std::fs::create_dir_all(&music).unwrap();
        for f in files {
            write_wav(&music.join(format!("{f}.wav")));
        }
        let (tx, rx) = mpsc::channel();
        let (log, sink) = (Arc::new(Mutex::new(Vec::new())), Sink::default());
        let player = FakePlayer { log: Arc::clone(&log), sink: Arc::clone(&sink), seq: 0, open: 0, position: 0 };
        let options = SourcesOptions {
            credentials: Arc::new(MemoryCredentials::default()),
            builder: Arc::new(ConfigSourceBuilder),
            search_timeout: Duration::from_secs(1),
            sync_api: Some(Arc::new(cloud::MemoryServer::default())),
            mix_catalog: None,
        };
        let config = CoreConfig { db_path: dir.path().join("library.db"), covers_dir: dir.path().join("cache").join("covers") };
        let events = Box::new(move |e| {
            let _ = tx.send(e);
        });
        let (core, _) =
            spawn_with_sources(config, Box::new(player), events, Box::new(HttpSource::new()), DownloadDeps::system(), options).unwrap();
        let _ = sink.set(Box::new(core.player_sink()));
        let user = User { core, rx, log, playback: None, queue: Vec::new(), room: RoomStatus::default(), errors: Vec::new(), _dir: dir };
        user.core.send(UiCommand::SetOnlineMetadata { enabled: false });
        user.core.send(UiCommand::Library(LibraryCommand::AddRoot { path: music.to_string_lossy().into_owned() }));
        loop {
            if let CoreEvent::Library(LibraryEvent::ScanProgress { done: true, .. }) = user.rx.recv_timeout(Duration::from_secs(10)).unwrap() {
                break;
            }
        }
        user.core.send(UiCommand::Account(AccountCommand::SignIn { email: format!("{name}@test.local"), password: "secret-1".into() }));
        loop {
            if let CoreEvent::Account(s) = user.rx.recv_timeout(Duration::from_secs(10)).unwrap()
                && s.email.is_some()
                && !s.busy
            {
                break;
            }
        }
        user
    }

    fn note(&mut self, e: CoreEvent) {
        match e {
            CoreEvent::PlaybackUpdated(p) => self.playback = Some(p),
            CoreEvent::FullSnapshot { playback, queue, .. } => {
                self.playback = Some(playback);
                self.queue = queue;
            }
            CoreEvent::QueueDelta { ops, .. } => {
                for op in ops {
                    if let QueueDeltaOp::Reset(rows) = op {
                        self.queue = rows;
                    }
                }
            }
            CoreEvent::Room(s) => self.room = s,
            CoreEvent::Error { message } => self.errors.push(message),
            _ => {}
        }
    }

    fn until(&mut self, what: &str, ready: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready(self) {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(e) => self.note(e),
                Err(_) => panic!(
                    "не дождались: {what}; играет {:?}, очередь {:?}, комната {:?}, ошибки {:?}, плеер {:?}",
                    self.playback.as_ref().map(|p| (p.status, p.position_ms)),
                    self.titles(),
                    self.room,
                    self.errors,
                    self.log.lock().unwrap()
                ),
            }
        }
    }

    fn titles(&self) -> Vec<&str> {
        self.queue.iter().map(|r| r.title.as_str()).collect()
    }

    fn plays(&self, title: &str) -> bool {
        self.is(title, PlaybackStatus::Playing)
    }

    fn is(&self, title: &str, status: PlaybackStatus) -> bool {
        self.playback.as_ref().is_some_and(|p| {
            p.status == status && self.queue.iter().any(|r| Some(r.entry_id) == p.active_entry_id && r.title == title)
        })
    }

    /// Все события, что уже пришли.
    fn settle(&mut self, wait: Duration) {
        let deadline = Instant::now() + wait;
        while let Ok(e) = self.rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            self.note(e);
        }
    }

    fn play_files(&self, first: i64, rest: &[i64]) {
        self.core.send(UiCommand::PlayRecording { recording_id: RecordingId(first), candidate_id: None, enqueue_mode: EnqueueMode::PlayNow });
        let recording_ids = rest.iter().map(|id| RecordingId(*id)).collect();
        self.core.send(UiCommand::EnqueueRecordings { recording_ids, mode: EnqueueMode::AppendEnd });
    }

    /// Номер записи по названию: порядок сканирования папки не задан.
    fn id(&mut self, title: &str) -> i64 {
        self.core.send(UiCommand::Library(LibraryCommand::ListTracks { offset: 0, limit: 100 }));
        loop {
            let e = self.rx.recv_timeout(Duration::from_secs(10)).unwrap();
            if let CoreEvent::Library(LibraryEvent::Tracks { rows, .. }) = &e
                && let Some(r) = rows.iter().find(|r| r.title == title)
            {
                return r.recording_id.0;
            }
            self.note(e);
        }
    }

    fn opened(&self, title: &str) -> usize {
        self.log.lock().unwrap().iter().filter(|l| **l == format!("open {title}")).count()
    }
}

#[test]
fn two_accounts_listen_together() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    // SAFETY: других потоков, читающих окружение, ещё нет — ядра запускаются ниже.
    unsafe { std::env::set_var("ZERODB_SUPABASE_URL", format!("http://{}", listener.local_addr().unwrap())) };
    std::thread::spawn(move || serve(listener));

    let mut host = User::new("anna", &["one", "two", "three", "rare"]);
    let mut guest = User::new("boris", &["one", "two", "three", "mine"]);
    let (one, two) = (host.id("one"), host.id("two"));
    let (mine, three) = (guest.id("mine"), guest.id("three"));

    // У гостя своя музыка.
    guest.play_files(mine, &[]);
    guest.until("своя музыка гостя", |u| u.plays("mine"));
    host.play_files(one, &[two]);
    host.until("музыка ведущего", |u| u.plays("one"));

    host.core.send(UiCommand::Room(RoomCommand::Create));
    host.until("комната", |u| u.room.online && u.room.members.len() == 1);
    assert!(host.room.hosting && host.room.everyone);

    guest.core.send(UiCommand::Room(RoomCommand::Join { code: room_link(&host.room.code) }));
    guest.until("трек ведущего у гостя", |u| u.plays("one"));
    guest.until("очередь ведущего и двое в комнате", |u| u.titles() == ["one", "two"] && u.room.members.len() == 2);
    let names: Vec<_> = guest.room.members.iter().map(|m| (m.name.as_str(), m.host, m.this)).collect();
    assert_eq!(names, [("anna", true, false), ("boris", false, true)]);

    // Перемотка ведущего: гость там же.
    host.core.send(UiCommand::Seek { position_ms: 30_000 });
    guest.until("место ведущего", |u| u.playback.as_ref().is_some_and(|p| p.position_ms.abs_diff(30_000) < 1_500));

    // Пауза и продолжение от гостя действуют на всех.
    guest.core.send(UiCommand::Pause);
    host.until("пауза у ведущего", |u| u.is("one", PlaybackStatus::Paused));
    guest.until("пауза у гостя", |u| u.is("one", PlaybackStatus::Paused));
    guest.core.send(UiCommand::Resume);
    host.until("ведущий продолжил", |u| u.plays("one"));
    guest.until("гость продолжил", |u| u.plays("one"));

    // Следующий трек и предложенный гостем.
    guest.core.send(UiCommand::NextTrack);
    host.until("следующий у ведущего", |u| u.plays("two"));
    guest.until("следующий у гостя", |u| u.plays("two"));
    guest.core.send(UiCommand::PlayRecording { recording_id: RecordingId(three), candidate_id: None, enqueue_mode: EnqueueMode::PlayNow });
    host.until("предложенный трек у ведущего", |u| u.plays("three"));
    guest.until("предложенный трек у гостя", |u| u.plays("three"));
    assert_eq!((guest.opened("two"), guest.opened("three")), (1, 1), "ничего не включалось дважды");

    // Трека нет ни у гостя, ни в сети: он молчит, а не доигрывает прежний, и подхватывает следующий.
    let rare = host.id("rare");
    host.play_files(rare, &[]);
    host.until("редкий трек", |u| u.plays("rare"));
    guest.until("тишина у гостя", |u| u.playback.as_ref().is_some_and(|p| p.status == PlaybackStatus::Stopped) && u.errors.len() == 1);
    guest.errors.clear();
    guest.core.send(UiCommand::PlayRecording { recording_id: RecordingId(three), candidate_id: None, enqueue_mode: EnqueueMode::PlayNow });
    guest.until("снова вместе", |u| u.plays("three"));
    host.until("снова вместе у ведущего", |u| u.plays("three"));

    // Управляет только ведущий: пауза гостя — только у него.
    host.core.send(UiCommand::Room(RoomCommand::SetEveryone { on: false }));
    guest.until("запрет", |u| !u.room.everyone);
    guest.core.send(UiCommand::NextTrack);
    guest.until("объяснение", |u| !u.errors.is_empty());
    guest.core.send(UiCommand::Pause);
    guest.until("пауза только у гостя", |u| u.is("three", PlaybackStatus::Paused));
    host.settle(Duration::from_millis(500));
    guest.settle(Duration::from_millis(1_500));
    assert!(host.plays("three") && guest.is("three", PlaybackStatus::Paused), "гостя не включает само");
    guest.core.send(UiCommand::Resume);
    guest.until("гость догнал", |u| u.plays("three"));

    // Ведущий закрыл комнату: у гостя снова своя очередь.
    host.core.send(UiCommand::Room(RoomCommand::Leave));
    guest.until("своя очередь", |u| u.room.code.is_empty() && u.titles() == ["mine"]);
    assert!(guest.is("mine", PlaybackStatus::Stopped));
    host.settle(Duration::from_millis(300));
    assert!(host.plays("three"), "ведущий слушает дальше");

    for u in [host, guest] {
        u.core.send(UiCommand::Shutdown);
    }
}
