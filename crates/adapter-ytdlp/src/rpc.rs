//! JSON-RPC: разбор запроса, диспетчер методов, ошибки с кодами протокола (docs/adapters.md).

use std::fmt::Display;
use std::path::PathBuf;
use std::time::SystemTime;

use serde_json::{Value, json};

use crate::logic::{self, Opts};
use crate::{config, deezer, files, mp4, spotify, ytdlp, ytmusic};

pub const NEED_LOGIN: i64 = -32001;
pub const NOT_FOUND: i64 = -32002;
pub const NO_METHOD: i64 = -32601;
pub const UNKNOWN_SERVICE: i64 = -32602;
pub const GENERAL: i64 = -32000;
/// Подсказка, если в `adapter.account.connect` для SoundCloud не передан понятный профиль (протокол 1.3).
const PROFILE_HINT: &str = "Укажите профиль SoundCloud: ссылку вида soundcloud.com/имя или имя пользователя";
/// То же для канала YouTube (вход по профилю без cookies).
const CHANNEL_HINT: &str = "Укажите канал YouTube: ссылку вида youtube.com/@имя или @имя";

#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }
}

pub fn log(msg: impl Display) {
    eprintln!("[zerodb-ytdlp] {msg}");
}

/// Разбирает одну строку запроса и возвращает ответ (result или error).
pub fn handle(line: &str) -> Value {
    let req: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            log(format!("unexpected {e}"));
            let err = RpcError::new(GENERAL, logic::clip(&e.to_string(), 500));
            return error_response(&Value::Null, &err);
        }
    };
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = match req.get("params") {
        Some(p) if !p.is_null() => p.clone(),
        _ => json!({}),
    };
    match dispatch(method, &params) {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(e) => {
            log(format!("error {} {}", e.code, e.message));
            error_response(&id, &e)
        }
    }
}

fn error_response(id: &Value, e: &RpcError) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": e.code, "message": e.message}})
}

fn dispatch(method: &str, params: &Value) -> Result<Value, RpcError> {
    match method {
        "adapter.capabilities" => Ok(capabilities()),
        "adapter.search" => search(params),
        "adapter.resolve" => resolve(params),
        "adapter.account.status" => account_status(params),
        "adapter.account.connect" => account_connect(params),
        "adapter.account.disconnect" => account_disconnect(params),
        "adapter.collections" => collections(params),
        "adapter.playlist" => playlist(params),
        other =>Err(RpcError::new(NO_METHOD, format!("метод не поддерживается: {other}"))),
    }
}

fn str_field<'a>(params: &'a Value, key: &str) -> &'a str {
    params.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Разбор JSON из stdout yt-dlp.
fn parse_output(s: &str) -> Result<Value, RpcError> {
    serde_json::from_str(s.trim()).map_err(|_| RpcError::new(GENERAL, "не удалось разобрать ответ yt-dlp"))
}

/// Последняя непустая строка (`-j` печатает по JSON на строку).
fn last_line(s: &str) -> &str {
    s.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("")
}

fn capabilities() -> Value {
    json!({
        "name": logic::NAME,
        "version": logic::VERSION,
        "protocol": 1,
        "services": [
            {"id": "youtube", "title": "YouTube", "account": true, "search": true,
             "collections": true, "playlists": true},
            {"id": "soundcloud", "title": "SoundCloud", "account": true, "search": true,
             "collections": true, "playlists": true},
            {"id": "deezer", "title": "Deezer", "account": false, "search": true,
             "collections": false, "playlists": true},
            {"id": "ytmusic", "title": "YouTube Music", "account": false, "search": true,
             "collections": false, "playlists": false},
            {"id": "spotify", "title": "Spotify", "account": false, "search": false,
             "collections": false, "playlists": true},
        ],
    })
}

fn search(params: &Value) -> Result<Value, RpcError> {
    let service = logic::check_service(params)?;
    let query = str_field(params, "query").trim();
    if query.is_empty() {
        return Ok(json!({"tracks": []}));
    }
    let limit = logic::search_limit(params.get("limit"));
    match service {
        "deezer" => return deezer::search(query, limit),
        "ytmusic" => return ytmusic::search(query, limit),
        "spotify" => return Ok(json!({"tracks": []})),
        _ => {}
    }
    let exe = ytdlp::exe()?;
    let cfg = config::load(&config::path());
    let opts = Opts {
        flat: true,
        cookies: config::cookie_args(&cfg, service),
        deno: ytdlp::deno(),
        ..Default::default()
    };
    let target = format!("{}{limit}:{query}", logic::search_prefix(service));
    let info = parse_output(&ytdlp::run_opts(&exe, &opts, &target)?)?;
    let tracks: Vec<Value> = info
        .get("entries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|e| !e.is_null())
        .filter_map(|e| logic::to_track(service, e))
        .collect();
    Ok(json!({"tracks": tracks}))
}

fn resolve(params: &Value) -> Result<Value, RpcError> {
    let service = logic::check_service(params)?;
    let tid = str_field(params, "id");
    if tid.is_empty() {
        return Err(RpcError::new(NOT_FOUND, "пустой идентификатор"));
    }
    match service {
        "youtube" | "ytmusic" => {
            if !tid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
                return Err(RpcError::new(NOT_FOUND, "неверный id видео"));
            }
            let stem = format!("{service}-{tid}");
            if let Some(ready) = files::reuse(&stem) {
                return Ok(ready);
            }
            download(&format!("https://www.youtube.com/watch?v={tid}"), "youtube", &stem)
        }
        // треки плейлистов Spotify найдены в каталоге Deezer: id — это id трека Deezer
        "deezer" | "spotify" => resolve_deezer(tid),
        _ => download(tid, service, &format!("{service}-%(id)s")),
    }
}

/// Deezer: сведения о треке из каталога → подбор видео на YouTube по длительности → скачивание.
fn resolve_deezer(tid: &str) -> Result<Value, RpcError> {
    // Тот же трек недавно скачан: ни каталог Deezer, ни поиск YouTube не нужны.
    let digits: String = tid.chars().filter(char::is_ascii_digit).collect();
    if let Some(ready) = files::reuse(&format!("deezer-{digits}")) {
        return Ok(ready);
    }
    let info = deezer::track_info(tid)?;
    let exe = ytdlp::exe()?;
    let cfg = config::load(&config::path());
    let opts = Opts {
        flat: true,
        cookies: config::cookie_args(&cfg, "youtube"),
        deno: ytdlp::deno(),
        ..Default::default()
    };
    let target = format!("ytsearch8:{}", deezer::youtube_query(&info));
    let found = parse_output(&ytdlp::run_opts(&exe, &opts, &target)?)?;
    let entries = found.get("entries").and_then(Value::as_array).cloned().unwrap_or_default();
    let vid = deezer::pick_candidate(&info, &entries).ok_or_else(|| {
        RpcError::new(NOT_FOUND, format!("Не нашёл на YouTube «{}» подходящей длительности", deezer::youtube_query(&info)))
    })?;
    log(format!("deezer {tid} -> youtube {vid}"));
    download(&format!("https://www.youtube.com/watch?v={vid}"), "youtube", &format!("deezer-{digits}"))
}

/// Скачивает `url` в папку файлов адаптера (`<stem>.<ext>`); `cookie_service` — чьи cookies взять.
fn download(url: &str, cookie_service: &str, stem: &str) -> Result<Value, RpcError> {
    let dir = files::files_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|e| RpcError::new(GENERAL, format!("не удалось создать папку: {e}")))?;
    files::cleanup_old_files(&dir, SystemTime::now());
    let exe = ytdlp::exe()?;
    let cfg = config::load(&config::path());
    let outtmpl = dir.join(format!("{stem}.%(ext)s"));
    let opts = Opts {
        format: Some(logic::format_for(cookie_service).to_owned()),
        outtmpl: Some(outtmpl.to_string_lossy().into_owned()),
        cookies: config::cookie_args(&cfg, cookie_service),
        deno: ytdlp::deno(),
        extra: logic::download_extra(),
        ..Default::default()
    };
    let info = parse_output(last_line(&ytdlp::run_opts(&exe, &opts, url)?))?;
    let path = ["_filename", "filename"]
        .iter()
        .find_map(|k| info.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()))
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .ok_or_else(|| RpcError::new(GENERAL, "yt-dlp не сохранил файл"))?;

    let ext = logic::ext_of(&path);
    if !logic::is_playable(&ext) {
        let _ = std::fs::remove_file(&path);
        let shown = if ext.is_empty() { "?" } else { ext.as_str() };
        return Err(RpcError::new(GENERAL, format!("формат {shown} ZeroDB не играет")));
    }
    if ext == "m4a" || ext == "mp4" {
        let duration = info.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
        let fixed = mp4::fix_file(&path, duration)
            .map_err(|e| RpcError::new(GENERAL, format!("не удалось поправить длительность: {e}")))?;
        if fixed {
            log(format!("duration fixed {}", path.display()));
        }
    }
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let abs = std::path::absolute(&path).unwrap_or_else(|_| path.clone());
    Ok(json!({"file": abs.to_string_lossy(), "ext": ext, "size": size}))
}

/// Сервисы со входом: YouTube (cookies браузера) и SoundCloud (публичный профиль, протокол 1.3).
/// У остальных — `-32601`.
fn account_service(params: &Value) -> Result<&'static str, RpcError> {
    match logic::check_service(params)? {
        "youtube" => Ok("youtube"),
        "soundcloud" => Ok("soundcloud"),
        _ => Err(RpcError::new(NO_METHOD, "у этого сервиса нет входа")),
    }
}

fn account_status(params: &Value) -> Result<Value, RpcError> {
    let service = account_service(params)?;
    Ok(config::status(&config::load(&config::path()), service))
}

/// `adapter.account.connect`: YouTube — браузер с cookies; SoundCloud — параметр `profile` (протокол 1.3).
fn account_connect(params: &Value) -> Result<Value, RpcError> {
    match account_service(params)? {
        "soundcloud" => connect_soundcloud(str_field(params, "profile")),
        // профиль (канал) — открытые плейлисты без cookies; без профиля — cookies браузера
        _ if !str_field(params, "profile").trim().is_empty() => connect_youtube_channel(str_field(params, "profile")),
        _ => connect_youtube(),
    }
}

/// Профиль SoundCloud проверяется плоским запросом понравившихся; при успехе сохраняем `{"user": …}`.
fn connect_soundcloud(profile: &str) -> Result<Value, RpcError> {
    let user = logic::soundcloud_user(profile).ok_or_else(|| RpcError::new(UNKNOWN_SERVICE, PROFILE_HINT))?;
    let exe = ytdlp::exe()?;
    let opts = Opts {
        flat: true,
        extra: vec!["--playlist-items".into(), "1".into()],
        ..Default::default()
    };
    if !ytdlp::succeeds(&exe, &logic::cli_args(&opts, &logic::soundcloud_likes_url(&user))) {
        return Err(RpcError::new(GENERAL, format!("Не нашёл профиль SoundCloud «{user}» или он закрыт")));
    }
    let path = config::path();
    let mut cfg = config::load(&path);
    config::set_account(&mut cfg, "soundcloud", json!({"user": user}));
    config::save(&path, &cfg).map_err(|e| RpcError::new(GENERAL, format!("не удалось сохранить настройки: {e}")))?;
    Ok(config::status(&cfg, "soundcloud"))
}

/// Канал YouTube проверяется плоским запросом первой записи; сохраняем `{"user": имя канала, "channel": адрес}`.
fn connect_youtube_channel(profile: &str) -> Result<Value, RpcError> {
    let channel = logic::youtube_channel(profile).ok_or_else(|| RpcError::new(UNKNOWN_SERVICE, CHANNEL_HINT))?;
    let exe = ytdlp::exe()?;
    let opts = Opts {
        flat: true,
        extra: vec!["--playlist-items".into(), "1".into()],
        deno: ytdlp::deno(),
        ..Default::default()
    };
    let info = ytdlp::run_opts(&exe, &opts, &channel)
        .and_then(|out| parse_output(&out))
        .map_err(|_| RpcError::new(GENERAL, "Не нашёл такой канал YouTube"))?;
    let name = ["channel", "uploader"]
        .iter()
        .find_map(|k| info.get(*k).and_then(Value::as_str).filter(|s| !s.trim().is_empty()))
        .map(str::to_owned)
        .unwrap_or_else(|| channel.rsplit('/').next().unwrap_or("YouTube").to_owned());
    let path = config::path();
    let mut cfg = config::load(&path);
    config::set_account(&mut cfg, "youtube", json!({"user": name, "channel": channel}));
    config::save(&path, &cfg).map_err(|e| RpcError::new(GENERAL, format!("не удалось сохранить настройки: {e}")))?;
    Ok(config::status(&cfg, "youtube"))
}

/// Пробует браузеры по очереди: первый, из которого yt-dlp прочитал cookies YouTube, сохраняем.
fn connect_youtube() -> Result<Value, RpcError> {
    let exe = ytdlp::exe()?;
    let deno = ytdlp::deno();
    let path = config::path();
    for browser in logic::BROWSERS {
        let opts = Opts {
            flat: true,
            extra: vec!["--playlist-items".into(), "1".into()],
            cookies: vec!["--cookies-from-browser".into(), browser.to_owned()],
            deno: deno.clone(),
            ..Default::default()
        };
        if ytdlp::succeeds(&exe, &logic::cli_args(&opts, logic::HISTORY_URL)) {
            let mut cfg = config::load(&path);
            config::set_account(&mut cfg, "youtube", json!({"browser": browser}));
            config::save(&path, &cfg)
                .map_err(|e| RpcError::new(GENERAL, format!("не удалось сохранить настройки: {e}")))?;
            return Ok(config::status(&cfg, "youtube"));
        }
    }
    Err(RpcError::new(
        GENERAL,
        "Не нашёл браузер, где выполнен вход в YouTube. Войдите в YouTube в Firefox (или закройте Chrome/Edge — пока они открыты, cookies не читаются) и нажмите «Подключить» ещё раз.",
    ))
}

fn account_disconnect(params: &Value) -> Result<Value, RpcError> {
    let service = logic::check_service(params)?;
    let path = config::path();
    let mut cfg = config::load(&path);
    config::remove_account(&mut cfg, service);
    config::save(&path, &cfg).map_err(|e| RpcError::new(GENERAL, format!("не удалось сохранить настройки: {e}")))?;
    Ok(json!({"connected": false}))
}

/// `adapter.collections` (протокол 1.2): понравившиеся и плейлисты аккаунта YouTube;
/// SoundCloud (протокол 1.3) — «Лайки» и плейлисты публичного профиля. Без входа — `-32001`;
/// у остальных сервисов коллекций нет — `-32601`.
fn collections(params: &Value) -> Result<Value, RpcError> {
    match logic::check_service(params)? {
        "youtube" => youtube_collections(),
        "soundcloud" => soundcloud_collections(),
        _ => Err(RpcError::new(NO_METHOD, "у этого сервиса нет коллекций аккаунта")),
    }
}

fn soundcloud_collections() -> Result<Value, RpcError> {
    let cfg = config::load(&config::path());
    let Some(user) = config::account_user(&cfg, "soundcloud") else {
        return Err(RpcError::new(NEED_LOGIN, "Нужен профиль SoundCloud: подключите его в настройках аккаунтов"));
    };
    let exe = ytdlp::exe()?;
    let opts = Opts { flat: true, ..Default::default() };
    let sets = parse_output(&ytdlp::run_opts(&exe, &opts, &logic::soundcloud_sets_url(&user))?)?;
    Ok(json!({"collections": logic::soundcloud_collections(&user, &sets)}))
}

fn youtube_collections() -> Result<Value, RpcError> {
    let cfg = config::load(&config::path());
    let cookies = config::cookie_args(&cfg, "youtube");
    if cookies.is_empty()
        && let Some(channel) = config::account_channel(&cfg, "youtube")
    {
        return youtube_channel_collections(&channel);
    }
    if cookies.is_empty() {
        return Err(RpcError::new(NEED_LOGIN, "Нужен вход в аккаунт YouTube"));
    }
    let exe = ytdlp::exe()?;
    let opts = Opts {
        flat: true,
        cookies,
        deno: ytdlp::deno(),
        ..Default::default()
    };
    let info = parse_output(&ytdlp::run_opts(&exe, &opts, logic::PLAYLISTS_URL)?)?;
    Ok(json!({"collections": logic::collections_from_info(&info)}))
}

/// Открытые плейлисты канала (вход по профилю): без cookies, «Понравившихся» нет.
fn youtube_channel_collections(channel: &str) -> Result<Value, RpcError> {
    let exe = ytdlp::exe()?;
    let opts = Opts { flat: true, deno: ytdlp::deno(), ..Default::default() };
    match ytdlp::run_opts(&exe, &opts, &format!("{channel}/playlists")) {
        Ok(out) => Ok(json!({"collections": logic::youtube_channel_collections(&parse_output(&out)?)})),
        Err(e) if logic::is_no_playlists_tab(&e.message) => Ok(json!({"collections": []})),
        Err(e) => Err(e),
    }
}

/// `adapter.playlist` (протокол 1.2): id коллекции или ссылка → `{title, tracks}`.
fn playlist(params: &Value) -> Result<Value, RpcError> {
    let service = logic::check_service(params)?;
    match service {
        "deezer" => return deezer::playlist(str_field(params, "id_or_url")),
        "spotify" => return spotify::playlist(str_field(params, "id_or_url")),
        _ => {}
    }
    // ссылку проверяем до запуска yt-dlp: мусор отсекается без процесса
    let url = logic::classify_playlist_ref(service, str_field(params, "id_or_url"))?;
    let exe = ytdlp::exe()?;
    let opts = Opts {
        flat: true,
        extra: logic::playlist_extra(),
        cookies: config::cookie_args(&config::load(&config::path()), service),
        deno: ytdlp::deno(),
        ..Default::default()
    };
    let mut info = parse_output(&ytdlp::run_opts(&exe, &opts, &url)?)?;
    let missing = logic::untitled_entry_urls(&info);
    if !missing.is_empty() {
        let full = fetch_full_entries(&exe, &opts, &missing);
        logic::fill_untitled_entries(&mut info, &full);
    }
    Ok(logic::playlist_from_info(service, &info))
}

/// Сколько процессов yt-dlp догружают треки плейлиста одновременно.
const FILL_WORKERS: usize = 4;

/// Полные данные треков по ссылкам (`-j`, по JSON на строку), в [`FILL_WORKERS`] процессов.
/// Недоступные треки пропускаются.
fn fetch_full_entries(exe: &std::path::Path, opts: &Opts, urls: &[String]) -> Vec<Value> {
    let chunk = urls.len().div_ceil(FILL_WORKERS).max(1);
    let mut base: Vec<String> =
        ["-j", "--no-warnings", "--no-progress", "--ignore-errors", "--skip-download"].map(String::from).to_vec();
    base.extend(opts.cookies.iter().cloned());
    std::thread::scope(|scope| {
        let handles: Vec<_> = urls
            .chunks(chunk)
            .map(|part| {
                let mut args = base.clone();
                args.extend(part.iter().cloned());
                scope.spawn(move || ytdlp::run_partial(exe, &args).unwrap_or_default())
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().ok())
            .flat_map(|out| {
                out.lines().filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok()).collect::<Vec<_>>()
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err_code(resp: &Value) -> i64 {
        resp["error"]["code"].as_i64().unwrap_or(0)
    }

    #[test]
    fn capabilities_reply() {
        let r = handle(r#"{"jsonrpc":"2.0","id":7,"method":"adapter.capabilities"}"#);
        assert_eq!(r["id"], 7);
        assert_eq!(r["result"]["name"], "yt-dlp");
        assert_eq!(r["result"]["protocol"], 1);
        assert_eq!(r["result"]["services"][0]["id"], "youtube");
        assert_eq!(r["result"]["services"][1]["account"], true);
    }

    #[test]
    fn unknown_method_and_service() {
        assert_eq!(err_code(&handle(r#"{"id":1,"method":"adapter.nope"}"#)), NO_METHOD);
        let bad = handle(r#"{"id":2,"method":"adapter.search","params":{"service":"vk","query":"x"}}"#);
        assert_eq!(err_code(&bad), UNKNOWN_SERVICE);
        assert_eq!(bad["id"], 2);
    }

    #[test]
    fn account_only_for_youtube_and_soundcloud() {
        let r = handle(r#"{"id":3,"method":"adapter.account.status","params":{"service":"deezer"}}"#);
        assert_eq!(err_code(&r), NO_METHOD);
        // профиль проверяется до запуска yt-dlp
        let r = handle(r#"{"id":3,"method":"adapter.account.connect","params":{"service":"soundcloud"}}"#);
        assert_eq!(err_code(&r), UNKNOWN_SERVICE);
        let r = handle(r#"{"id":3,"method":"adapter.account.connect","params":{"service":"soundcloud","profile":"https://youtube.com/u"}}"#);
        assert_eq!(err_code(&r), UNKNOWN_SERVICE);
    }

    #[test]
    fn empty_query_and_empty_id_need_no_process() {
        let r = handle(r#"{"id":4,"method":"adapter.search","params":{"service":"youtube","query":"  "}}"#);
        assert_eq!(r["result"]["tracks"], json!([]));
        let r = handle(r#"{"id":5,"method":"adapter.resolve","params":{"service":"youtube","id":""}}"#);
        assert_eq!(err_code(&r), NOT_FOUND);
    }

    #[test]
    fn capabilities_report_collections_and_playlists() {
        let r = handle(r#"{"id":8,"method":"adapter.capabilities"}"#);
        let (yt, sc) = (&r["result"]["services"][0], &r["result"]["services"][1]);
        assert_eq!((yt["collections"].clone(), yt["playlists"].clone()), (json!(true), json!(true)));
        assert_eq!((sc["collections"].clone(), sc["playlists"].clone()), (json!(true), json!(true)));
    }

    #[test]
    fn collections_for_youtube_and_soundcloud_only() {
        let r = handle(r#"{"id":9,"method":"adapter.collections","params":{"service":"deezer"}}"#);
        assert_eq!(err_code(&r), NO_METHOD);
        let r = handle(r#"{"id":10,"method":"adapter.collections","params":{"service":"vk"}}"#);
        assert_eq!(err_code(&r), UNKNOWN_SERVICE);
    }

    #[test]
    fn playlist_rejects_unknown_reference_without_process() {
        let r = handle(r#"{"id":11,"method":"adapter.playlist","params":{"service":"youtube","id_or_url":"https://example.com/x"}}"#);
        assert_eq!(err_code(&r), UNKNOWN_SERVICE);
        assert_eq!(r["error"]["message"], logic::NOT_PLAYLIST);
    }

    #[test]
    fn deezer_service_without_network() {
        let r = handle(r#"{"id":12,"method":"adapter.capabilities"}"#);
        let dz = &r["result"]["services"][2];
        assert_eq!((dz["id"].clone(), dz["account"].clone(), dz["playlists"].clone()), (json!("deezer"), json!(false), json!(true)));
        let r = handle(r#"{"id":13,"method":"adapter.account.status","params":{"service":"deezer"}}"#);
        assert_eq!(err_code(&r), NO_METHOD);
        let r = handle(r#"{"id":14,"method":"adapter.collections","params":{"service":"deezer"}}"#);
        assert_eq!(err_code(&r), NO_METHOD);
        let r = handle(r#"{"id":15,"method":"adapter.playlist","params":{"service":"deezer","id_or_url":"https://example.com/x"}}"#);
        assert_eq!(err_code(&r), UNKNOWN_SERVICE);
        assert_eq!(r["error"]["message"], deezer::NOT_PLAYLIST);
        let r = handle(r#"{"id":16,"method":"adapter.resolve","params":{"service":"deezer","id":"../x"}}"#);
        assert_eq!(err_code(&r), NOT_FOUND);
        let r = handle(r#"{"id":17,"method":"adapter.search","params":{"service":"deezer","query":" "}}"#);
        assert_eq!(r["result"]["tracks"], json!([]));
    }

    #[test]
    fn bad_json_gives_general_error() {
        let r = handle("not json");
        assert_eq!(err_code(&r), GENERAL);
        assert!(r["id"].is_null());
    }
}
