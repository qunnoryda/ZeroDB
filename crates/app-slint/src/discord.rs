//! Discord Rich Presence: «Слушает …» в профиле Discord.
//!
//! Свой маленький клиент локального IPC Discord (именованный канал `\\.\pipe\discord-ipc-N`):
//! рукопожатие с ID приложения и `SET_ACTIVITY`. Работает в отдельном потоке; если Discord не
//! запущен, раз в 20 с пробует подключиться снова. Discord принимает не больше 5 обновлений за
//! 20 с, поэтому изменения копятся и отправляются не чаще раза в `MIN_INTERVAL`.
//!
//! Пока что-то играет, статус повторяется раз в `HEARTBEAT`: Discord иногда теряет статус,
//! присланный сразу после подключения (например, пока сам ещё загружается), а так он
//! восстанавливается сам. Ответ Discord ждём не дольше `READ_TIMEOUT`, иначе переподключаемся.
//!
//! Обложка: Discord показывает только картинку по ссылке https, а обложки у нас — файлы на диске.
//! Поэтому ссылку на обложку ищем в Deezer, затем в iTunes (если разрешены сетевые метаданные).

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use core_model::i18n::tr;

/// ID приложения «ZeroDB» в Discord Developer Portal. Пустой — Rich Presence недоступен.
/// Для проверки можно задать свой через переменную окружения `ZERODB_DISCORD_CLIENT_ID`.
const CLIENT_ID: &str = "1579987821387718820";
const MIN_INTERVAL: Duration = Duration::from_secs(4);
const RECONNECT_EVERY: Duration = Duration::from_secs(20);
const HEARTBEAT: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Расхождение позиции, после которого время в Discord обновляется (перемотка).
const JUMP_MS: i64 = 3_000;

const OP_HANDSHAKE: u32 = 0;
const OP_FRAME: u32 = 1;
const OP_CLOSE: u32 = 2;

/// Что сейчас играет (для Discord).
#[derive(Clone, Debug, PartialEq)]
pub struct NowPlaying {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub playing: bool,
    pub position_ms: u64,
    pub duration_ms: Option<u64>,
    pub speed: f32,
    /// Можно искать обложку в Deezer и iTunes (включены сетевые метаданные).
    pub cover_lookup: bool,
}

impl NowPlaying {
    /// Тот же трек и состояние, а позиция идёт, как и ожидалось — обновлять Discord незачем.
    fn same_as(&self, old: &NowPlaying, elapsed: Duration) -> bool {
        if self.title != old.title || self.artist != old.artist || self.album != old.album || self.playing != old.playing {
            return false;
        }
        if (self.speed - old.speed).abs() > 0.01 || self.cover_lookup != old.cover_lookup {
            return false;
        }
        let expected = if old.playing {
            old.position_ms as i64 + (elapsed.as_millis() as f64 * f64::from(old.speed)) as i64
        } else {
            old.position_ms as i64
        };
        (self.position_ms as i64 - expected).abs() < JUMP_MS
    }
}

fn client_id() -> Option<String> {
    let id = std::env::var("ZERODB_DISCORD_CLIENT_ID").ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| CLIENT_ID.to_owned());
    let id = id.trim().to_owned();
    (!id.is_empty() && id.chars().all(|c| c.is_ascii_digit())).then_some(id)
}

/// Можно ли вообще показывать статус (есть ID приложения).
pub fn available() -> bool {
    client_id().is_some()
}

enum Msg {
    Set(Option<NowPlaying>),
    Stop,
}

/// Связь с потоком Rich Presence. `None` из `update` — убрать статус.
pub struct Presence {
    tx: Sender<Msg>,
    last: Option<(NowPlaying, Instant)>,
    has_sent: bool,
}

impl Presence {
    pub fn start() -> Option<Self> {
        let id = client_id()?;
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new().name("discord-presence".into()).spawn(move || worker(&id, &rx)).ok()?;
        Some(Self { tx, last: None, has_sent: false })
    }

    /// Новое состояние; одинаковые подряд отсекаются здесь же.
    pub fn update(&mut self, now: Option<NowPlaying>) {
        match (&now, &self.last) {
            (Some(n), Some((old, at))) if n.same_as(old, at.elapsed()) => return,
            (None, None) if self.has_sent => return,
            _ => {}
        }
        self.last = now.clone().map(|n| (n, Instant::now()));
        self.has_sent = true;
        let _ = self.tx.send(Msg::Set(now));
    }
}

impl Drop for Presence {
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Stop);
    }
}

fn worker(client_id: &str, rx: &Receiver<Msg>) {
    let mut conn: Option<Conn> = None;
    let mut covers = CoverFinder::default();
    let mut wanted: Option<NowPlaying> = None;
    // состояние ещё не отправлено (с моментом, когда оно стало известно)
    let mut dirty = false;
    let mut wanted_at = Instant::now();
    let mut last_sent: Option<Instant> = None;
    let mut last_attempt: Option<Instant> = None;
    loop {
        let since_sent = last_sent.map_or(Duration::MAX, |t| t.elapsed());
        let reconnect_in = last_attempt.map_or(Duration::ZERO, |t| RECONNECT_EVERY.saturating_sub(t.elapsed()));
        let wait = if !dirty {
            // нечего слать: ждём перемен, а пока играет — повтора статуса
            if wanted.is_some() { HEARTBEAT.saturating_sub(since_sent).max(Duration::from_millis(50)) } else { Duration::from_secs(3600) }
        } else if conn.is_none() && wanted.is_some() && !reconnect_in.is_zero() {
            reconnect_in
        } else {
            MIN_INTERVAL.saturating_sub(since_sent).max(Duration::from_millis(50))
        };
        match rx.recv_timeout(wait) {
            Ok(Msg::Set(now)) => {
                wanted = now;
                wanted_at = Instant::now();
                dirty = true;
                continue; // сначала соберём всё, что пришло подряд
            }
            Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if !dirty && wanted.is_some() && last_sent.is_some_and(|t| t.elapsed() >= HEARTBEAT) {
            dirty = true;
        }
        if !dirty || last_sent.is_some_and(|t| t.elapsed() < MIN_INTERVAL) {
            continue;
        }
        if conn.is_none() {
            // без музыки подключаться незачем; с музыкой — не чаще раза в RECONNECT_EVERY
            if wanted.is_none() {
                dirty = false;
                continue;
            }
            if last_attempt.is_some_and(|t| t.elapsed() < RECONNECT_EVERY) {
                continue;
            }
            last_attempt = Some(Instant::now());
            conn = Conn::open(client_id);
            if conn.is_none() {
                log::info!("Discord не найден или не ответил, попробуем через {} с", RECONNECT_EVERY.as_secs());
                continue;
            }
        }
        let activity = wanted.as_ref().map(|n| {
            let cover = covers.find(n);
            activity_json(n, wanted_at, cover.as_deref())
        });
        let result = conn.as_mut().map(|c| c.set_activity(activity));
        last_sent = Some(Instant::now());
        match result {
            Some(Ok(true)) => dirty = false,
            // Discord отказал: повторим не сразу, а при следующем повторе статуса
            Some(Ok(false)) => dirty = false,
            _ => {
                log::info!("Discord: соединение потеряно, переподключимся");
                conn = None;
                last_sent = None;
            }
        }
    }
    if let Some(mut c) = conn {
        let _ = c.set_activity(None);
        let _ = c.write(OP_CLOSE, &serde_json::json!({}));
    }
}

/// Ссылки на обложки для Discord: Deezer, затем iTunes; ответ (и «не нашли») запоминается.
#[derive(Default)]
struct CoverFinder {
    http: Option<metadata::http::Http>,
    found: HashMap<(String, String), Option<String>>,
}

impl CoverFinder {
    fn find(&mut self, n: &NowPlaying) -> Option<String> {
        if !n.cover_lookup || n.title.trim().is_empty() || n.artist.trim().is_empty() {
            return None;
        }
        let key = (n.artist.clone(), n.title.clone());
        if let Some(hit) = self.found.get(&key) {
            return hit.clone();
        }
        let http = self.http.get_or_insert_with(metadata::http::Http::new).clone();
        let hit = deezer_cover(&http, n).or_else(|| itunes_cover(&http, n));
        if self.found.len() > 500 {
            self.found.clear();
        }
        self.found.insert(key, hit.clone());
        hit
    }
}

/// Тот же исполнитель и то же название (без «(Remastered)», регистра и знаков).
fn same_track(title: &str, artist: &str, cand_title: &str, cand_artist: &str) -> bool {
    use metadata::matching::{normalize, strip_version};
    let (a, ca) = (normalize(artist), normalize(cand_artist));
    let (t, ct) = (normalize(&strip_version(title)), normalize(&strip_version(cand_title)));
    !a.is_empty() && !t.is_empty() && (a == ca || ca.contains(&a) || a.contains(&ca)) && (t == ct || ct.starts_with(&t) || t.starts_with(&ct))
}

fn deezer_cover(http: &metadata::http::Http, n: &NowPlaying) -> Option<String> {
    let hits = metadata::deezer::Deezer::new(http.clone()).search_track(&n.title, &n.artist).ok()?;
    hits.into_iter()
        .find(|t| same_track(&n.title, &n.artist, &t.title, &t.artist))
        .and_then(|t| t.cover_big.or(t.cover_xl).or(t.cover_medium))
        .filter(|u| u.starts_with("https://"))
}

fn itunes_cover(http: &metadata::http::Http, n: &NowPlaying) -> Option<String> {
    let hits = metadata::itunes::Itunes::new(http.clone()).search_song(&n.title, &n.artist).ok()?;
    hits.into_iter()
        .find(|t| same_track(&n.title, &n.artist, &t.track_name, &t.artist_name))
        .and_then(|t| t.artwork_600())
        .filter(|u| u.starts_with("https://"))
}

fn unix_ms(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Discord требует у строк длину от 2 до 128 символов.
fn field(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let mut out: String = s.chars().take(128).collect();
    if out.chars().count() < 2 {
        out.push(' ');
    }
    Some(out)
}

fn activity_json(n: &NowPlaying, known_at: Instant, cover_url: Option<&str>) -> serde_json::Value {
    let mut a = serde_json::json!({
        "type": 2, // Listening
        "status_display_type": 2, // в списке друзей — название трека
        "details": field(&n.title).unwrap_or_else(|| tr("Без названия")),
    });
    if let Some(artist) = field(&n.artist) {
        a["state"] = artist.into();
    }
    let mut assets = serde_json::Map::new();
    if let Some(url) = cover_url {
        assets.insert("large_image".into(), url.into());
    }
    if let Some(album) = field(&n.album) {
        assets.insert("large_text".into(), album.into());
    }
    if !assets.is_empty() {
        a["assets"] = assets.into();
    }
    if n.playing {
        // момент «начала» трека с учётом скорости: Discord сам ведёт полосу времени
        let speed = f64::from(n.speed.max(0.1));
        let pos_now = n.position_ms as f64 + known_at.elapsed().as_millis() as f64 * speed;
        let now = unix_ms(SystemTime::now()) as f64;
        let start = now - pos_now / speed;
        let mut ts = serde_json::json!({ "start": start.max(0.0) as u64 });
        if let Some(d) = n.duration_ms.filter(|d| *d > 0) {
            ts["end"] = ((start + d as f64 / speed) as u64).into();
        }
        a["timestamps"] = ts;
    }
    a
}

struct Conn {
    pipe: File,
    nonce: u64,
}

impl Conn {
    fn open(client_id: &str) -> Option<Self> {
        for i in 0..10 {
            let path = format!(r"\\.\pipe\discord-ipc-{i}");
            let Ok(pipe) = OpenOptions::new().read(true).write(true).open(&path) else { continue };
            let mut c = Conn { pipe, nonce: 0 };
            if c.write(OP_HANDSHAKE, &serde_json::json!({ "v": 1, "client_id": client_id })).is_ok()
                && let Ok((op, body)) = c.read()
                && op == OP_FRAME
                && body.get("evt").and_then(|e| e.as_str()) == Some("READY")
            {
                log::info!("Discord: подключились ({path})");
                return Some(c);
            }
        }
        None
    }

    fn write(&mut self, op: u32, body: &serde_json::Value) -> std::io::Result<()> {
        let data = serde_json::to_vec(body)?;
        let mut frame = Vec::with_capacity(8 + data.len());
        frame.extend_from_slice(&op.to_le_bytes());
        frame.extend_from_slice(&(data.len() as u32).to_le_bytes());
        frame.extend_from_slice(&data);
        self.pipe.write_all(&frame)?;
        self.pipe.flush()
    }

    /// Ждёт, пока в канале будет `n` байт, не дольше `READ_TIMEOUT` (обычное чтение канала
    /// блокируется навсегда, если Discord не ответил).
    #[cfg(windows)]
    fn wait_readable(&self, n: usize) -> std::io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Pipes::PeekNamedPipe;
        let deadline = Instant::now() + READ_TIMEOUT;
        loop {
            let mut avail: u32 = 0;
            // SAFETY: дескриптор открытого канала, буфер не передаём — только узнаём, сколько байт ждёт.
            let ok = unsafe {
                PeekNamedPipe(self.pipe.as_raw_handle(), std::ptr::null_mut(), 0, std::ptr::null_mut(), &mut avail, std::ptr::null_mut())
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            if avail as usize >= n {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "Discord не ответил"));
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    #[cfg(not(windows))]
    fn wait_readable(&self, _n: usize) -> std::io::Result<()> {
        Ok(())
    }

    fn read(&mut self) -> std::io::Result<(u32, serde_json::Value)> {
        let mut head = [0u8; 8];
        self.wait_readable(head.len())?;
        self.pipe.read_exact(&mut head)?;
        let op = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
        let len = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
        if len > 1 << 20 {
            return Err(std::io::Error::other("слишком длинный ответ Discord"));
        }
        let mut body = vec![0u8; len];
        self.wait_readable(len)?;
        self.pipe.read_exact(&mut body)?;
        let json = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
        if op == OP_CLOSE {
            return Err(std::io::Error::other("Discord закрыл соединение"));
        }
        Ok((op, json))
    }

    /// `None` — убрать статус. Ответ Discord читаем всегда, иначе канал переполнится.
    /// `Ok(false)` — Discord ответил ошибкой (соединение при этом живо).
    fn set_activity(&mut self, activity: Option<serde_json::Value>) -> std::io::Result<bool> {
        self.nonce += 1;
        let cmd = serde_json::json!({
            "cmd": "SET_ACTIVITY",
            "args": { "pid": std::process::id(), "activity": activity },
            "nonce": self.nonce.to_string(),
        });
        self.write(OP_FRAME, &cmd)?;
        // ответ на нашу команду — с тем же nonce; прочие сообщения Discord пропускаем
        let nonce = self.nonce.to_string();
        loop {
            let (_, reply) = self.read()?;
            if reply.get("nonce").and_then(|v| v.as_str()) != Some(nonce.as_str()) {
                continue;
            }
            if reply.get("evt").and_then(|e| e.as_str()) == Some("ERROR") {
                log::warn!("Discord отклонил статус: {}", reply.get("data").map(|d| d.to_string()).unwrap_or_default());
                return Ok(false);
            }
            return Ok(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn np(pos: u64, playing: bool) -> NowPlaying {
        NowPlaying {
            title: "Song".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            playing,
            position_ms: pos,
            duration_ms: Some(200_000),
            speed: 1.0,
            cover_lookup: false,
        }
    }

    #[test]
    fn steady_playback_is_not_resent() {
        let old = np(10_000, true);
        assert!(np(15_000, true).same_as(&old, Duration::from_secs(5)));
        // перемотка
        assert!(!np(60_000, true).same_as(&old, Duration::from_secs(5)));
        // пауза
        assert!(!np(15_000, false).same_as(&old, Duration::from_secs(5)));
    }

    #[test]
    fn activity_has_listening_type_and_end_time() {
        let a = activity_json(&np(30_000, true), Instant::now(), Some("https://x/c.jpg"));
        assert_eq!(a["type"], 2);
        assert_eq!(a["details"], "Song");
        assert_eq!(a["state"], "Artist");
        let start = a["timestamps"]["start"].as_u64().unwrap();
        let end = a["timestamps"]["end"].as_u64().unwrap();
        assert_eq!(end - start, 200_000);
        assert_eq!(a["assets"]["large_image"], "https://x/c.jpg");
        assert_eq!(a["assets"]["large_text"], "Album");
        // на паузе времени нет
        assert!(activity_json(&np(30_000, false), Instant::now(), None).get("timestamps").is_none());
    }

    #[test]
    fn cover_match_ignores_case_and_versions() {
        assert!(same_track("Blinding Lights", "The Weeknd", "Blinding Lights (Remastered)", "The Weeknd"));
        assert!(same_track("song", "ARTIST", "Song", "Artist feat. X"));
        assert!(!same_track("Song", "Artist", "Other", "Artist"));
        assert!(!same_track("Song", "Artist", "Song", "Someone Else"));
    }

    #[test]
    fn short_fields_are_padded() {
        assert_eq!(field("A").as_deref(), Some("A "));
        assert_eq!(field("  ").as_deref(), None);
        assert_eq!(field(&"x".repeat(300)).unwrap().chars().count(), 128);
    }
}

#[cfg(test)]
mod live {
    use super::*;

    /// С запущенным Discord: `cargo test -p app-slint discord_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn discord_live_handshake_and_activity() {
        let t0 = Instant::now();
        let mut c = Conn::open(CLIENT_ID).expect("подключение к Discord");
        eprintln!("handshake {:?}", t0.elapsed());
        let n = NowPlaying { title: "Test".into(), artist: "ZeroDB".into(), album: "".into(), playing: true, position_ms: 0, duration_ms: Some(60_000), speed: 1.0, cover_lookup: true };
        let cover = CoverFinder::default().find(&NowPlaying { title: "Blinding Lights".into(), artist: "The Weeknd".into(), ..n.clone() });
        eprintln!("cover {cover:?} {:?}", t0.elapsed());
        assert!(cover.is_some());
        assert!(c.set_activity(Some(activity_json(&n, Instant::now(), cover.as_deref()))).unwrap());
        eprintln!("set {:?}", t0.elapsed());
        c.set_activity(None).unwrap();
        eprintln!("clear {:?}", t0.elapsed());
    }
}
