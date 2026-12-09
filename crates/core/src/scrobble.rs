//! Скробблинг в ListenBrainz (1.5): прослушанные треки уходят в профиль пользователя.
//!
//! Настройки лежат в `kv_settings`: токен и имя пользователя (`scrobble.listenbrainz.token`, `.user`),
//! флаг отправки (`scrobble.listenbrainz.enabled`), неотправленные прослушивания (`scrobble.queue`,
//! JSON-массив не длиннее `MAX_QUEUE`). Сеть работает в отдельных потоках: ядро получает результат
//! через `ScrobbleMsg` и уже само меняет очередь. Отправляется одна пачка за раз, по порядку.
//!
//! Прослушивание засчитывается, если трек длиннее 30 с и слушали не меньше min(половина трека, 4 мин).
//! Сейчас играет (`playing_now`) — при старте трека, без очереди.

use core_model::i18n::{tr, trf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use core_model::{CoreEvent, RecordingId, ScrobbleCommand, ScrobbleStatus};
use providers::local::UNKNOWN_ARTIST;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use storage::{Db, RecordingMeta};

/// Адрес API ListenBrainz.
pub const API_BASE: &str = "https://api.listenbrainz.org";
/// Ключи `kv_settings`.
pub const KEY_ENABLED: &str = "scrobble.listenbrainz.enabled";
pub const KEY_TOKEN: &str = "scrobble.listenbrainz.token";
pub const KEY_USER: &str = "scrobble.listenbrainz.user";
pub const KEY_QUEUE: &str = "scrobble.queue";
/// Больше стольких неотправленных прослушиваний не копим: старые отбрасываются.
pub const MAX_QUEUE: usize = 500;
/// Сколько прослушиваний уходит одним запросом.
pub const BATCH: usize = 100;
/// Трек не длиннее этого не засчитывается.
const MIN_TRACK_MS: u64 = 30_000;
/// Больше этого прослушивания для засчитывания не нужно.
const MAX_LISTEN_MS: u64 = 240_000;
/// Пауза перед повтором после сетевой ошибки: удваивается до `BACKOFF_MAX`.
const BACKOFF_MIN: Duration = Duration::from_secs(30);
const BACKOFF_MAX: Duration = Duration::from_secs(600);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(20);

/// Прослушивание, которое ещё не отправлено (хранится в очереди).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedListen {
    /// Начало прослушивания, unix-секунды.
    pub listened_at: i64,
    pub artist: String,
    pub track: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// Ошибка отправки. `Retry` — повторим позже (нет связи, 429, 5xx). `Unauthorized` — токен не действует.
/// `Rejected` — сервер не принял именно эти данные: повторять бессмысленно.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubmitError {
    Retry(String),
    Unauthorized,
    Rejected(String),
}

/// Сообщения из рабочих потоков в ядро. Ответы устаревших действий (`generation`) отбрасываются.
pub enum ScrobbleMsg {
    /// Итог проверки токена: имя пользователя или текст ошибки.
    Validated { generation: u64, token: String, result: Result<String, String> },
    /// Итог отправки пачки из `count` первых записей очереди.
    Submitted { generation: u64, count: usize, result: Result<(), SubmitError> },
}

/// Засчитывается ли прослушивание: трек длиннее 30 с и слушали не меньше min(половина трека, 4 мин).
pub fn is_eligible(duration_ms: Option<u64>, listened_ms: u64) -> bool {
    match duration_ms {
        Some(d) if d > MIN_TRACK_MS => listened_ms >= (d / 2).min(MAX_LISTEN_MS),
        _ => false,
    }
}

/// Запись для очереди из метаданных записи. Без исполнителя, названия или с заглушкой исполнителя — `None`.
pub fn listen_from_meta(meta: &RecordingMeta, listened_at: i64, duration_ms: Option<u64>) -> Option<QueuedListen> {
    let artist = meta.artist.trim();
    let track = meta.title.trim();
    if artist.is_empty() || track.is_empty() || artist == UNKNOWN_ARTIST {
        return None;
    }
    let album = meta.album.trim();
    Some(QueuedListen {
        listened_at,
        artist: artist.to_owned(),
        track: track.to_owned(),
        release: (!album.is_empty()).then(|| album.to_owned()),
        duration_ms,
    })
}

/// Добавляет запись в очередь; сверх `MAX_QUEUE` отбрасывает самые старые.
pub fn push_capped(queue: &mut Vec<QueuedListen>, item: QueuedListen) {
    queue.push(item);
    if queue.len() > MAX_QUEUE {
        let extra = queue.len() - MAX_QUEUE;
        queue.drain(..extra);
    }
}

/// Разбор очереди из `kv_settings`; испорченное значение — пустая очередь.
pub fn parse_queue(raw: &str) -> Vec<QueuedListen> {
    let mut items: Vec<QueuedListen> = serde_json::from_str(raw).unwrap_or_default();
    if items.len() > MAX_QUEUE {
        let extra = items.len() - MAX_QUEUE;
        items.drain(..extra);
    }
    items
}

/// Поля `track_metadata` для одного прослушивания.
fn track_metadata(item: &QueuedListen) -> Value {
    let mut info = json!({
        "submission_client": "ZeroDB",
        "submission_client_version": env!("CARGO_PKG_VERSION"),
    });
    if let Some(d) = item.duration_ms {
        info["duration_ms"] = json!(d);
    }
    let mut meta = json!({
        "artist_name": item.artist,
        "track_name": item.track,
        "additional_info": info,
    });
    if let Some(r) = &item.release {
        meta["release_name"] = json!(r);
    }
    meta
}

/// Тело запроса «сейчас играет»: без `listened_at`.
pub fn now_playing_payload(item: &QueuedListen) -> Value {
    json!({
        "listen_type": "playing_now",
        "payload": [{ "track_metadata": track_metadata(item) }],
    })
}

/// Тело запроса для пачки: одна запись — `single`, несколько — `import`.
pub fn listens_payload(listens: &[QueuedListen]) -> Value {
    let listen_type = if listens.len() == 1 { "single" } else { "import" };
    let payload: Vec<Value> = listens
        .iter()
        .map(|l| json!({ "listened_at": l.listened_at, "track_metadata": track_metadata(l) }))
        .collect();
    json!({ "listen_type": listen_type, "payload": payload })
}

/// Разбор ответа `GET /1/validate-token`: имя пользователя или понятный текст ошибки.
pub fn parse_validate(status: u16, body: &str) -> Result<String, String> {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    if v["valid"].as_bool() == Some(true) {
        return v["user_name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| tr("ListenBrainz не назвал имя пользователя").to_owned());
    }
    if status == 401 || v["valid"].as_bool() == Some(false) {
        return Err(tr("Токен не подошёл: скопируйте его заново с listenbrainz.org/settings").to_owned());
    }
    if status == 429 || (500..600).contains(&status) {
        return Err(trf("ListenBrainz временно недоступен (код {}), попробуйте позже", &[&status]));
    }
    Err(trf("Не удалось проверить токен (код {})", &[&status]))
}

/// Разбор кода ответа `POST /1/submit-listens`.
pub fn classify_submit(status: u16) -> Result<(), SubmitError> {
    match status {
        200..=299 => Ok(()),
        401 => Err(SubmitError::Unauthorized),
        429 | 500..=599 => Err(SubmitError::Retry(trf("ListenBrainz временно недоступен (код {})", &[&status]))),
        _ => Err(SubmitError::Rejected(trf("ListenBrainz не принял прослушивания (код {})", &[&status]))),
    }
}

fn agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(TOTAL_TIMEOUT))
        .user_agent(concat!("ZeroDB/", env!("CARGO_PKG_VERSION")))
        // Коды ответа разбирает `classify_submit`, а не библиотека.
        .http_status_as_error(false)
        .build();
    ureq::Agent::new_with_config(config)
}

fn auth(token: &str) -> String {
    format!("Token {token}")
}

/// Проверка токена (блокирующий вызов, из рабочего потока).
fn validate_blocking(agent: &ureq::Agent, token: &str) -> Result<String, String> {
    let url = format!("{API_BASE}/1/validate-token");
    let mut resp = agent
        .get(url.as_str())
        .header("Authorization", auth(token))
        .call()
        .map_err(|e| trf("Нет связи с ListenBrainz: {}", &[&e]))?;
    let status = resp.status().as_u16();
    let body = resp.body_mut().read_to_string().unwrap_or_default();
    parse_validate(status, &body)
}

/// Отправка прослушиваний (блокирующий вызов, из рабочего потока).
fn submit_blocking(agent: &ureq::Agent, token: &str, payload: &Value) -> Result<(), SubmitError> {
    let url = format!("{API_BASE}/1/submit-listens");
    let resp = agent
        .post(url.as_str())
        .header("Authorization", auth(token))
        .header("Content-Type", "application/json")
        .send(payload.to_string())
        .map_err(|e| SubmitError::Retry(trf("Нет связи с ListenBrainz: {}", &[&e])))?;
    classify_submit(resp.status().as_u16())
}

fn save(db: &Db, key: &str, value: &str) {
    if let Err(e) = db.set_setting(key, value) {
        log::warn!("настройка {key} не сохранена: {e}");
    }
}

/// Состояние скробблинга в ядре: токен, очередь и повторы. Все методы вызываются из потока ядра.
pub struct ScrobbleRuntime {
    agent: ureq::Agent,
    notify: Arc<dyn Fn(ScrobbleMsg) + Send + Sync>,
    enabled: bool,
    token: Option<String>,
    user: Option<String>,
    /// Токен проверяется (до ответа ListenBrainz).
    busy: bool,
    /// Растёт при каждом `SetToken` и `Disconnect`: ответы прежних действий игнорируются.
    generation: u64,
    queue: Vec<QueuedListen>,
    /// Пачка отправляется: вторую не начинаем, чтобы не перемешать порядок.
    in_flight: bool,
    backoff: Duration,
    retry_at: Option<Instant>,
    /// Последний итог или ошибка для настроек.
    message: String,
}

impl ScrobbleRuntime {
    /// Читает настройки и очередь из `kv_settings`. `notify` передаёт сообщения рабочих потоков в ядро.
    pub fn new(db: &Db, notify: Arc<dyn Fn(ScrobbleMsg) + Send + Sync>) -> Self {
        let get = |key: &str| db.get_setting(key).ok().flatten().filter(|v| !v.trim().is_empty());
        Self {
            agent: agent(),
            notify,
            // По умолчанию отправка включена; выключают её только явной записью «0».
            enabled: !matches!(get(KEY_ENABLED).as_deref(), Some("0") | Some("false")),
            token: get(KEY_TOKEN),
            user: get(KEY_USER),
            busy: false,
            generation: 0,
            queue: parse_queue(&get(KEY_QUEUE).unwrap_or_default()),
            in_flight: false,
            backoff: BACKOFF_MIN,
            retry_at: None,
            message: String::new(),
        }
    }

    pub fn status(&self) -> ScrobbleStatus {
        ScrobbleStatus {
            enabled: self.enabled,
            user: self.user.clone(),
            busy: self.busy,
            message: self.message.clone(),
            pending: u32::try_from(self.queue.len()).unwrap_or(u32::MAX),
        }
    }

    pub fn state_event(&self) -> CoreEvent {
        CoreEvent::Scrobble(self.status())
    }

    /// Команда из настроек. Токен проверяется в фоне; итог придёт через `on_msg`.
    pub fn handle(&mut self, db: &Db, cmd: ScrobbleCommand) -> Vec<CoreEvent> {
        match cmd {
            ScrobbleCommand::SetToken { token } => {
                let token = token.trim().to_owned();
                self.generation += 1;
                self.message.clear();
                if token.is_empty() {
                    self.busy = false;
                    self.message = tr("Вставьте токен ListenBrainz").to_owned();
                } else {
                    self.busy = true;
                    if !self.spawn_validate(token, self.generation) {
                        self.busy = false;
                        self.message = tr("Не удалось проверить токен: нет потока").to_owned();
                    }
                }
            }
            ScrobbleCommand::SetEnabled { enabled } => {
                self.enabled = enabled;
                self.message.clear();
                save(db, KEY_ENABLED, if enabled { "1" } else { "0" });
                self.flush();
            }
            ScrobbleCommand::Disconnect => {
                self.generation += 1;
                self.busy = false;
                self.token = None;
                self.user = None;
                self.queue.clear();
                self.backoff = BACKOFF_MIN;
                self.retry_at = None;
                save(db, KEY_TOKEN, "");
                save(db, KEY_USER, "");
                self.persist_queue(db);
                self.message = tr("ListenBrainz отключён").to_owned();
            }
        }
        vec![self.state_event()]
    }

    /// Ответ рабочего потока.
    pub fn on_msg(&mut self, db: &Db, msg: ScrobbleMsg) -> Vec<CoreEvent> {
        match msg {
            ScrobbleMsg::Validated { generation, token, result } => {
                if generation != self.generation {
                    return Vec::new();
                }
                self.busy = false;
                match result {
                    Ok(user) => {
                        save(db, KEY_TOKEN, &token);
                        save(db, KEY_USER, &user);
                        save(db, KEY_ENABLED, "1");
                        self.message = trf("Подключено: {}", &[&user]);
                        self.enabled = true;
                        self.token = Some(token);
                        self.user = Some(user);
                        self.flush();
                    }
                    Err(e) => self.message = e,
                }
            }
            ScrobbleMsg::Submitted { generation, count, result } => {
                self.in_flight = false;
                // Пачка от прежнего токена: очередь уже сброшена, её результат ни на что не влияет.
                if generation == self.generation {
                    self.on_submitted(db, count, result);
                }
                self.flush();
            }
        }
        vec![self.state_event()]
    }

    /// Добавляет засчитанное прослушивание в очередь и сразу пробует отправить.
    /// Вызывается, когда трек закончился или сменился; без токена или при выключенной отправке ничего не делает.
    pub fn listened(
        &mut self,
        db: &Db,
        recording: RecordingId,
        listened_at: i64,
        duration_ms: Option<u64>,
        listened_ms: u64,
    ) -> Vec<CoreEvent> {
        if !self.enabled || self.token.is_none() || !is_eligible(duration_ms, listened_ms) {
            return Vec::new();
        }
        let Some(meta) = db.recording_meta(recording).ok().flatten() else { return Vec::new() };
        let Some(item) = listen_from_meta(&meta, listened_at, duration_ms) else { return Vec::new() };
        push_capped(&mut self.queue, item);
        self.persist_queue(db);
        self.flush();
        vec![self.state_event()]
    }

    /// «Сейчас играет»: одна попытка в фоне, без очереди. Ошибку не показываем — статус не критичен.
    pub fn now_playing(&self, db: &Db, recording: RecordingId) {
        if !self.enabled {
            return;
        }
        let Some(token) = self.token.clone() else { return };
        let Some(meta) = db.recording_meta(recording).ok().flatten() else { return };
        let Some(item) = listen_from_meta(&meta, 0, meta.duration_ms) else { return };
        let payload = now_playing_payload(&item);
        let agent = self.agent.clone();
        let _ = std::thread::Builder::new().name("scrobble-now".into()).spawn(move || {
            if let Err(e) = submit_blocking(&agent, &token, &payload) {
                log::info!("скробблинг: «сейчас играет» не отправлено: {e:?}");
            }
        });
    }

    /// Отправляет первую пачку очереди, если есть токен, отправка включена, очередь не пуста и
    /// пауза после ошибки прошла. Вызывается ядром при каждом событии и по тишине.
    pub fn flush(&mut self) {
        if self.in_flight || !self.enabled || self.queue.is_empty() {
            return;
        }
        let Some(token) = self.token.clone() else { return };
        if self.retry_at.is_some_and(|t| Instant::now() < t) {
            return;
        }
        let batch: Vec<QueuedListen> = self.queue.iter().take(BATCH).cloned().collect();
        let count = batch.len();
        let payload = listens_payload(&batch);
        let agent = self.agent.clone();
        let notify = Arc::clone(&self.notify);
        let generation = self.generation;
        self.in_flight = std::thread::Builder::new()
            .name("scrobble".into())
            .spawn(move || {
                let result = submit_blocking(&agent, &token, &payload);
                notify(ScrobbleMsg::Submitted { generation, count, result });
            })
            .is_ok();
    }

    fn on_submitted(&mut self, db: &Db, count: usize, result: Result<(), SubmitError>) {
        match result {
            Ok(()) => {
                let n = count.min(self.queue.len());
                self.queue.drain(..n);
                self.backoff = BACKOFF_MIN;
                self.retry_at = None;
                self.message.clear();
                self.persist_queue(db);
            }
            Err(SubmitError::Retry(msg)) => {
                log::info!("скробблинг: {msg}, повторим позже");
                self.retry_at = Some(Instant::now() + self.backoff);
                self.backoff = (self.backoff * 2).min(BACKOFF_MAX);
                self.message = trf("{}, повторим позже", &[&msg]);
            }
            Err(SubmitError::Unauthorized) => {
                // Токен отозван: очередь и токен больше не нужны, пользователь подключит заново.
                log::warn!("скробблинг: токен ListenBrainz не действует");
                self.generation += 1;
                self.token = None;
                self.user = None;
                self.queue.clear();
                self.retry_at = None;
                save(db, KEY_TOKEN, "");
                save(db, KEY_USER, "");
                self.persist_queue(db);
                self.message = tr("Токен ListenBrainz больше не действует: подключите его заново").to_owned();
            }
            Err(SubmitError::Rejected(msg)) => {
                // Сервер не принял эти записи: повторять бессмысленно, отбрасываем.
                log::warn!("скробблинг: {msg}");
                let n = count.min(self.queue.len());
                self.queue.drain(..n);
                self.persist_queue(db);
                self.message = msg;
            }
        }
    }

    fn spawn_validate(&self, token: String, generation: u64) -> bool {
        let agent = self.agent.clone();
        let notify = Arc::clone(&self.notify);
        std::thread::Builder::new()
            .name("scrobble-validate".into())
            .spawn(move || {
                let result = validate_blocking(&agent, &token);
                notify(ScrobbleMsg::Validated { generation, token, result });
            })
            .is_ok()
    }

    fn persist_queue(&self, db: &Db) {
        match serde_json::to_string(&self.queue) {
            Ok(raw) => save(db, KEY_QUEUE, &raw),
            Err(e) => log::warn!("очередь скробблинга не сохранена: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(n: i64) -> QueuedListen {
        QueuedListen {
            listened_at: n,
            artist: "Artist".into(),
            track: "Track".into(),
            release: None,
            duration_ms: Some(180_000),
        }
    }

    #[test]
    fn eligibility_follows_the_rule() {
        // Короче 30 с или ровно 30 с — не засчитывается, даже если слушали всё.
        assert!(!is_eligible(Some(20_000), 20_000));
        assert!(!is_eligible(Some(30_000), 30_000));
        // Без длительности — не засчитываем.
        assert!(!is_eligible(None, 600_000));
        // 31 с: половина — 15.5 с.
        assert!(is_eligible(Some(31_000), 15_500));
        assert!(!is_eligible(Some(31_000), 15_000));
        // 10 минут: нужно не меньше 4 минут (а не половины).
        assert!(!is_eligible(Some(600_000), 239_000));
        assert!(is_eligible(Some(600_000), 240_000));
        // 4-минутный трек: половина, 2 минуты.
        assert!(!is_eligible(Some(240_000), 119_000));
        assert!(is_eligible(Some(240_000), 120_000));
    }

    #[test]
    fn queue_keeps_only_the_newest() {
        let mut q = Vec::new();
        for n in 0..(MAX_QUEUE as i64 + 3) {
            push_capped(&mut q, item(n));
        }
        assert_eq!(q.len(), MAX_QUEUE);
        assert_eq!(q[0].listened_at, 3, "самые старые отброшены");
        assert_eq!(q.last().unwrap().listened_at, MAX_QUEUE as i64 + 2);
    }

    #[test]
    fn queue_roundtrip_and_broken_value() {
        let mut q = Vec::new();
        push_capped(&mut q, item(7));
        let raw = serde_json::to_string(&q).unwrap();
        assert_eq!(parse_queue(&raw), q);
        assert!(parse_queue("не json").is_empty());
        assert!(parse_queue("").is_empty());
    }

    #[test]
    fn payload_single_and_import() {
        let one = listens_payload(&[item(10)]);
        assert_eq!(one["listen_type"], "single");
        assert_eq!(one["payload"][0]["listened_at"], 10);
        assert_eq!(one["payload"][0]["track_metadata"]["artist_name"], "Artist");
        assert_eq!(one["payload"][0]["track_metadata"]["track_name"], "Track");
        assert_eq!(one["payload"][0]["track_metadata"]["additional_info"]["submission_client"], "ZeroDB");
        assert_eq!(one["payload"][0]["track_metadata"]["additional_info"]["duration_ms"], 180_000);
        assert!(one["payload"][0]["track_metadata"].get("release_name").is_none());

        let many = listens_payload(&[item(1), item(2)]);
        assert_eq!(many["listen_type"], "import");
        assert_eq!(many["payload"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn now_playing_has_no_timestamp() {
        let mut it = item(0);
        it.release = Some("Album".into());
        let v = now_playing_payload(&it);
        assert_eq!(v["listen_type"], "playing_now");
        assert!(v["payload"][0].get("listened_at").is_none());
        assert_eq!(v["payload"][0]["track_metadata"]["release_name"], "Album");
    }

    #[test]
    fn validate_response_parsing() {
        assert_eq!(parse_validate(200, r#"{"valid": true, "user_name": "anna"}"#), Ok("anna".to_owned()));
        assert!(parse_validate(200, r#"{"valid": false}"#).is_err());
        assert!(parse_validate(401, "").is_err());
        assert!(parse_validate(503, "").unwrap_err().contains("временно"));
    }

    #[test]
    fn submit_status_classes() {
        assert_eq!(classify_submit(200), Ok(()));
        assert_eq!(classify_submit(401), Err(SubmitError::Unauthorized));
        assert!(matches!(classify_submit(429), Err(SubmitError::Retry(_))));
        assert!(matches!(classify_submit(503), Err(SubmitError::Retry(_))));
        assert!(matches!(classify_submit(400), Err(SubmitError::Rejected(_))));
    }

    #[test]
    fn meta_without_artist_is_skipped() {
        let meta = RecordingMeta {
            recording_id: RecordingId(1),
            title: "T".into(),
            artist: UNKNOWN_ARTIST.into(),
            album: String::new(),
            duration_ms: Some(120_000),
            isrc: None,
            mb_recording_id: None,
            cover_key: None,
            cover_provisional: false,
        };
        assert!(listen_from_meta(&meta, 0, Some(120_000)).is_none());
    }
}
