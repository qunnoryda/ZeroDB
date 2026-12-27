//! Хост внешних адаптеров ZeroDB (протокол v1, см. `docs/adapters.md`).
//!
//! Адаптер — отдельная программа, которую ставит пользователь. Каждый вызов запускает
//! процесс, пишет одну строку JSON-RPC 2.0 в stdin, читает одну строку ответа из stdout
//! и дожидается завершения процесса.

mod job;

use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use thiserror::Error;

/// Версия протокола адаптеров.
pub const PROTOCOL: u32 = 1;

/// Таймаут обычных методов.
pub const TIMEOUT_DEFAULT: Duration = Duration::from_secs(30);
/// Таймаут `adapter.search`: ядро ждёт ответ не дольше 20 с, дальше процесс работал бы впустую.
pub const TIMEOUT_SEARCH: Duration = Duration::from_secs(20);
/// Таймаут `adapter.resolve` (адаптер может сам скачивать файл, см. `Resolved::file`).
pub const TIMEOUT_RESOLVE: Duration = Duration::from_secs(180);
/// Таймаут `adapter.account.connect` (пользователь входит в браузере).
pub const TIMEOUT_CONNECT: Duration = Duration::from_secs(300);
/// Таймаут `adapter.playlist` (большой плейлист листается несколько минут).
pub const TIMEOUT_PLAYLIST: Duration = Duration::from_secs(600);

/// Код JSON-RPC ошибки «нужен вход в аккаунт».
const CODE_NEEDS_LOGIN: i64 = -32001;
/// Код JSON-RPC ошибки «не найдено» (трек удалён, закрыт или неверный id).
const CODE_NOT_FOUND: i64 = -32002;
/// Код JSON-RPC ошибки «метод не поддерживается» (адаптер старой версии).
const CODE_NO_METHOD: i64 = -32601;
/// Код JSON-RPC ошибки «неверные параметры» (ссылка не на плейлист, непонятный профиль).
const CODE_INVALID_PARAMS: i64 = -32602;
/// Код JSON-RPC ошибки «сервис отказал в этой записи» (403, нет формата, закрыто в стране).
const CODE_REFUSED: i64 = -32003;
/// Сколько ошибок подряд открывают предохранитель.
const BREAKER_FAILURES: u32 = 3;
/// На сколько открыт предохранитель.
const BREAKER_COOLDOWN: Duration = Duration::from_secs(60);
/// Период проверки отмены и завершения процесса.
const POLL: Duration = Duration::from_millis(50);
/// Сколько ждать завершения процесса после ответа.
const EXIT_GRACE: Duration = Duration::from_secs(2);
/// Сколько ждать завершения процесса после принудительной остановки.
const KILL_GRACE: Duration = Duration::from_secs(5);
/// Максимальный объём сохраняемого stderr.
const STDERR_LIMIT: usize = 4 * 1024;
/// Флаг Windows: не показывать окно консоли.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Ошибки вызова адаптера.
#[derive(Error, Debug, Clone, PartialEq)]
pub enum AdapterError {
    /// Процесс не удалось запустить.
    #[error("Адаптер не запустился: {0}")]
    Spawn(String),
    /// Адаптер не ответил за отведённое время.
    #[error("Адаптер не ответил вовремя")]
    Timeout,
    /// Вызов отменён пользователем.
    #[error("Отменено")]
    Cancelled,
    /// Ошибка обмена данными с процессом.
    #[error("Ошибка обмена с адаптером: {0}")]
    Io(String),
    /// Ответ адаптера не удалось разобрать.
    #[error("Ответ адаптера не разобран: {0}")]
    BadResponse(String),
    /// Адаптер вернул JSON-RPC ошибку; `message` показывается пользователю.
    #[error("{message}")]
    Rpc { code: i64, message: String },
    /// Процесс завершился без ответа; `stderr` — начало его журнала.
    #[error("Адаптер завершился с ошибкой (код {})", code_text(.code))]
    Exited { code: Option<i32>, stderr: String },
    /// Предохранитель открыт после серии ошибок.
    #[error("Адаптер временно отключён после ошибок")]
    CircuitOpen,
}

fn code_text(code: &Option<i32>) -> String {
    match code {
        Some(c) => c.to_string(),
        None => "неизвестен".to_owned(),
    }
}

impl AdapterError {
    /// Нужен вход в аккаунт (аккаунт не подключён или сессия истекла).
    pub fn needs_login(&self) -> bool {
        matches!(
            self,
            Self::Rpc {
                code: CODE_NEEDS_LOGIN,
                ..
            }
        )
    }

    /// Трек или плейлист не найден (`-32002`): адаптер исправен, дело в самой записи.
    pub fn is_not_found(&self) -> bool {
        matches!(
            self,
            Self::Rpc {
                code: CODE_NOT_FOUND,
                ..
            }
        )
    }

    /// Отказ по содержанию запроса, а не сбой адаптера: предохранитель такие ответы не считает.
    fn is_request_refusal(&self) -> bool {
        matches!(
            self,
            Self::Rpc {
                code: CODE_NEEDS_LOGIN | CODE_NOT_FOUND | CODE_REFUSED | CODE_NO_METHOD | CODE_INVALID_PARAMS,
                ..
            }
        )
    }

    /// Адаптер не поддерживает метод (`-32601`): функция просто недоступна, это не сбой.
    pub fn is_unsupported(&self) -> bool {
        matches!(
            self,
            Self::Rpc {
                code: CODE_NO_METHOD,
                ..
            }
        )
    }
}

/// Команда запуска файла адаптера по расширению (без учёта регистра).
///
/// `.exe` — напрямую; `.py` — `python <файл>`; `.cmd`/`.bat` — напрямую (стандартная библиотека
/// сама вызывает `cmd.exe` с правильным экранированием); `.ps1` —
/// `powershell -NoProfile -ExecutionPolicy Bypass -File <файл>`; иначе — напрямую.
/// Относительный путь приводится к абсолютному. Рабочая папка — папка файла.
/// На Windows окно консоли не показывается.
pub fn command_for(path: &Path) -> Command {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let path = abs.as_path();
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let mut cmd = match ext.as_str() {
        "py" => {
            let mut c = Command::new("python");
            c.arg(path);
            c
        }
        "ps1" => {
            let mut c = Command::new("powershell");
            c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
                .arg(path);
            c
        }
        _ => Command::new(path),
    };
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        cmd.current_dir(dir);
    }
    hide_console(&mut cmd);
    cmd
}

#[cfg(windows)]
fn hide_console(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console(_cmd: &mut Command) {}

/// Один вызов адаптера: см. `docs/adapters.md`.
///
/// Запускает процесс, пишет одну строку запроса в stdin и закрывает его, читает первую
/// строку, начинающуюся с `{`, из stdout. Таймаут и отмена завершают процесс принудительно.
pub fn call(
    path: &Path,
    method: &str,
    params: Value,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<Value, AdapterError> {
    call_with_env(path, method, params, timeout, cancel, &[])
}

/// То же, что [`call`], но с дополнительными переменными окружения процесса адаптера.
#[doc(hidden)]
pub fn call_with_env(
    path: &Path,
    method: &str,
    params: Value,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    envs: &[(&str, &str)],
) -> Result<Value, AdapterError> {
    let stop = || cancel.is_some_and(|c| c.load(Ordering::SeqCst));
    call_until(path, method, params, timeout, &stop, envs)
}

/// Вызов до ответа, таймаута или пока `stop` не вернёт `true` (тогда процесс завершается).
fn call_until(
    path: &Path,
    method: &str,
    params: Value,
    timeout: Duration,
    stop: &dyn Fn() -> bool,
    envs: &[(&str, &str)],
) -> Result<Value, AdapterError> {
    // Отменён ещё до запуска (ждал очереди): процесс не нужен.
    if stop() {
        return Err(AdapterError::Cancelled);
    }
    let mut line =
        json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
    line.push('\n');

    let mut cmd = command_for(path);
    cmd.envs(envs.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| AdapterError::Spawn(e.to_string()))?;
    // Задание живёт до конца вызова; процесс уже завершён к моменту его закрытия.
    let mut job = job::attach(&child);

    if let Some(mut stdin) = child.stdin.take() {
        // Запись в отдельном потоке: адаптер, который не читает stdin, не должен задержать вызов
        // мимо таймаута. Закрытие stdin (конец потока) сообщает адаптеру конец запроса.
        thread::spawn(move || {
            if let Err(e) = stdin.write_all(line.as_bytes()) {
                log::debug!("адаптер не принял запрос: {e}");
            }
        });
    }

    let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    // сигнал «stderr дочитан» — перед снимком журнала ошибки (см. `stderr_after_exit`)
    let (stderr_done_tx, stderr_done_rx) = mpsc::channel::<()>();
    if let Some(stderr) = child.stderr.take() {
        let buf = Arc::clone(&stderr_buf);
        thread::spawn(move || {
            pump_stderr(stderr, &buf);
            let _ = stderr_done_tx.send(());
        });
    } else {
        drop(stderr_done_tx);
    }

    let (tx, rx) = mpsc::channel::<Option<String>>();
    if let Some(stdout) = child.stdout.take() {
        thread::spawn(move || pump_stdout(stdout, &tx));
    }

    let deadline = Instant::now() + timeout;
    let response = loop {
        if stop() {
            kill_and_reap(&mut child, job.take());
            return Err(AdapterError::Cancelled);
        }
        let now = Instant::now();
        if now >= deadline {
            kill_and_reap(&mut child, job.take());
            return Err(AdapterError::Timeout);
        }
        match rx.recv_timeout(POLL.min(deadline - now)) {
            Ok(msg) => break msg,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break None,
        }
    };

    match response {
        Some(text) => {
            if wait_exit(&mut child, EXIT_GRACE).is_none() {
                kill_and_reap(&mut child, job.take());
            }
            parse_response(&text)
        }
        None => match wait_exit(&mut child, EXIT_GRACE) {
            Some(status) => Err(AdapterError::Exited {
                code: status.code(),
                stderr: stderr_after_exit(&stderr_done_rx, &stderr_buf),
            }),
            None => {
                kill_and_reap(&mut child, job.take());
                Err(AdapterError::Timeout)
            }
        },
    }
}

/// Лимит одной строки stdout: ответ с большим плейлистом длинный, но не бесконечный.
const MAX_STDOUT_LINE: usize = 16 * 1024 * 1024;
/// Лимит одной строки stderr: журнал адаптера обрезается, а не копится в памяти.
const MAX_STDERR_LINE: usize = 64 * 1024;
/// Сколько ждать дочитывания stderr после выхода адаптера (если внук держит трубу открытой — не дольше).
const STDERR_GRACE: Duration = Duration::from_millis(500);

/// Читает одну строку (до `\n`) не длиннее `max` байт. Хвост слишком длинной строки отбрасывается,
/// не удерживаясь в памяти. Возвращает число прочитанных байт и флаг «строка обрезана».
fn read_line_capped<R: BufRead>(reader: &mut R, out: &mut Vec<u8>, max: usize) -> io::Result<(usize, bool)> {
    out.clear();
    let n = (&mut *reader).take(max as u64).read_until(b'\n', out)?;
    if n < max || out.last() == Some(&b'\n') {
        return Ok((n, false));
    }
    // Строка длиннее лимита: пропускаем остаток до перевода строки.
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            break;
        }
        match avail.iter().position(|&b| b == b'\n') {
            Some(pos) => {
                reader.consume(pos + 1);
                break;
            }
            None => {
                let len = avail.len();
                reader.consume(len);
            }
        }
    }
    Ok((n, true))
}

/// Читает stderr адаптера построчно: пишет в лог и сохраняет до [`STDERR_LIMIT`] байт.
fn pump_stderr(stderr: impl Read, buf: &Mutex<Vec<u8>>) {
    let mut reader = BufReader::new(stderr);
    let mut raw = Vec::new();
    loop {
        match read_line_capped(&mut reader, &mut raw, MAX_STDERR_LINE) {
            Ok((0, _)) | Err(_) => break,
            Ok(_) => {}
        }
        let text = String::from_utf8_lossy(&raw);
        let text = text.trim_end();
        log::debug!("adapter stderr: {text}");
        let mut saved = lock(buf);
        let mut data = text.as_bytes().to_vec();
        data.push(b'\n');
        let room = STDERR_LIMIT.saturating_sub(saved.len());
        let mut end = room.min(data.len());
        // Не разрезаем многобайтовый символ UTF-8 при обрезке строки.
        if end < data.len() {
            while !text.is_char_boundary(end) {
                end -= 1;
            }
        }
        saved.extend_from_slice(&data[..end]);
    }
}

/// Читает stdout до первой строки, начинающейся с `{`, и отправляет её (или `None` при EOF).
fn pump_stdout(stdout: impl Read, tx: &mpsc::Sender<Option<String>>) {
    let mut reader = BufReader::new(stdout);
    let mut raw = Vec::new();
    let found = loop {
        match read_line_capped(&mut reader, &mut raw, MAX_STDOUT_LINE) {
            Ok((0, _)) | Err(_) => break None,
            // Слишком длинная строка не может быть ответом: пропускаем её.
            Ok((_, true)) => continue,
            Ok(_) => {}
        }
        let text = String::from_utf8_lossy(&raw);
        let trimmed = text.trim();
        if trimmed.starts_with('{') {
            break Some(trimmed.to_owned());
        }
    };
    let _ = tx.send(found);
}

/// Ждёт завершения процесса до `limit`; `None`, если он ещё работает.
fn wait_exit(child: &mut Child, limit: Duration) -> Option<ExitStatus> {
    let until = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {}
            Err(_) => return None,
        }
        if Instant::now() >= until {
            return None;
        }
        thread::sleep(POLL);
    }
}

fn kill_and_reap<T>(child: &mut Child, job: Option<T>) {
    // Сначала закрываем задание, чтобы сработал KILL_ON_JOB_CLOSE.
    drop(job);
    let _ = child.kill();
    let _ = wait_exit(child, KILL_GRACE);
}

/// Ждёт дочитывания stderr (не дольше [`STDERR_GRACE`]) и возвращает журнал. Без ожидания поток чтения
/// мог ещё не записать последние строки адаптера, который только что завершился с ошибкой.
fn stderr_after_exit(done: &mpsc::Receiver<()>, buf: &Mutex<Vec<u8>>) -> String {
    let _ = done.recv_timeout(STDERR_GRACE);
    snapshot(buf)
}

fn snapshot(buf: &Mutex<Vec<u8>>) -> String {
    String::from_utf8_lossy(&lock(buf)).into_owned()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Разбирает строку ответа: `error` → [`AdapterError::Rpc`], без `result` → `BadResponse`.
fn parse_response(text: &str) -> Result<Value, AdapterError> {
    let mut v: Value =
        serde_json::from_str(text).map_err(|e| AdapterError::BadResponse(e.to_string()))?;
    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
        return match (
            err.get("code").and_then(Value::as_i64),
            err.get("message").and_then(Value::as_str),
        ) {
            (Some(code), Some(message)) => Err(AdapterError::Rpc {
                code,
                message: message.to_owned(),
            }),
            _ => Err(AdapterError::BadResponse(
                "некорректный объект ошибки".to_owned(),
            )),
        };
    }
    v.get_mut("result")
        .map(std::mem::take)
        .ok_or_else(|| AdapterError::BadResponse("нет поля result".to_owned()))
}

/// Описание адаптера (`adapter.capabilities`).
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct Capabilities {
    /// Название адаптера.
    pub name: String,
    /// Версия адаптера.
    #[serde(default)]
    pub version: String,
    /// Версия протокола, которую реализует адаптер.
    #[serde(default)]
    pub protocol: u32,
    /// Сервисы, которые адаптер умеет обслуживать.
    pub services: Vec<ServiceInfo>,
}

/// Один сервис адаптера.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct ServiceInfo {
    /// Идентификатор сервиса (латиница, цифры, `-`, `_`).
    pub id: String,
    /// Название для интерфейса.
    pub title: String,
    /// Есть ли у сервиса вход в аккаунт.
    #[serde(default)]
    pub account: bool,
    /// Поддерживается ли поиск.
    #[serde(default = "default_true")]
    pub search: bool,
    /// Протокол 1.2: есть ли коллекции аккаунта (`adapter.collections`).
    #[serde(default)]
    pub collections: bool,
    /// Протокол 1.2: есть ли открытие плейлиста по id или ссылке (`adapter.playlist`).
    #[serde(default)]
    pub playlists: bool,
    /// Протокол 1.3: есть ли поиск публичных плейлистов (`adapter.search_playlists`).
    #[serde(default)]
    pub playlist_search: bool,
}

fn default_true() -> bool {
    true
}

/// Трек из результата поиска.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct AdapterTrack {
    /// Идентификатор трека внутри сервиса (передаётся в `resolve`).
    pub id: String,
    /// Название трека.
    pub title: String,
    /// Исполнитель.
    #[serde(default)]
    pub artist: String,
    /// Альбом.
    pub album: Option<String>,
    /// Длительность в миллисекундах.
    pub duration_ms: Option<u64>,
    /// Ссылка на обложку.
    pub cover_url: Option<String>,
    /// Ссылка на страницу трека.
    pub page_url: Option<String>,
    /// Можно ли скачать файл для офлайна.
    #[serde(default)]
    pub downloadable: bool,
}

/// Прямая ссылка на звук или готовый файл (`adapter.resolve`).
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct Resolved {
    /// Адрес для HTTP GET (`http://` или `https://`). Пусто, если задан `file`.
    #[serde(default)]
    pub url: String,
    /// Протокол 1.1: абсолютный путь к уже скачанному адаптером файлу (вместо `url`).
    /// Ядро принимает файлы только из своей папки для адаптеров.
    #[serde(default)]
    pub file: Option<String>,
    /// Заголовки запроса.
    #[serde(default)]
    pub headers: std::collections::BTreeMap<String, String>,
    /// Расширение файла без точки.
    pub ext: String,
    /// Размер в байтах, если известен.
    pub size: Option<u64>,
    /// Протокол 1.4: скачивать `url` запросами Range по столько байт (длинный ответ сервер придерживает).
    #[serde(default)]
    pub range_bytes: Option<u64>,
    /// Протокол 1.4: куски HLS подряд (заголовок и фрагменты) вместо одного файла; `url` — первый из них.
    #[serde(default)]
    pub parts: Vec<String>,
    /// Протокол 1.4: полная длительность для `parts`.
    #[serde(default)]
    pub duration_ms: Option<u64>,
}

/// Состояние входа в аккаунт сервиса.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct AccountStatus {
    /// Подключён ли аккаунт.
    pub connected: bool,
    /// Имя пользователя, если известно.
    pub display_name: Option<String>,
}

/// Вид коллекции аккаунта.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CollectionKind {
    /// Понравившиеся треки.
    Likes,
    /// Плейлист аккаунта.
    Playlist,
}

/// Коллекция аккаунта (протокол 1.2, `adapter.collections`).
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct Collection {
    /// Идентификатор; для `adapter.playlist` передаётся как есть.
    pub id: String,
    /// Название для интерфейса.
    pub title: String,
    /// Вид коллекции.
    pub kind: CollectionKind,
    /// Число треков, если известно.
    #[serde(default)]
    pub count: Option<u32>,
}

/// Плейлист по ссылке или id (протокол 1.2, `adapter.playlist`). Треки — как в поиске.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct PlaylistDump {
    /// Название плейлиста.
    #[serde(default)]
    pub title: String,
    /// Треки (не больше 2000).
    pub tracks: Vec<AdapterTrack>,
}

/// Плейлист из поиска плейлистов (`adapter.search_playlists`, протокол 1.3).
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct AdapterPlaylist {
    /// Ссылка на плейлист (нормализована адаптером).
    pub url: String,
    /// Название плейлиста.
    pub title: String,
    /// Владелец: канал или загрузчик.
    #[serde(default)]
    pub owner: String,
    /// Число треков, если известно.
    #[serde(default)]
    pub track_count: Option<u32>,
    /// Ссылка на обложку.
    #[serde(default)]
    pub cover: Option<String>,
}

#[derive(Deserialize)]
struct TracksEnvelope {
    tracks: Vec<AdapterTrack>,
}

#[derive(Deserialize)]
struct PlaylistsEnvelope {
    playlists: Vec<AdapterPlaylist>,
}

#[derive(Deserialize)]
struct CollectionsEnvelope {
    collections: Vec<Collection>,
}

fn parse_result<T: DeserializeOwned>(v: Value) -> Result<T, AdapterError> {
    serde_json::from_value(v).map_err(|e| AdapterError::BadResponse(e.to_string()))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn valid_ext(ext: &str) -> bool {
    (1..=8).contains(&ext.len())
        && ext
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// Состояние предохранителя.
#[derive(Debug, Default)]
struct Breaker {
    /// Ошибок подряд.
    failures: u32,
    /// До какого момента предохранитель открыт.
    open_until: Option<Instant>,
}

/// Адаптер по пути к файлу с предохранителем.
///
/// После нескольких ошибок подряд вызовы сразу возвращают [`AdapterError::CircuitOpen`]
/// на время паузы. «Нужен вход» и отмену ошибками не считаем.
#[derive(Debug)]
pub struct Adapter {
    path: PathBuf,
    breaker: Mutex<Breaker>,
    max_failures: u32,
    cooldown: Duration,
    envs: Vec<(String, String)>,
    /// Адаптер удалён: идущие вызовы прерываются, новые не запускаются.
    closed: AtomicBool,
}

impl Adapter {
    /// Адаптер с предохранителем по умолчанию (3 ошибки, пауза 60 с).
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self::build(path.into(), BREAKER_FAILURES, BREAKER_COOLDOWN, Vec::new())
    }

    /// Адаптер с заданными параметрами предохранителя.
    pub fn with_breaker(path: impl Into<PathBuf>, failures: u32, cooldown: Duration) -> Self {
        Self::build(path.into(), failures, cooldown, Vec::new())
    }

    /// Адаптер с дополнительными переменными окружения (для тестов).
    #[doc(hidden)]
    pub fn with_env(path: impl Into<PathBuf>, envs: Vec<(String, String)>) -> Self {
        Self::build(path.into(), BREAKER_FAILURES, BREAKER_COOLDOWN, envs)
    }

    fn build(
        path: PathBuf,
        max_failures: u32,
        cooldown: Duration,
        envs: Vec<(String, String)>,
    ) -> Self {
        Self {
            path,
            breaker: Mutex::new(Breaker::default()),
            max_failures,
            cooldown,
            envs,
            closed: AtomicBool::new(false),
        }
    }

    /// Прерывает все идущие вызовы (процессы завершаются) и не даёт запускать новые.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    /// Путь к файлу адаптера.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Описание адаптера и его сервисов. Проверяет, что сервисы есть и их id корректны.
    pub fn capabilities(&self) -> Result<Capabilities, AdapterError> {
        let v = self.invoke("adapter.capabilities", json!({}), TIMEOUT_DEFAULT, None)?;
        let caps: Capabilities = parse_result(v)?;
        if caps.services.is_empty() {
            return Err(AdapterError::BadResponse("нет сервисов".to_owned()));
        }
        if let Some(bad) = caps.services.iter().find(|s| !valid_id(&s.id)) {
            return Err(AdapterError::BadResponse(format!(
                "недопустимый id сервиса: {}",
                bad.id
            )));
        }
        Ok(caps)
    }

    /// Поиск треков в сервисе (`result.tracks`).
    pub fn search(
        &self,
        service: &str,
        query: &str,
        limit: usize,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<AdapterTrack>, AdapterError> {
        let params = json!({"service": service, "query": query, "limit": limit});
        let v = self.invoke("adapter.search", params, TIMEOUT_SEARCH, cancel)?;
        let envelope: TracksEnvelope = parse_result(v)?;
        Ok(envelope.tracks)
    }

    /// Поиск публичных плейлистов по запросу (`result.playlists`, протокол 1.3).
    /// Старый адаптер без метода (`-32601`) — пустой список, это не ошибка.
    pub fn search_playlists(
        &self,
        service: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<AdapterPlaylist>, AdapterError> {
        let params = json!({"service": service, "query": query, "limit": limit});
        match self.invoke("adapter.search_playlists", params, TIMEOUT_DEFAULT, None) {
            Ok(v) => {
                let envelope: PlaylistsEnvelope = parse_result(v)?;
                Ok(envelope.playlists)
            }
            Err(e) if e.is_unsupported() => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    /// Прямая ссылка на звук или файл для трека. Проверяет `url`/`file` и `ext`.
    /// `direct` (протокол 1.4) — просьба отдать ссылку, а не скачивать файл: музыка начнётся раньше.
    pub fn resolve(
        &self,
        service: &str,
        id: &str,
        direct: bool,
        cancel: Option<&AtomicBool>,
    ) -> Result<Resolved, AdapterError> {
        let mut params = json!({"service": service, "id": id});
        if direct {
            params["direct"] = json!(true);
        }
        let v = self.invoke("adapter.resolve", params, TIMEOUT_RESOLVE, cancel)?;
        let resolved: Resolved = parse_result(v)?;
        match &resolved.file {
            Some(f) if !std::path::Path::new(f).is_absolute() => {
                return Err(AdapterError::BadResponse("путь к файлу не абсолютный".to_owned()));
            }
            Some(_) => {}
            None if !(resolved.url.starts_with("http://") || resolved.url.starts_with("https://")) => {
                return Err(AdapterError::BadResponse("ссылка на звук не http(s)".to_owned()));
            }
            None => {}
        }
        if resolved.parts.iter().any(|u| !(u.starts_with("http://") || u.starts_with("https://"))) {
            return Err(AdapterError::BadResponse("кусок звука не http(s)".to_owned()));
        }
        if !valid_ext(&resolved.ext) {
            return Err(AdapterError::BadResponse(format!(
                "недопустимое расширение: {}",
                resolved.ext
            )));
        }
        Ok(resolved)
    }

    /// Состояние входа в аккаунт сервиса.
    pub fn account_status(&self, service: &str) -> Result<AccountStatus, AdapterError> {
        let v = self.invoke(
            "adapter.account.status",
            json!({"service": service}),
            TIMEOUT_DEFAULT,
            None,
        )?;
        parse_result(v)
    }

    /// Вход в аккаунт: адаптер сам открывает браузер или просит cookies.
    /// `profile` (протокол 1.3, только SoundCloud) передаётся в параметрах, если задан.
    pub fn account_connect(
        &self,
        service: &str,
        profile: Option<&str>,
        cancel: Option<&AtomicBool>,
    ) -> Result<AccountStatus, AdapterError> {
        let mut params = json!({"service": service});
        if let Some(profile) = profile {
            params["profile"] = json!(profile);
        }
        let v = self.invoke("adapter.account.connect", params, TIMEOUT_CONNECT, cancel)?;
        parse_result(v)
    }

    /// Выход из аккаунта: адаптер удаляет свои данные входа.
    pub fn account_disconnect(&self, service: &str) -> Result<(), AdapterError> {
        self.invoke(
            "adapter.account.disconnect",
            json!({"service": service}),
            TIMEOUT_DEFAULT,
            None,
        )
        .map(|_| ())
    }

    /// Коллекции аккаунта: понравившиеся и плейлисты (протокол 1.2). `-32601` — сервис их не даёт.
    pub fn collections(&self, service: &str) -> Result<Vec<Collection>, AdapterError> {
        let v = self.invoke(
            "adapter.collections",
            json!({"service": service}),
            TIMEOUT_DEFAULT,
            None,
        )?;
        let envelope: CollectionsEnvelope = parse_result(v)?;
        Ok(envelope.collections)
    }

    /// Плейлист по id коллекции или по ссылке пользователя (протокол 1.2).
    pub fn playlist(
        &self,
        service: &str,
        id_or_url: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<PlaylistDump, AdapterError> {
        let params = json!({"service": service, "id_or_url": id_or_url});
        let v = self.invoke("adapter.playlist", params, TIMEOUT_PLAYLIST, cancel)?;
        parse_result(v)
    }

    /// Произвольный вызов метода с таймаутом по умолчанию. Только для диагностики и тестов.
    #[doc(hidden)]
    pub fn call_raw(&self, method: &str, params: Value) -> Result<Value, AdapterError> {
        self.invoke(method, params, TIMEOUT_DEFAULT, None)
    }

    /// Вызов через предохранитель.
    fn invoke(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value, AdapterError> {
        self.gate()?;
        let envs: Vec<(&str, &str)> = self
            .envs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let stop = || self.closed.load(Ordering::SeqCst) || cancel.is_some_and(|c| c.load(Ordering::SeqCst));
        let result = call_until(&self.path, method, params, timeout, &stop, &envs);
        self.record(&result);
        result
    }

    /// Пропускает вызов, если предохранитель открыт.
    fn gate(&self) -> Result<(), AdapterError> {
        let mut b = lock(&self.breaker);
        if let Some(until) = b.open_until {
            if Instant::now() < until {
                return Err(AdapterError::CircuitOpen);
            }
            b.open_until = None;
            b.failures = 0;
        }
        Ok(())
    }

    /// Учитывает результат вызова в предохранителе.
    fn record(&self, result: &Result<Value, AdapterError>) {
        let mut b = lock(&self.breaker);
        match result {
            Ok(_) => b.failures = 0,
            // Отказ по самому запросу (нужен вход, не найдено, 403, неверная ссылка) и отмена — не сбои
            // адаптера: несколько закрытых треков подряд не должны отключать все его сервисы.
            Err(e) if e.is_request_refusal() || matches!(e, AdapterError::Cancelled) => {}
            Err(_) => {
                b.failures += 1;
                if b.failures >= self.max_failures {
                    b.failures = 0;
                    b.open_until = Some(Instant::now() + self.cooldown);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capped_line_drops_overlong_tail_and_keeps_next_line() {
        // Маленький буфер проверяет цикл пропуска хвоста через fill_buf.
        let mut data = vec![b'x'; 1000];
        data.extend_from_slice(b"\n{\"ok\":1}\n");
        let mut reader = BufReader::with_capacity(8, &data[..]);
        let mut raw = Vec::new();
        assert_eq!(read_line_capped(&mut reader, &mut raw, 10).unwrap(), (10, true));
        assert_eq!(read_line_capped(&mut reader, &mut raw, 10).unwrap(), (9, false));
        assert_eq!(raw, b"{\"ok\":1}\n");
        assert_eq!(read_line_capped(&mut reader, &mut raw, 10).unwrap(), (0, false));
    }

    #[test]
    fn capped_line_without_newline_reads_at_most_limit() {
        // Поток без перевода строки не должен удерживаться в памяти целиком.
        let data = vec![b'y'; 5000];
        let mut reader = BufReader::with_capacity(16, &data[..]);
        let mut raw = Vec::new();
        assert_eq!(read_line_capped(&mut reader, &mut raw, 100).unwrap(), (100, true));
        assert!(raw.len() <= 100);
    }

    #[test]
    fn stderr_is_read_before_exit_snapshot() {
        // Адаптер пишет в stderr с задержкой и сразу выходит: журнал ошибки должен дождаться этих строк.
        struct Slow(Option<&'static [u8]>);
        impl Read for Slow {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                thread::sleep(Duration::from_millis(50));
                match self.0.take() {
                    Some(data) => {
                        buf[..data.len()].copy_from_slice(data);
                        Ok(data.len())
                    }
                    None => Ok(0),
                }
            }
        }
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let writer = Arc::clone(&buf);
        thread::spawn(move || {
            pump_stderr(Slow(Some(b"boom\n")), &writer);
            let _ = done_tx.send(());
        });
        assert!(stderr_after_exit(&done_rx, &buf).contains("boom"));
    }

    #[test]
    fn pump_stderr_truncates_on_char_boundary() {
        // Нечётная длина строки из двухбайтовой кириллицы: на границе STDERR_LIMIT байт
        // следующая буква не должна быть разрезана пополам.
        let mut input = vec![b'a'];
        input.extend_from_slice("я".repeat(STDERR_LIMIT).as_bytes());
        input.push(b'\n');
        let buf = Mutex::new(Vec::<u8>::new());
        pump_stderr(&input[..], &buf);
        let saved = lock(&buf);
        assert!(saved.len() <= STDERR_LIMIT);
        let text = std::str::from_utf8(&saved).expect("stderr должен оставаться валидным UTF-8");
        assert_eq!(text.len(), STDERR_LIMIT - 1);
    }
}
