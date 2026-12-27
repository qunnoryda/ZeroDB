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
//! Комната «Слушать вместе» (ADR 0006): в статус добавляются `party` (закрытая) и `secrets.join`: ведущий может
//! отправить приглашение в чат. Нажатие в нём приходит событием `ACTIVITY_JOIN` тому, кто нажал, — поэтому канал держим открытым и
//! без музыки и раз в `LISTEN_EVERY` смотрим, нет ли в нём сообщений.
//!
//! Обложка: Discord показывает только картинку по ссылке https, а обложки у нас — файлы на диске.
//! Поэтому ссылку ищем в отдельном потоке, статус уходит сразу, а обложка догоняет его: Deezer,
//! затем iTunes (если разрешены сетевые метаданные; название без «(Official Video)» и т. п., а для
//! «Исполнитель - Название» — ещё и разобранным), затем картинка самой страницы трека (YouTube —
//! по id ролика, SoundCloud — oEmbed). Не нашли — значок ZeroDB.

use std::collections::{HashMap, HashSet};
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
/// То же, пока ничего не играет: канал нужен только ради «Присоединиться».
const RECONNECT_IDLE: Duration = Duration::from_secs(60);
const LISTEN_EVERY: Duration = Duration::from_secs(1);
/// Discord требует показать предел; настоящего у комнаты нет.
const PARTY_MAX: usize = 16;
const HEARTBEAT: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Расхождение позиции, после которого время в Discord обновляется (перемотка).
const JUMP_MS: i64 = 3_000;

const OP_HANDSHAKE: u32 = 0;
const OP_FRAME: u32 = 1;
const OP_CLOSE: u32 = 2;

/// Значок программы (публичный репозиторий): когда своей обложки у трека не нашлось.
const LOGO_URL: &str = "https://raw.githubusercontent.com/qunnoryda/ZeroDB/main/crates/app-slint/assets/app-icon/icon-256.png";

/// Комната, в которую можно войти из статуса.
#[derive(Clone, Debug, PartialEq)]
pub struct Party {
    pub code: String,
    pub size: usize,
}

/// Что сейчас играет (для Discord). На паузе статуса нет: `Presence::update(None)`.
#[derive(Clone, Debug, PartialEq)]
pub struct NowPlaying {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub position_ms: u64,
    pub duration_ms: Option<u64>,
    pub speed: f32,
    /// Можно искать обложку в Deezer и iTunes (включены сетевые метаданные).
    pub cover_lookup: bool,
    /// Страница трека у источника (YouTube, SoundCloud…), если играет сетевая копия.
    pub page_url: Option<String>,
    pub party: Option<Party>,
}

impl NowPlaying {
    /// Тот же трек, а позиция идёт, как и ожидалось — обновлять Discord незачем.
    fn same_as(&self, old: &NowPlaying, elapsed: Duration) -> bool {
        if self.title != old.title || self.artist != old.artist || self.album != old.album {
            return false;
        }
        if (self.speed - old.speed).abs() > 0.01 || self.cover_lookup != old.cover_lookup || self.page_url != old.page_url || self.party != old.party {
            return false;
        }
        let expected = old.position_ms as i64 + (elapsed.as_millis() as f64 * f64::from(old.speed)) as i64;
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
    /// Поток поиска обложек ответил (`None` — не нашёл).
    Cover(CoverKey, Option<String>),
    /// Трек не искали (переключили раньше): при новом запросе поищем снова.
    CoverSkipped(CoverKey),
    Stop,
}

/// Связь с потоком Rich Presence. `None` из `update` — убрать статус.
pub struct Presence {
    tx: Sender<Msg>,
    last: Option<(NowPlaying, Instant)>,
    has_sent: bool,
}

impl Presence {
    /// `on_join` — здесь нажали «Присоединиться» в приглашении: код комнаты.
    pub fn start(on_join: impl Fn(String) + Send + 'static) -> Option<Self> {
        let id = client_id()?;
        let (tx, rx) = mpsc::channel();
        let back = tx.clone();
        std::thread::Builder::new().name("discord-presence".into()).spawn(move || worker(&id, &rx, back, &on_join)).ok()?;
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

fn worker(client_id: &str, rx: &Receiver<Msg>, back: Sender<Msg>, on_join: &dyn Fn(String)) {
    let mut conn: Option<Conn> = None;
    let mut covers = CoverFinder::new(back);
    // обложка в последнем отправленном статусе: пришла другая — статус шлём заново
    let mut sent_cover: Option<String> = None;
    let mut wanted: Option<NowPlaying> = None;
    // состояние ещё не отправлено (с моментом, когда оно стало известно)
    let mut dirty = false;
    let mut wanted_at = Instant::now();
    let mut last_sent: Option<Instant> = None;
    let mut last_attempt: Option<Instant> = None;
    loop {
        let since_sent = last_sent.map_or(Duration::MAX, |t| t.elapsed());
        let reconnect_in = last_attempt.map_or(Duration::ZERO, |t| retry_every(&wanted).saturating_sub(t.elapsed()));
        let wait = if !dirty {
            // нечего слать: ждём перемен, а пока играет — повтора статуса
            if wanted.is_some() { HEARTBEAT.saturating_sub(since_sent).max(Duration::from_millis(50)) } else { Duration::from_secs(3600) }
        } else if conn.is_none() && wanted.is_some() && !reconnect_in.is_zero() {
            reconnect_in
        } else {
            MIN_INTERVAL.saturating_sub(since_sent).max(Duration::from_millis(50))
        };
        let wait = wait.min(if conn.is_some() { LISTEN_EVERY } else { reconnect_in.max(Duration::from_millis(50)) });
        match rx.recv_timeout(wait) {
            Ok(Msg::Set(now)) => {
                wanted = now;
                wanted_at = Instant::now();
                dirty = true;
                continue; // сначала соберём всё, что пришло подряд
            }
            Ok(Msg::Cover(key, url)) => {
                covers.found(key.clone(), url);
                if wanted.as_ref().is_some_and(|n| cover_key(n) == key && covers.cover_for(n) != sent_cover) {
                    dirty = true;
                }
                continue;
            }
            Ok(Msg::CoverSkipped(key)) => {
                covers.pending.remove(&key);
                continue;
            }
            Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if let Some(c) = &mut conn {
            let alive = c.listen();
            c.joins.drain(..).for_each(on_join);
            if let Err(e) = alive {
                log::info!("Discord закрыт: {e}");
                conn = None;
                last_sent = None;
                last_attempt = Some(Instant::now());
                dirty = wanted.is_some();
            }
        }
        if conn.is_none() && last_attempt.is_none_or(|t| t.elapsed() >= retry_every(&wanted)) {
            last_attempt = Some(Instant::now());
            conn = Conn::open(client_id);
            if conn.is_none() && wanted.is_some() {
                log::info!("Discord не найден или не ответил, попробуем через {} с", RECONNECT_EVERY.as_secs());
            }
        }
        if !dirty && wanted.is_some() && last_sent.is_some_and(|t| t.elapsed() >= HEARTBEAT) {
            dirty = true;
        }
        if !dirty || last_sent.is_some_and(|t| t.elapsed() < MIN_INTERVAL) {
            continue;
        }
        if conn.is_none() {
            // нет Discord и убирать нечего
            dirty &= wanted.is_some();
            continue;
        }
        let cover = wanted.as_ref().and_then(|n| covers.cover_for(n));
        let activity = wanted.as_ref().map(|n| activity_json(n, wanted_at, cover.as_deref()));
        sent_cover = cover;
        let result = conn.as_mut().map(|c| c.set_activity(activity));
        last_sent = Some(Instant::now());
        match result {
            Some(Ok(true)) => dirty = false,
            // Discord отказал: повторим не сразу, а при следующем повторе статуса
            Some(Ok(false)) => {
                // с комнатой не принял — покажем хотя бы, что играет
                dirty = wanted.as_mut().is_some_and(|n| n.party.take().is_some());
            }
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

fn retry_every(wanted: &Option<NowPlaying>) -> Duration {
    if wanted.is_some() { RECONNECT_EVERY } else { RECONNECT_IDLE }
}

/// Трек для поиска обложки: исполнитель, название, страница источника.
type CoverKey = (String, String, Option<String>);

fn cover_key(n: &NowPlaying) -> CoverKey {
    (n.artist.clone(), n.title.clone(), if n.cover_lookup { n.page_url.clone() } else { None })
}

/// Ссылки на обложки для Discord. Поиск идёт в своём потоке (ответ — `Msg::Cover`), найденное
/// и «не нашли» запоминаются; пока ищем — то, что известно без запросов, иначе значок ZeroDB.
struct CoverFinder {
    found: HashMap<CoverKey, Option<String>>,
    pending: HashSet<CoverKey>,
    lookups: Option<Sender<NowPlaying>>,
    back: Sender<Msg>,
}

impl CoverFinder {
    fn new(back: Sender<Msg>) -> Self {
        Self { found: HashMap::new(), pending: HashSet::new(), lookups: None, back }
    }

    /// Обложка для статуса сейчас (ставит поиск, если трек ещё не искали).
    fn cover_for(&mut self, n: &NowPlaying) -> Option<String> {
        let quick = n.page_url.as_deref().and_then(youtube_thumb);
        if !n.cover_lookup || n.title.trim().is_empty() {
            return Some(quick.unwrap_or_else(|| LOGO_URL.to_owned()));
        }
        let key = cover_key(n);
        if let Some(hit) = self.found.get(&key) {
            return Some(hit.clone().or(quick).unwrap_or_else(|| LOGO_URL.to_owned()));
        }
        if self.pending.insert(key) {
            self.request(n.clone());
        }
        Some(quick.unwrap_or_else(|| LOGO_URL.to_owned()))
    }

    fn found(&mut self, key: CoverKey, url: Option<String>) {
        self.pending.remove(&key);
        if self.found.len() > 500 {
            self.found.clear();
        }
        self.found.insert(key, url);
    }

    fn request(&mut self, n: NowPlaying) {
        if self.lookups.is_none() {
            let (tx, rx) = mpsc::channel::<NowPlaying>();
            let back = self.back.clone();
            let spawned = std::thread::Builder::new().name("discord-covers".into()).spawn(move || cover_worker(&rx, &back));
            if spawned.is_ok() {
                self.lookups = Some(tx);
            }
        }
        let key = cover_key(&n);
        if self.lookups.as_ref().is_none_or(|tx| tx.send(n).is_err()) {
            self.lookups = None;
            self.pending.remove(&key);
        }
    }
}

/// Поток поиска обложек: из накопившихся запросов берёт последний (трек могли переключить).
fn cover_worker(rx: &Receiver<NowPlaying>, back: &Sender<Msg>) {
    let http = metadata::http::Http::new();
    while let Ok(mut n) = rx.recv() {
        let mut skipped = Vec::new();
        while let Ok(next) = rx.try_recv() {
            skipped.push(cover_key(&n));
            n = next;
        }
        for key in skipped {
            let _ = back.send(Msg::CoverSkipped(key));
        }
        let url = lookup_cover(&http, &n);
        if back.send(Msg::Cover(cover_key(&n), url)).is_err() {
            break;
        }
    }
}

fn lookup_cover(http: &metadata::http::Http, n: &NowPlaying) -> Option<String> {
    for (title, artist) in search_variants(&n.title, &n.artist) {
        if let Some(url) = deezer_cover(http, &title, &artist).or_else(|| itunes_cover(http, &title, &artist)) {
            return Some(url);
        }
    }
    let page = n.page_url.as_deref()?;
    youtube_thumb(page).or_else(|| metadata::oembed::thumbnail(http, page).ok().flatten().filter(|u| u.starts_with("https://")))
}

/// Пометки роликов в скобках: «(Official Video)», «[Lyrics]», «(Клип)»…
const VIDEO_TAGS: &[&str] = &[
    "official", "video", "audio", "lyric", "visuali", "hd", "hq", "4k", "mv", "m/v", "clip", "премьера", "клип",
    "текст", "караоке", "karaoke", "explicit",
];

/// Название без пометок роликов в скобках и без хвоста после « | ».
fn clean_title(title: &str) -> String {
    let base = title.split(" | ").next().unwrap_or(title);
    let mut out = String::with_capacity(base.len());
    let mut depth: Option<(usize, char)> = None;
    for (i, ch) in base.char_indices() {
        match (depth, ch) {
            (None, '(' | '[') => depth = Some((i, ch)),
            (None, _) => out.push(ch),
            (Some((start, open)), c) if c == (if open == '(' { ')' } else { ']' }) => {
                let inner = base[start + open.len_utf8()..i].to_lowercase();
                let junk = inner.split(|c: char| !c.is_alphanumeric() && c != '/').any(|w| VIDEO_TAGS.iter().any(|t| w.starts_with(t)));
                if !junk {
                    out.push_str(&base[start..=i]);
                }
                depth = None;
            }
            _ => {}
        }
    }
    if let Some((start, _)) = depth {
        out.push_str(&base[start..]);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Исполнитель без « - Topic» и «VEVO» (каналы YouTube).
fn clean_artist(artist: &str) -> String {
    let a = artist.trim();
    let a = a.strip_suffix(" - Topic").unwrap_or(a);
    let a = a.strip_suffix("VEVO").unwrap_or(a);
    a.trim().to_owned()
}

/// Варианты (название, исполнитель) для поиска в каталогах: как есть, очищенный, а если название —
/// «Исполнитель - Название» (так подписаны ролики) — ещё и разобранный.
fn search_variants(title: &str, artist: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut push = |t: String, a: String| {
        if !t.trim().is_empty() && !a.trim().is_empty() && !out.iter().any(|(ot, oa)| *ot == t && *oa == a) {
            out.push((t, a));
        }
    };
    push(title.trim().to_owned(), artist.trim().to_owned());
    let t = clean_title(title);
    push(t.clone(), clean_artist(artist));
    for dash in [" - ", " – ", " — "] {
        if let Some((left, right)) = t.split_once(dash) {
            push(right.trim().to_owned(), left.trim().to_owned());
            break;
        }
    }
    out
}

/// Миниатюра ролика YouTube по ссылке на него (без запросов). 16:9 без чёрных полос.
fn youtube_thumb(page: &str) -> Option<String> {
    let rest = page.strip_prefix("https://").or_else(|| page.strip_prefix("http://"))?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.to_ascii_lowercase();
    let host = host.strip_prefix("www.").or_else(|| host.strip_prefix("m.")).unwrap_or(&host);
    let id = match host {
        "youtu.be" => path.split(['?', '#', '/']).next(),
        "youtube.com" | "music.youtube.com" => {
            if let Some(q) = path.strip_prefix("watch?") {
                q.split('&').find_map(|kv| kv.strip_prefix("v="))
            } else {
                path.strip_prefix("shorts/").or_else(|| path.strip_prefix("embed/")).and_then(|p| p.split(['?', '#', '/']).next())
            }
        }
        _ => None,
    }?;
    let id = id.split('#').next().unwrap_or("");
    (id.len() == 11 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .then(|| format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg"))
}

/// Тот же исполнитель и то же название (без «(Remastered)», регистра и знаков).
fn same_track(title: &str, artist: &str, cand_title: &str, cand_artist: &str) -> bool {
    use metadata::matching::{normalize, strip_version};
    let (a, ca) = (normalize(artist), normalize(cand_artist));
    let (t, ct) = (normalize(&strip_version(title)), normalize(&strip_version(cand_title)));
    !a.is_empty() && !t.is_empty() && (a == ca || ca.contains(&a) || a.contains(&ca)) && (t == ct || ct.starts_with(&t) || t.starts_with(&ct))
}

fn deezer_cover(http: &metadata::http::Http, title: &str, artist: &str) -> Option<String> {
    let hits = metadata::deezer::Deezer::new(http.clone()).search_track(title, artist).ok()?;
    hits.into_iter()
        .find(|t| same_track(title, artist, &t.title, &t.artist))
        .and_then(|t| t.cover_big.or(t.cover_xl).or(t.cover_medium))
        .filter(|u| u.starts_with("https://"))
}

fn itunes_cover(http: &metadata::http::Http, title: &str, artist: &str) -> Option<String> {
    let hits = metadata::itunes::Itunes::new(http.clone()).search_song(title, artist).ok()?;
    hits.into_iter()
        .find(|t| same_track(title, artist, &t.track_name, &t.artist_name))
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
        let text = field(&n.album).unwrap_or_else(|| "ZeroDB".to_owned());
        assets.insert("large_text".into(), text.into());
    }
    if !assets.is_empty() {
        a["assets"] = assets.into();
    }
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
    if let Some(p) = &n.party {
        // `id` не должен выдавать секрет: код входа — только в `secrets`
        let id = p.code.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3));
        // privacy 0 — закрытая: из статуса без спроса не войти, только по приглашению ведущего или коду.
        // На запросы «Попросить присоединиться» (ACTIVITY_JOIN_REQUEST) не подписываемся: они остаются без ответа
        a["party"] = serde_json::json!({ "id": format!("room-{id:x}"), "size": [p.size, p.size.max(PARTY_MAX)], "privacy": 0 });
        a["secrets"] = serde_json::json!({ "join": p.code });
        // «Играет» вместо «Слушает»: со статусом «Слушает» приглашения в меню «+» чата не было
        a["type"] = 0.into();
    }
    a
}

/// Код комнаты из события «друг нажал „Присоединиться“».
fn join_secret(msg: &serde_json::Value) -> Option<String> {
    (msg["evt"] == "ACTIVITY_JOIN" && msg["cmd"] == "DISPATCH").then(|| msg["data"]["secret"].as_str().map(str::to_owned))?
}

struct Conn {
    pipe: File,
    nonce: u64,
    /// Коды комнат из `ACTIVITY_JOIN`, ещё не переданные.
    joins: Vec<String>,
}

impl Conn {
    fn open(client_id: &str) -> Option<Self> {
        for i in 0..10 {
            let path = format!(r"\\.\pipe\discord-ipc-{i}");
            let Ok(pipe) = OpenOptions::new().read(true).write(true).open(&path) else { continue };
            let mut c = Conn { pipe, nonce: 0, joins: Vec::new() };
            if c.write(OP_HANDSHAKE, &serde_json::json!({ "v": 1, "client_id": client_id })).is_ok()
                && let Ok((op, body)) = c.read()
                && op == OP_FRAME
                && body.get("evt").and_then(|e| e.as_str()) == Some("READY")
            {
                log::info!("Discord: подключились ({path})");
                let subscribe = serde_json::json!({ "cmd": "SUBSCRIBE", "evt": "ACTIVITY_JOIN", "args": {}, "nonce": "join" });
                if let Err(e) = c.write(OP_FRAME, &subscribe) {
                    log::info!("Discord: подписка не отправлена: {e}");
                }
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

    fn read(&mut self) -> std::io::Result<(u32, serde_json::Value)> {
        let mut head = [0u8; 8];
        wait_readable(&self.pipe, head.len())?;
        self.pipe.read_exact(&mut head)?;
        let op = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
        let len = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
        if len > 1 << 20 {
            return Err(std::io::Error::other("слишком длинный ответ Discord"));
        }
        let mut body = vec![0u8; len];
        read_body(&mut self.pipe, &mut body, |p| wait_readable(p, 1))?;
        let json = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
        if op == OP_CLOSE {
            return Err(std::io::Error::other("Discord закрыл соединение"));
        }
        Ok((op, json))
    }

    /// Сообщения, которые Discord прислал сам. Не ждёт.
    fn listen(&mut self) -> std::io::Result<()> {
        while available_bytes(&self.pipe)? >= 8 {
            let (_, msg) = self.read()?;
            self.joins.extend(join_secret(&msg));
        }
        Ok(())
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
                self.joins.extend(join_secret(&reply));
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

/// Ждёт, пока в канале будет `n` байт, не дольше `READ_TIMEOUT` (обычное чтение канала
/// блокируется навсегда, если Discord не ответил).
#[cfg(windows)]
fn wait_readable(pipe: &File, n: usize) -> std::io::Result<()> {
    let deadline = Instant::now() + READ_TIMEOUT;
    loop {
        if available_bytes(pipe)? >= n {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "Discord не ответил"));
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

/// Сколько байт уже ждёт в канале.
#[cfg(windows)]
fn available_bytes(pipe: &File) -> std::io::Result<usize> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;
    let mut avail: u32 = 0;
    // SAFETY: дескриптор открытого канала, буфер не передаём — только узнаём, сколько байт ждёт.
    let ok = unsafe { PeekNamedPipe(pipe.as_raw_handle(), std::ptr::null_mut(), 0, std::ptr::null_mut(), &mut avail, std::ptr::null_mut()) };
    if ok == 0 { Err(std::io::Error::last_os_error()) } else { Ok(avail as usize) }
}

#[cfg(not(windows))]
fn available_bytes(_pipe: &File) -> std::io::Result<usize> {
    Ok(0)
}

#[cfg(not(windows))]
fn wait_readable(_pipe: &File, _n: usize) -> std::io::Result<()> {
    Ok(())
}

/// Читает `buf` целиком. Ждём не весь кадр сразу: он может быть больше буфера канала, и тогда
/// `n` байт никогда не накопятся. Ждём очередной кусок (`ready`, хотя бы один байт) и читаем,
/// сколько пришло, пока тело не заполнится.
fn read_body<R: Read>(r: &mut R, buf: &mut [u8], ready: impl Fn(&R) -> std::io::Result<()>) -> std::io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        ready(&*r)?;
        match r.read(&mut buf[done..])? {
            0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            n => done += n,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Канал-заглушка: отдаёт не больше `cap` байт за чтение, как буфер именованного канала.
    struct Pipe {
        data: Vec<u8>,
        pos: usize,
        cap: usize,
    }

    impl Read for Pipe {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = buf.len().min(self.cap).min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[test]
    fn body_larger_than_channel_buffer_is_read_whole() {
        // тело в 10 раз больше буфера канала: ждать всё тело сразу нельзя, читаем кусками
        let data: Vec<u8> = (0..=255u8).cycle().take(4096).collect();
        let mut pipe = Pipe { data: data.clone(), pos: 0, cap: 400 };
        let mut body = vec![0u8; data.len()];
        read_body(&mut pipe, &mut body, |p| if p.pos < p.data.len() { Ok(()) } else { Err(std::io::ErrorKind::TimedOut.into()) }).unwrap();
        assert_eq!(body, data);
    }

    #[test]
    fn short_body_is_eof_error() {
        let mut pipe = Pipe { data: vec![1, 2, 3], pos: 0, cap: 8 };
        let mut body = vec![0u8; 5];
        let err = read_body(&mut pipe, &mut body, |_| Ok(())).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    fn np(pos: u64) -> NowPlaying {
        NowPlaying {
            title: "Song".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            position_ms: pos,
            duration_ms: Some(200_000),
            speed: 1.0,
            cover_lookup: false,
            page_url: None,
            party: None,
        }
    }

    #[test]
    fn steady_playback_is_not_resent() {
        let old = np(10_000);
        assert!(np(15_000).same_as(&old, Duration::from_secs(5)));
        // перемотка
        assert!(!np(60_000).same_as(&old, Duration::from_secs(5)));
    }

    #[test]
    fn activity_has_listening_type_and_end_time() {
        let a = activity_json(&np(30_000), Instant::now(), Some("https://x/c.jpg"));
        assert_eq!(a["type"], 2);
        assert_eq!(a["details"], "Song");
        assert_eq!(a["state"], "Artist");
        let start = a["timestamps"]["start"].as_u64().unwrap();
        let end = a["timestamps"]["end"].as_u64().unwrap();
        assert_eq!(end - start, 200_000);
        assert_eq!(a["assets"]["large_image"], "https://x/c.jpg");
        assert_eq!(a["assets"]["large_text"], "Album");
    }

    #[test]
    fn room_adds_join_button_and_its_event_is_recognised() {
        assert!(activity_json(&np(0), Instant::now(), None).get("secrets").is_none());
        let n = NowPlaying { party: Some(Party { code: "ABCDEFGH".into(), size: 2 }), ..np(0) };
        let a = activity_json(&n, Instant::now(), None);
        assert_eq!((&a["secrets"]["join"], &a["party"]["size"]), (&"ABCDEFGH".into(), &serde_json::json!([2, 16])));
        assert!(!a["party"].to_string().contains("ABCDEFGH"), "код виден только в secrets");
        assert_eq!(a["party"]["privacy"], 0, "из статуса без приглашения не войти");
        assert_eq!(a["type"], 0, "приглашения — у статуса «Играет»");
        assert!(a.get("buttons").is_none(), "секрет и кнопки вместе Discord не принимает");
        assert!(!n.same_as(&np(0), Duration::ZERO));
        let event = serde_json::json!({ "cmd": "DISPATCH", "evt": "ACTIVITY_JOIN", "data": { "secret": "ABCDEFGH" } });
        assert_eq!(join_secret(&event).as_deref(), Some("ABCDEFGH"));
        assert_eq!(join_secret(&serde_json::json!({ "cmd": "SUBSCRIBE", "data": { "evt": "ACTIVITY_JOIN" } })), None);
    }

    #[test]
    fn cover_match_ignores_case_and_versions() {
        assert!(same_track("Blinding Lights", "The Weeknd", "Blinding Lights (Remastered)", "The Weeknd"));
        assert!(same_track("song", "ARTIST", "Song", "Artist feat. X"));
        assert!(!same_track("Song", "Artist", "Other", "Artist"));
        assert!(!same_track("Song", "Artist", "Song", "Someone Else"));
    }

    #[test]
    fn video_titles_are_cleaned_for_catalog_search() {
        assert_eq!(clean_title("Song (Official Video) [4K]"), "Song");
        assert_eq!(clean_title("Song (feat. X) (Lyrics)"), "Song (feat. X)");
        assert_eq!(clean_title("Песня (Премьера клипа, 2024) | Канал"), "Песня");
        assert_eq!(clean_artist("Artist - Topic"), "Artist");
        assert_eq!(clean_artist("ArtistVEVO"), "Artist");
        let v = search_variants("Daft Punk - One More Time (Official Video)", "Daft Punk Channel");
        assert!(v.contains(&("One More Time".to_owned(), "Daft Punk".to_owned())), "{v:?}");
    }

    #[test]
    fn youtube_thumbnail_from_page_url() {
        let want = Some("https://i.ytimg.com/vi/dQw4w9WgXcQ/mqdefault.jpg".to_owned());
        assert_eq!(youtube_thumb("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=1"), want);
        assert_eq!(youtube_thumb("https://youtu.be/dQw4w9WgXcQ?si=x"), want);
        assert_eq!(youtube_thumb("https://music.youtube.com/watch?list=L&v=dQw4w9WgXcQ"), want);
        assert_eq!(youtube_thumb("https://soundcloud.com/a/b"), None);
        assert_eq!(youtube_thumb("https://www.youtube.com/watch?v=short"), None);
    }

    #[test]
    fn cover_without_lookup_is_logo_or_video_frame_at_once() {
        let (tx, _rx) = mpsc::channel();
        let mut f = CoverFinder::new(tx);
        assert_eq!(f.cover_for(&np(0)).as_deref(), Some(LOGO_URL));
        let yt = NowPlaying { page_url: Some("https://youtu.be/dQw4w9WgXcQ".into()), ..np(0) };
        assert!(f.cover_for(&yt).unwrap().contains("ytimg.com"));
        // с поиском: пока ищем — значок, ответ запоминается
        let n = NowPlaying { cover_lookup: true, ..np(0) };
        f.pending.insert(cover_key(&n)); // как будто поиск уже идёт: без сетевых запросов в тесте
        assert_eq!(f.cover_for(&n).as_deref(), Some(LOGO_URL));
        f.found(cover_key(&n), Some("https://x/c.jpg".into()));
        assert_eq!(f.cover_for(&n).as_deref(), Some("https://x/c.jpg"));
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
        let n = NowPlaying { title: "Test".into(), artist: "ZeroDB".into(), album: "".into(), position_ms: 0, duration_ms: Some(60_000), speed: 1.0, cover_lookup: true, page_url: None, party: None };
        let cover = lookup_cover(&metadata::http::Http::new(), &NowPlaying { title: "Blinding Lights".into(), artist: "The Weeknd".into(), ..n.clone() });
        eprintln!("cover {cover:?} {:?}", t0.elapsed());
        assert!(cover.is_some());
        assert!(c.set_activity(Some(activity_json(&n, Instant::now(), cover.as_deref()))).unwrap());
        eprintln!("set {:?}", t0.elapsed());
        c.set_activity(None).unwrap();
        eprintln!("clear {:?}", t0.elapsed());
    }
}
