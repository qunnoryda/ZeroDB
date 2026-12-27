//! Чистая логика адаптера (без сети и процессов): треки, названия, ошибки, аргументы yt-dlp.

use std::path::Path;

use serde_json::{Value, json};

use crate::rpc::{GENERAL, NEED_LOGIN, NOT_FOUND, REFUSED, RpcError, UNKNOWN_SERVICE};

pub const NAME: &str = "yt-dlp";
pub const VERSION: &str = "1.4";
/// ZeroDB играет m4a/mp4, mp3, ogg/opus, flac (без webm/mkv).
pub const PLAYABLE_EXT: [&str; 9] = ["m4a", "mp4", "mp3", "ogg", "oga", "opus", "flac", "aac", "wav"];
pub const BROWSERS: [&str; 6] = ["firefox", "chrome", "edge", "brave", "opera", "vivaldi"];
/// Страница, которая открывается только в аккаунте: по ней проверяем cookies браузера.
pub const HISTORY_URL: &str = "https://www.youtube.com/feed/history";
/// Страница плейлистов аккаунта YouTube (протокол 1.2, `adapter.collections`).
pub const PLAYLISTS_URL: &str = "https://www.youtube.com/feed/playlists";
/// Больше стольких треков плейлист не отдаём (и yt-dlp не листает дальше).
pub const PLAYLIST_CAP: usize = 2000;
/// Понравившиеся треки YouTube: специальный плейлист `LL`.
pub const YT_LIKES_ID: &str = "LL";
/// Префиксы id плейлистов YouTube, которые можно передать голым id.
const YT_LIST_PREFIXES: [&str; 6] = ["PL", "LL", "UU", "OLAK", "FL", "WL"];
const YT_HOSTS: [&str; 4] = ["youtube.com", "www.youtube.com", "m.youtube.com", "music.youtube.com"];
const SC_HOSTS: [&str; 3] = ["soundcloud.com", "www.soundcloud.com", "m.soundcloud.com"];
/// Служебные узлы SoundCloud в адресах треков от yt-dlp.
const SC_API_HOSTS: [&str; 2] = ["api.soundcloud.com", "api-v2.soundcloud.com"];
/// Текст ошибки `-32602` для неподдерживаемой ссылки (то же сообщение — в заглушке адаптера-хоста).
pub const NOT_PLAYLIST: &str = "Ссылка не похожа на плейлист YouTube или SoundCloud";

pub fn format_for(service: &str) -> &'static str {
    match service {
        "youtube" => "bestaudio[ext=m4a]/bestaudio[ext=mp4]",
        _ => "bestaudio[ext=m4a]/bestaudio[ext=mp3]/bestaudio[ext=opus]",
    }
}

/// Параметры скачивания: фрагменты HLS (SoundCloud) качаются по 4 параллельно — заметно
/// быстрее и всё ещё в пределах того, что yt-dlp считает вежливым; только одно видео.
pub fn download_extra() -> Vec<String> {
    ["--concurrent-fragments", "4", "--no-playlist"].map(String::from).to_vec()
}

pub fn search_prefix(service: &str) -> &'static str {
    if service == "youtube" { "ytsearch" } else { "scsearch" }
}

pub fn check_service(params: &Value) -> Result<&'static str, RpcError> {
    match params.get("service").and_then(Value::as_str) {
        Some("youtube") => Ok("youtube"),
        Some("soundcloud") => Ok("soundcloud"),
        Some("deezer") => Ok("deezer"),
        Some("ytmusic") => Ok("ytmusic"),
        Some("spotify") => Ok("spotify"),
        other => Err(RpcError::new(
            UNKNOWN_SERVICE,
            format!("неизвестный сервис: {}", other.unwrap_or("None")),
        )),
    }
}

/// Лимит поиска: 0/пусто → 20, далее 1..=30.
pub fn search_limit(v: Option<&Value>) -> i64 {
    let n = v
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .filter(|&n| n != 0)
        .unwrap_or(20);
    n.clamp(1, 30)
}

pub fn is_playable(ext: &str) -> bool {
    PLAYABLE_EXT.contains(&ext)
}

pub fn ext_of(path: &Path) -> String {
    path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

pub fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Непустая строка по ключу (как Python `x.get(k) or ...`).
fn str_of<'a>(e: &'a Value, key: &str) -> Option<&'a str> {
    e.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// «Исполнитель - Название» в заголовке видео → (исполнитель, название).
pub fn split_title(title: &str, uploader: &str) -> (String, String) {
    for sep in [" - ", " – ", " — "] {
        if let Some((artist, name)) = title.split_once(sep)
            && !artist.trim().is_empty()
            && !name.trim().is_empty()
        {
            return (artist.trim().to_owned(), name.trim().to_owned());
        }
    }
    let uploader = uploader.strip_suffix(" - Topic").unwrap_or(uploader).trim();
    (uploader.to_owned(), title.trim().to_owned())
}

fn dim(t: &Value, key: &str) -> f64 {
    t.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

/// Исполнитель и название трека SoundCloud. Загрузчик часто не исполнитель, а название —
/// «Исполнитель - Трек»: делим его. Если справа от тире оказался сам загрузчик
/// («Трек - Загрузчик»), меняем части местами.
pub fn soundcloud_artist_title(title: &str, uploader: &str) -> (String, String) {
    let (artist, name) = split_title(title, uploader);
    let same = |a: &str, b: &str| !a.is_empty() && a.trim().to_lowercase() == b.trim().to_lowercase();
    if same(&name, uploader) && !same(&artist, uploader) {
        (name, artist)
    } else {
        (artist, name)
    }
}

/// Обложка SoundCloud 500×500 вместо 300×300 (тот же адрес с другим суффиксом размера).
pub fn soundcloud_big_cover(url: &str) -> String {
    url.replace("-t300x300.", "-t500x500.").replace("-large.", "-t500x500.")
}

/// Самая подходящая обложка: первая шириной ≥300, иначе самая большая.
pub fn best_thumbnail(e: &Value) -> Option<String> {
    let mut good: Vec<&Value> = e
        .get("thumbnails")
        .and_then(Value::as_array)
        .map(|ts| ts.iter().filter(|t| str_of(t, "url").is_some()).collect())
        .unwrap_or_default();
    if good.is_empty() {
        return str_of(e, "thumbnail").map(str::to_owned);
    }
    good.sort_by(|a, b| (dim(a, "width") * dim(a, "height")).total_cmp(&(dim(b, "width") * dim(b, "height"))));
    let pick = good
        .iter()
        .find(|t| dim(t, "width") >= 300.0)
        .or(good.last())?;
    str_of(pick, "url").map(str::to_owned)
}

/// `track` + `artist`/`artists` из метаданных YouTube (есть у музыки «Topic»).
fn track_fields(e: &Value) -> Option<(String, String)> {
    let title = str_of(e, "track")?;
    let artists: Vec<&str> = e
        .get("artists")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let artist = match str_of(e, "artist") {
        Some(a) => a.to_owned(),
        None if !artists.is_empty() => artists.join(", "),
        None => return None,
    };
    Some((artist, title.to_owned()))
}

/// Запись выдачи yt-dlp → Track протокола. None — пропустить (канал, плейлист, пустое название).
pub fn to_track(service: &str, e: &Value) -> Option<Value> {
    let (id, page, artist, title, thumb, downloadable) = if service == "youtube" {
        let vid = str_of(e, "id")?;
        // каналы и плейлисты в выдаче (ie_key YoutubeTab) пропускаем
        match e.get("ie_key") {
            None | Some(Value::Null) => {}
            Some(Value::String(k)) if k == "Youtube" => {}
            _ => return None,
        }
        let page = str_of(e, "webpage_url")
            .map(str::to_owned)
            .unwrap_or_else(|| format!("https://www.youtube.com/watch?v={vid}"));
        let (artist, title) = track_fields(e).unwrap_or_else(|| {
            split_title(
                str_of(e, "title").unwrap_or(""),
                str_of(e, "channel").or(str_of(e, "uploader")).unwrap_or(""),
            )
        });
        let thumb = best_thumbnail(e).unwrap_or_else(|| format!("https://i.ytimg.com/vi/{vid}/hqdefault.jpg"));
        (vid.to_owned(), page, artist, title, Some(thumb), true)
    } else {
        let page = str_of(e, "webpage_url").or(str_of(e, "url"))?.to_owned();
        let uploader = str_of(e, "artist").or(str_of(e, "uploader")).unwrap_or("");
        let (artist, title) = soundcloud_artist_title(str_of(e, "title").unwrap_or(""), uploader);
        let cover = best_thumbnail(e).map(|u| soundcloud_big_cover(&u));
        // Условия SoundCloud запрещают скачивание: только слушать. id — страница (resolve откроет её).
        (page.clone(), page, artist, title, cover, false)
    };
    if title.is_empty() {
        return None;
    }
    let duration_ms = e
        .get("duration")
        .and_then(Value::as_f64)
        .filter(|d| *d > 0.0)
        .map(|d| (d * 1000.0) as i64);
    Some(json!({
        "id": id,
        "title": title,
        "artist": artist,
        "album": e.get("album").cloned().unwrap_or(Value::Null),
        "duration_ms": duration_ms,
        "cover_url": thumb,
        "page_url": page,
        "downloadable": downloadable,
    }))
}

/// Ответ 403 (часто протухший кеш client_id или устаревший yt-dlp).
pub fn is_forbidden(message: &str) -> bool {
    let m = message.to_lowercase();
    m.contains("http error 403") || m.contains("403: forbidden") || m.contains("(http 403)")
}

/// Сообщение stderr yt-dlp → код и текст ошибки протокола.
pub fn classify(message: &str) -> RpcError {
    let m = message.to_lowercase();
    let any = |xs: &[&str]| xs.iter().any(|s| m.contains(*s));
    if m.contains("requested format is not available") {
        return RpcError::new(REFUSED, "у трека нет файла, который ZeroDB может скачать и сыграть (только поток)");
    }
    if any(&["sign in", "login required", "log in", "members-only", "private video"]) {
        return RpcError::new(NEED_LOGIN, format!("Нужен вход в аккаунт: {}", clip(message.trim(), 300)));
    }
    if is_forbidden(message) {
        return RpcError::new(
            REFUSED,
            format!(
                "Источник отказал в доступе (HTTP 403): возможно, запись закрыта в вашей стране или удалена. {}",
                clip(message.trim(), 300)
            ),
        );
    }
    if m.contains("cookies") {
        return RpcError::new(NEED_LOGIN, format!("Нужен вход в аккаунт: {}", clip(message.trim(), 300)));
    }
    if any(&["not available", "unavailable", "http error 404", "404: not found", "does not exist", "removed"]) {
        return RpcError::new(NOT_FOUND, format!("Трек недоступен: {}", clip(message.trim(), 300)));
    }
    // отказ в этой записи, а не сбой: адаптер исправен
    let refused = any(&["in your country", "geo restriction", "geo-restrict", "drm protected"]);
    let text = clip(message.trim(), 500);
    RpcError::new(if refused { REFUSED } else { GENERAL }, if text.is_empty() { "ошибка yt-dlp".to_owned() } else { text })
}

fn is_youtube_list_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_sc_segment(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn youtube_playlist_url(list: &str) -> String {
    format!("https://www.youtube.com/playlist?list={list}")
}

/// Значение параметра `key` из строки запроса `a=1&b=2`.
fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query
        .split('&')
        .find_map(|kv| kv.split_once('=').filter(|(k, _)| *k == key).map(|(_, v)| v))
}

/// Ссылка или id из `adapter.playlist` → URL для yt-dlp.
///
/// YouTube: голый id коллекции (`LL`, `PL…`) или `youtube.com/playlist?list=…`
/// (включая `music.youtube.com`). SoundCloud: `soundcloud.com/<user>/sets/<name>` и
/// `soundcloud.com/<user>/likes`. Всё остальное — `-32602`.
pub fn classify_playlist_ref(service: &str, s: &str) -> Result<String, RpcError> {
    let bad = || RpcError::new(UNKNOWN_SERVICE, NOT_PLAYLIST);
    let s = s.trim();
    if s.is_empty() {
        return Err(bad());
    }
    if !s.contains('/') {
        // голый id: только коллекция YouTube
        // плейлисты канала приходят голыми id (`PL…`), «Понравившиеся» — `LL`
        let known = YT_LIST_PREFIXES.iter().any(|p| s.starts_with(p));
        return if service == "youtube" && known && is_youtube_list_id(s) {
            Ok(youtube_playlist_url(s))
        } else {
            Err(bad())
        };
    }
    let rest = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(s);
    let rest = rest.split('#').next().unwrap_or(rest);
    let (host_path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (host, path) = host_path.split_once('/').unwrap_or((host_path, ""));
    let host = host.to_ascii_lowercase();
    let segs: Vec<&str> = path.split('/').filter(|x| !x.is_empty()).collect();
    match service {
        "youtube" if YT_HOSTS.contains(&host.as_str()) && segs.as_slice() == ["playlist"] => {
            match query_param(query, "list") {
                Some(list) if is_youtube_list_id(list) => Ok(youtube_playlist_url(list)),
                _ => Err(bad()),
            }
        }
        "soundcloud" if SC_HOSTS.contains(&host.as_str()) => match segs.as_slice() {
            [user, "sets", name] if is_sc_segment(user) && is_sc_segment(name) => {
                Ok(format!("https://soundcloud.com/{user}/sets/{name}"))
            }
            [user, "likes"] if is_sc_segment(user) => Ok(format!("https://soundcloud.com/{user}/likes")),
            _ => Err(bad()),
        },
        _ => Err(bad()),
    }
}

/// Коллекции аккаунта из выдачи `feed/playlists`: сначала «Понравившиеся» (`LL`), затем плейлисты.
pub fn collections_from_info(info: &Value) -> Vec<Value> {
    let mut out = vec![json!({"id": YT_LIKES_ID, "title": "Понравившиеся", "kind": "likes", "count": null})];
    for e in info.get("entries").and_then(Value::as_array).into_iter().flatten() {
        let (Some(id), Some(title)) = (str_of(e, "id"), str_of(e, "title")) else {
            continue;
        };
        if id == YT_LIKES_ID {
            continue;
        }
        let count = e.get("playlist_count").and_then(Value::as_u64);
        out.push(json!({"id": id, "title": title, "kind": "playlist", "count": count}));
    }
    out
}

/// Имя пользователя SoundCloud из ссылки на профиль или голого имени (протокол 1.3, `profile`):
/// `soundcloud.com/<user>`, `https://m.soundcloud.com/<user>/likes`, `<user>`. Иначе None.
pub fn soundcloud_user(input: &str) -> Option<String> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }
    if !s.contains('/') {
        return is_sc_segment(s).then(|| s.to_owned());
    }
    let rest = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://")).unwrap_or(s);
    let (host, path) = rest.split_once('/')?;
    if !SC_HOSTS.contains(&host.to_ascii_lowercase().as_str()) {
        return None;
    }
    let path = path.split(['?', '#']).next().unwrap_or("");
    let user = path.split('/').find(|x| !x.is_empty())?;
    is_sc_segment(user).then(|| user.to_owned())
}

/// Канал YouTube из ссылки или имени (вход по профилю, без cookies) → канонический адрес канала:
/// `@имя`, `имя`, `youtube.com/@имя[/…]`, `youtube.com/channel/UC…`, `/c/имя`, `/user/имя`
/// (в том числе `m.` и `music.youtube.com`). Иначе None.
pub fn youtube_channel(input: &str) -> Option<String> {
    let s = input.trim();
    let handle_ok = |h: &str| !h.is_empty() && h.len() <= 100 && h.chars().all(|c| c.is_alphanumeric() || "_-.".contains(c));
    if !s.contains('/') {
        let h = s.strip_prefix('@').unwrap_or(s);
        return handle_ok(h).then(|| format!("https://www.youtube.com/@{h}"));
    }
    let rest = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://")).unwrap_or(s);
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let (host, path) = rest.split_once('/')?;
    if !YT_HOSTS.contains(&host.to_ascii_lowercase().as_str()) {
        return None;
    }
    let segs: Vec<&str> = path.split('/').filter(|x| !x.is_empty()).collect();
    match segs.as_slice() {
        [h, ..] if h.starts_with('@') && handle_ok(&h[1..]) => Some(format!("https://www.youtube.com/{h}")),
        ["channel", id, ..] if id.starts_with("UC") && is_youtube_list_id(id) => {
            Some(format!("https://www.youtube.com/channel/{id}"))
        }
        [kind @ ("c" | "user"), name, ..] if handle_ok(name) => Some(format!("https://www.youtube.com/{kind}/{name}")),
        _ => None,
    }
}

/// Канал без вкладки «Плейлисты» — не ошибка: у него просто нет открытых плейлистов.
pub fn is_no_playlists_tab(message: &str) -> bool {
    message.contains("does not have a playlists tab")
}

/// Плейлисты канала YouTube из выдачи `<канал>/playlists` (вход по профилю, без «Понравившихся»).
pub fn youtube_channel_collections(info: &Value) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for e in info.get("entries").and_then(Value::as_array).into_iter().flatten() {
        let (Some(id), Some(title)) = (str_of(e, "id"), str_of(e, "title")) else {
            continue;
        };
        if !is_youtube_list_id(id) || out.iter().any(|c| c["id"] == youtube_playlist_url(id)) {
            continue;
        }
        let count = e.get("playlist_count").and_then(Value::as_u64);
        // id коллекции — ссылкой: её принимает `classify_playlist_ref` при любом префиксе id
        out.push(json!({"id": youtube_playlist_url(id), "title": title, "kind": "playlist", "count": count}));
    }
    out
}

/// Ссылка на понравившиеся треки профиля SoundCloud (она же id коллекции «Лайки»).
pub fn soundcloud_likes_url(user: &str) -> String {
    format!("https://soundcloud.com/{user}/likes")
}

/// Страница плейлистов профиля SoundCloud (`/sets`), читается в плоском режиме.
pub fn soundcloud_sets_url(user: &str) -> String {
    format!("https://soundcloud.com/{user}/sets")
}

/// Коллекции профиля SoundCloud: «Лайки» first, затем плейлисты из выдачи `/sets`.
/// Записи без названия или со ссылкой, которую `classify_playlist_ref` не принимает, пропускаются.
pub fn soundcloud_collections(user: &str, sets: &Value) -> Vec<Value> {
    let likes = soundcloud_likes_url(user);
    let mut out = vec![json!({"id": likes, "title": "Лайки", "kind": "likes", "count": null})];
    for e in sets.get("entries").and_then(Value::as_array).into_iter().flatten() {
        let Some(title) = str_of(e, "title") else { continue };
        let Some(url) = str_of(e, "webpage_url").or(str_of(e, "url")) else { continue };
        let Ok(id) = classify_playlist_ref("soundcloud", url) else { continue };
        if out.iter().any(|c| c["id"] == id) {
            continue;
        }
        let count = e.get("playlist_count").and_then(Value::as_u64);
        out.push(json!({"id": id, "title": title, "kind": "playlist", "count": count}));
    }
    out
}

/// Плейлист из выдачи yt-dlp: `{title, tracks}`, треки — как в поиске, не больше [`PLAYLIST_CAP`].
pub fn playlist_from_info(service: &str, info: &Value) -> Value {
    let title = str_of(info, "title").unwrap_or("Плейлист").to_owned();
    let tracks: Vec<Value> = info
        .get("entries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|e| !e.is_null())
        // удалённые и приватные видео YouTube приходят в плейлисте заглушками
        .filter(|e| !matches!(str_of(e, "title"), Some("[Deleted video]" | "[Private video]")))
        .filter_map(|e| to_track(service, e))
        .take(PLAYLIST_CAP)
        .collect();
    json!({"title": title, "tracks": tracks})
}

/// Ссылки записей плейлиста без названия: плоская выдача SoundCloud для обычных плейлистов
/// (sets) отдаёт только адрес трека — полные данные надо догрузить отдельно.
pub fn untitled_entry_urls(info: &Value) -> Vec<String> {
    info.get("entries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|e| !e.is_null() && str_of(e, "title").is_none_or(|t| t.trim().is_empty()))
        .filter_map(|e| str_of(e, "url").or(str_of(e, "webpage_url")))
        .filter(|u| {
            (u.starts_with("https://") || u.starts_with("http://"))
                && !u.chars().any(|c| c.is_whitespace() || c.is_control())
        })
        .map(str::to_owned)
        .take(PLAYLIST_CAP)
        .collect()
}

/// Адрес для сопоставления: без схемы, `www.`/`m.`, хвостового `/` и параметров.
/// Служебные адреса SoundCloud сводятся к `api.soundcloud.com/tracks/<N>`.
fn url_key(u: &str) -> String {
    let u = u.trim();
    let u = u.strip_prefix("https://").or_else(|| u.strip_prefix("http://")).unwrap_or(u);
    let u = u.strip_prefix("www.").or_else(|| u.strip_prefix("m.")).unwrap_or(u);
    let u = u.split(['?', '#']).next().unwrap_or(u);
    let u = u.trim_end_matches('/').to_ascii_lowercase();
    let u = match u.strip_prefix("api-v2.soundcloud.com") {
        Some(rest) => format!("api.soundcloud.com{rest}"),
        None => u,
    };
    if let Some(rest) = u.strip_prefix("api.soundcloud.com/tracks/")
        && let Some(id) = rest
            .strip_prefix("soundcloud%3atracks%3a")
            .or_else(|| rest.strip_prefix("soundcloud:tracks:"))
    {
        return format!("api.soundcloud.com/tracks/{id}");
    }
    u
}

/// Подставляет догруженные полные записи (`-j` по ссылкам) вместо записей без названия.
/// Сопоставление по `original_url`/`webpage_url`/`url`; альбом из плоской записи сохраняется.
pub fn fill_untitled_entries(info: &mut Value, full: &[Value]) {
    let mut by_url: std::collections::HashMap<String, &Value> = std::collections::HashMap::new();
    for f in full {
        for k in ["original_url", "webpage_url", "url"] {
            if let Some(u) = str_of(f, k) {
                by_url.entry(url_key(u)).or_insert(f);
            }
        }
    }
    let Some(entries) = info.get_mut("entries").and_then(Value::as_array_mut) else { return };
    for e in entries.iter_mut() {
        if e.is_null() || str_of(e, "title").is_some_and(|t| !t.trim().is_empty()) {
            continue;
        }
        let Some(u) = str_of(e, "url").or(str_of(e, "webpage_url")) else { continue };
        if let Some(f) = by_url.get(&url_key(u)) {
            let mut merged = (*f).clone();
            if merged.get("album").is_none_or(Value::is_null)
                && let Some(album) = e.get("album").filter(|a| !a.is_null())
            {
                merged["album"] = album.clone();
            }
            *e = merged;
        }
    }
}

/// Доп. аргументы yt-dlp для плейлиста: не листать дальше [`PLAYLIST_CAP`] записей.
/// Процент-кодирование значения query-строки: всё, кроме `A-Za-z0-9-_.~`, пробел → `%20`.
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Фильтр выдачи YouTube «только плейлисты» (`sp`, уже закодированный для URL).
pub const YT_PLAYLIST_FILTER: &str = "EgIQAw%253D%253D";
/// Верхняя граница числа плейлистов в поиске (протокол: `adapter.search_playlists`).
pub const PLAYLIST_SEARCH_MAX: i64 = 12;

/// Страница выдачи плейлистов YouTube по запросу.
pub fn youtube_playlist_search_url(query: &str) -> String {
    format!("https://www.youtube.com/results?search_query={}&sp={YT_PLAYLIST_FILTER}", percent_encode(query))
}

/// Запись выдачи плейлистов → `{url, title, owner, track_count, cover}`; `None` — не плейлист.
/// YouTube: плейлист — запись со ссылкой, где есть `list=`; url нормализуется до `/playlist?list=`.
/// SoundCloud: ссылка проходит через `classify_playlist_ref`, обложка — в большом размере.
pub fn playlist_entry(service: &str, e: &Value) -> Option<Value> {
    let title = str_of(e, "title")?;
    let (url, owner, cover) = match service {
        "youtube" => {
            let list = query_param(str_of(e, "url")?.split_once('?')?.1, "list")?;
            if !is_youtube_list_id(list) {
                return None;
            }
            let owner = str_of(e, "channel").or(str_of(e, "uploader")).unwrap_or("");
            (youtube_playlist_url(list), owner, best_thumbnail(e))
        }
        "soundcloud" => {
            let url = classify_playlist_ref("soundcloud", str_of(e, "webpage_url").or(str_of(e, "url"))?).ok()?;
            let owner = str_of(e, "uploader").unwrap_or("");
            (url, owner, best_thumbnail(e).map(|u| soundcloud_big_cover(&u)))
        }
        _ => return None,
    };
    let track_count = e.get("playlist_count").and_then(Value::as_u64);
    Some(json!({"url": url, "title": title, "owner": owner, "track_count": track_count, "cover": cover}))
}

pub fn playlist_extra() -> Vec<String> {
    vec!["--playlist-end".to_owned(), PLAYLIST_CAP.to_string()]
}

/// Параметры одного вызова yt-dlp.
#[derive(Default, Debug)]
pub struct Opts {
    /// `--flat-playlist` (поиск).
    pub flat: bool,
    /// `-f <формат>`.
    pub format: Option<String>,
    /// Шаблон имени файла: если задан — скачиваем (`-j --no-simulate -o`).
    pub outtmpl: Option<String>,
    /// Доп. аргументы перед адресом.
    pub extra: Vec<String>,
    /// `--cookies-from-browser <b>` или `--cookies <файл>`.
    pub cookies: Vec<String>,
    /// Путь к deno (`--js-runtimes deno:<путь>`).
    pub deno: Option<String>,
}

/// Аргументы командной строки yt-dlp; `target` — адрес или `ytsearchN:запрос`.
pub fn cli_args(opts: &Opts, target: &str) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    if let Some(t) = &opts.outtmpl {
        a.extend(["-j", "--no-simulate", "--force-overwrites", "-o", t.as_str()].map(String::from));
    } else {
        a.push("-J".into());
    }
    a.extend(["--no-warnings", "--no-progress"].map(String::from));
    if opts.flat {
        a.push("--flat-playlist".into());
    }
    if let Some(f) = &opts.format {
        a.push("-f".into());
        a.push(f.clone());
    }
    a.extend(opts.cookies.iter().cloned());
    if let Some(d) = &opts.deno {
        a.push("--js-runtimes".into());
        a.push(format!("deno:{d}"));
    }
    a.extend(opts.extra.iter().cloned());
    // `--` — конец опций: адрес из RPC, начинающийся с `-`, не станет флагом yt-dlp
    a.push("--".into());
    a.push(target.to_owned());
    a
}

/// Служебный адрес трека `api.soundcloud.com/tracks/<номер>` (или `soundcloud:tracks:<номер>`, `api-v2`): yt-dlp
/// отдаёт его вместо страницы, если у записи нет `webpage_url`. `rest` — адрес без схемы.
fn soundcloud_api_track_url(rest: &str) -> Option<String> {
    let (host, path) = rest.split_once('/')?;
    if !SC_API_HOSTS.contains(&host.to_ascii_lowercase().as_str()) {
        return None;
    }
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let id = path.strip_prefix("tracks/")?.trim_end_matches('/');
    let id = ["soundcloud%3Atracks%3A", "soundcloud%3atracks%3a", "soundcloud:tracks:"]
        .iter()
        .find_map(|p| id.strip_prefix(p))
        .unwrap_or(id);
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // приватный трек: без секретного токена он не откроется
    let secret = query.split('&').find_map(|kv| kv.strip_prefix("secret_token=")).filter(|s| is_sc_segment(s));
    Some(match secret {
        Some(secret) => format!("https://api.soundcloud.com/tracks/{id}?secret_token={secret}"),
        None => format!("https://api.soundcloud.com/tracks/{id}"),
    })
}

/// Адрес трека SoundCloud из `adapter.resolve` (id трека — его ссылка `https://soundcloud.com/<user>/<track>`,
/// служебный адрес `https://api.soundcloud.com/tracks/<номер>` либо `<user>/<track>`). Иначе None: значения с `-`, пробелами или управляющими символами не пускаем.
pub fn soundcloud_track_url(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() || s.starts_with('-') || s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let (user, track, secret) = match s.strip_prefix("https://").or_else(|| s.strip_prefix("http://")) {
        Some(rest) => {
            if let Some(url) = soundcloud_api_track_url(rest) {
                return Some(url);
            }
            let (host, path) = rest.split_once('/')?;
            if !SC_HOSTS.contains(&host.to_ascii_lowercase().as_str()) {
                return None;
            }
            let path = path.split(['?', '#']).next().unwrap_or("");
            let segs: Vec<&str> = path.split('/').filter(|x| !x.is_empty()).collect();
            match segs.as_slice() {
                [user, track] => (*user, *track, None),
                // приватный трек: третий сегмент — секретный токен `s-…`
                [user, track, secret] if secret.starts_with("s-") => (*user, *track, Some(*secret)),
                _ => return None,
            }
        }
        None => match s.split('/').collect::<Vec<_>>().as_slice() {
            [user, track] => (*user, *track, None),
            _ => return None,
        },
    };
    if !(is_sc_segment(user) && is_sc_segment(track) && secret.is_none_or(is_sc_segment)) {
        return None;
    }
    Some(match secret {
        Some(secret) => format!("https://soundcloud.com/{user}/{track}/{secret}"),
        None => format!("https://soundcloud.com/{user}/{track}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soundcloud_set_entries_are_filled_from_full_info() {
        let mut info = json!({"title": "Set", "entries": [
            {"_type": "url_transparent", "url": "https://soundcloud.com/forss/city-ports", "album": "Soulhack"},
            {"_type": "url_transparent", "url": "https://soundcloud.com/forss/gone"},
            {"title": "Ready", "url": "https://soundcloud.com/forss/ready"}
        ]});
        assert_eq!(
            untitled_entry_urls(&info),
            ["https://soundcloud.com/forss/city-ports", "https://soundcloud.com/forss/gone"]
        );
        let full = [json!({"title": "City Ports", "uploader": "Forss", "webpage_url": "https://soundcloud.com/forss/city-ports/"})];
        fill_untitled_entries(&mut info, &full);
        let t = playlist_from_info("soundcloud", &info);
        let titles: Vec<&str> = t["tracks"].as_array().unwrap().iter().map(|x| x["title"].as_str().unwrap()).collect();
        assert_eq!(titles, ["City Ports", "Ready"]);
        assert_eq!(t["tracks"][0]["album"], "Soulhack");
    }

    #[test]
    fn split_title_cases() {
        assert_eq!(split_title("Daft Punk - Around the World", "Daft Punk"), ("Daft Punk".into(), "Around the World".into()));
        assert_eq!(split_title("Some title", "Artist - Topic"), ("Artist".into(), "Some title".into()));
        assert_eq!(split_title("A – B", ""), ("A".into(), "B".into()));
        assert_eq!(split_title("A — B", ""), ("A".into(), "B".into()));
        assert_eq!(split_title(" - x", "Chan"), ("Chan".into(), "- x".into()));
    }

    #[test]
    fn youtube_track_from_entry() {
        let e = json!({
            "id": "abc", "title": "Daft Punk - Around the World", "channel": "Daft Punk", "duration": 429.0,
            "thumbnails": [{"url": "s", "width": 120, "height": 90}, {"url": "m", "width": 480, "height": 360}]
        });
        let t = to_track("youtube", &e).unwrap();
        assert_eq!(t["id"], "abc");
        assert_eq!(t["artist"], "Daft Punk");
        assert_eq!(t["title"], "Around the World");
        assert_eq!(t["duration_ms"], 429_000);
        assert_eq!(t["cover_url"], "m");
        assert_eq!(t["page_url"], "https://www.youtube.com/watch?v=abc");
        assert_eq!(t["downloadable"], true);
    }

    #[test]
    fn youtube_skips_channels_and_strips_topic() {
        let channel = json!({"id": "UC1", "ie_key": "YoutubeTab", "title": "Daft Punk channel"});
        assert!(to_track("youtube", &channel).is_none());
        let topic = json!({"id": "xyz", "ie_key": "Youtube", "title": "Live set", "channel": "Some DJ - Topic"});
        let t = to_track("youtube", &topic).unwrap();
        assert_eq!((t["artist"].as_str(), t["title"].as_str()), (Some("Some DJ"), Some("Live set")));
        assert_eq!(t["cover_url"], "https://i.ytimg.com/vi/xyz/hqdefault.jpg");
    }

    #[test]
    fn youtube_track_metadata_wins() {
        let e = json!({"id": "q", "track": "Song", "artists": ["A", "B"], "title": "ignored"});
        let t = to_track("youtube", &e).unwrap();
        assert_eq!((t["artist"].as_str(), t["title"].as_str()), (Some("A, B"), Some("Song")));
    }

    #[test]
    fn soundcloud_is_listen_only() {
        let e = json!({"title": "Track", "uploader": "Artist", "url": "https://soundcloud.com/a/t"});
        let t = to_track("soundcloud", &e).unwrap();
        assert_eq!(t["id"], "https://soundcloud.com/a/t");
        assert_eq!(t["page_url"], "https://soundcloud.com/a/t");
        assert_eq!(t["downloadable"], false);
        assert_eq!(t["cover_url"], Value::Null);
        assert!(to_track("soundcloud", &json!({"title": "no url"})).is_none());
        assert!(to_track("soundcloud", &json!({"url": "https://x", "title": ""})).is_none());
    }

    #[test]
    fn soundcloud_splits_artist_from_title_and_uses_big_cover() {
        let e = json!({"title": "Lumi Athena, akkiemi - paranoia (prod. exqydaro)", "uploader": "exqydaro",
            "url": "https://soundcloud.com/u/p", "thumbnails": [{"url": "https://i1.sndcdn.com/artworks-x-t300x300.jpg", "width": 300, "height": 300}]});
        let t = to_track("soundcloud", &e).unwrap();
        assert_eq!(t["artist"], "Lumi Athena, akkiemi");
        assert_eq!(t["title"], "paranoia (prod. exqydaro)");
        assert_eq!(t["cover_url"], "https://i1.sndcdn.com/artworks-x-t500x500.jpg");
        // «Трек - Загрузчик» → части местами
        assert_eq!(soundcloud_artist_title("paranoia - akkiemi", "akkiemi"), ("akkiemi".into(), "paranoia".into()));
        // без тире — загрузчик и есть исполнитель
        assert_eq!(soundcloud_artist_title("paranoia", "akkiemi"), ("akkiemi".into(), "paranoia".into()));
    }

    #[test]
    fn best_thumbnail_picks_first_wide_enough() {
        let small = json!({"thumbnails": [{"url": "a", "width": 120, "height": 90}, {"url": "b", "width": 200, "height": 200}]});
        assert_eq!(best_thumbnail(&small).as_deref(), Some("b"));
        let wide = json!({"thumbnails": [{"url": "b", "width": 200, "height": 200}, {"url": "c", "width": 640, "height": 480}]});
        assert_eq!(best_thumbnail(&wide).as_deref(), Some("c"));
        assert_eq!(best_thumbnail(&json!({"thumbnail": "t"})).as_deref(), Some("t"));
    }

    #[test]
    fn classify_codes() {
        let f = classify("ERROR: requested format is not available");
        assert_eq!(f.code, REFUSED);
        assert!(f.message.contains("только поток"));
        let geo = classify("ERROR: [youtube] x: The uploader has not made this video available in your country");
        assert_eq!(geo.code, REFUSED);
        assert_eq!(classify("ERROR: Sign in to confirm your age").code, NEED_LOGIN);
        assert_eq!(classify("ERROR: Private video").code, NEED_LOGIN);
        assert_eq!(classify("ERROR: [youtube] gone: Video unavailable").code, NOT_FOUND);
        let other = classify("  boom \n");
        assert_eq!((other.code, other.message.as_str()), (GENERAL, "boom"));
        assert_eq!(classify("").message, "ошибка yt-dlp");
    }

    #[test]
    fn classify_forbidden() {
        let msg = "ERROR: [soundcloud] user/track: Unable to download JSON metadata: HTTP Error 403: Forbidden";
        assert!(is_forbidden(msg));
        assert!(!is_forbidden("HTTP Error 404"));
        let err = classify(msg);
        assert_eq!(err.code, REFUSED);
        assert!(err.message.starts_with("Источник отказал в доступе"));
        // поиск и плейлисты кеш не сбрасывают: обещать этого нельзя
        assert!(!err.message.contains("кеш"));
    }

    #[test]
    fn search_limit_clamps() {
        assert_eq!(search_limit(None), 20);
        assert_eq!(search_limit(Some(&json!(0))), 20);
        assert_eq!(search_limit(Some(&json!(99))), 30);
        assert_eq!(search_limit(Some(&json!(-5))), 1);
        assert_eq!(search_limit(Some(&json!(25.0))), 25);
    }

    #[test]
    fn search_args_with_deno_and_cookies() {
        let opts = Opts {
            flat: true,
            deno: Some(r"C:\d\deno.exe".into()),
            cookies: vec!["--cookies-from-browser".into(), "firefox".into()],
            ..Default::default()
        };
        assert_eq!(
            cli_args(&opts, "ytsearch30:daft punk"),
            ["-J", "--no-warnings", "--no-progress", "--flat-playlist", "--cookies-from-browser", "firefox",
             "--js-runtimes", r"deno:C:\d\deno.exe", "--", "ytsearch30:daft punk"]
        );
    }

    #[test]
    fn target_after_end_of_options_marker() {
        // адрес с `-` в начале не должен читаться как флаг
        let a = cli_args(&Opts { flat: true, ..Default::default() }, "--exec=calc");
        assert_eq!(a[a.len() - 2..], ["--".to_string(), "--exec=calc".to_string()]);
    }

    #[test]
    fn soundcloud_track_url_accepts_links_and_paths_only() {
        let ok = |s: &str| soundcloud_track_url(s);
        assert_eq!(ok("https://soundcloud.com/a/t").as_deref(), Some("https://soundcloud.com/a/t"));
        assert_eq!(ok("https://m.soundcloud.com/a/t/?si=x").as_deref(), Some("https://soundcloud.com/a/t"));
        assert_eq!(ok("forss/gone").as_deref(), Some("https://soundcloud.com/forss/gone"));
        assert_eq!(ok("https://soundcloud.com/a/t/s-AbC12").as_deref(), Some("https://soundcloud.com/a/t/s-AbC12"));
        for bad in ["", "--exec=calc", "-o/x", "https://evil.example/a/t", "https://soundcloud.com/a", "a b/c", "a/t\n-x", "https://soundcloud.com/a/t --exec"] {
            assert_eq!(ok(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn soundcloud_track_url_accepts_api_addresses() {
        let ok = |s: &str| soundcloud_track_url(s);
        let want = Some("https://api.soundcloud.com/tracks/47127631");
        for s in [
            "https://api.soundcloud.com/tracks/soundcloud%3Atracks%3A47127631",
            "https://api.soundcloud.com/tracks/soundcloud:tracks:47127631",
            "https://api.soundcloud.com/tracks/47127631",
            "https://api-v2.soundcloud.com/tracks/47127631?client_id=x",
        ] {
            assert_eq!(ok(s).as_deref(), want, "{s:?}");
        }
        assert_eq!(
            ok("https://api.soundcloud.com/tracks/1?secret_token=s-AbC").as_deref(),
            Some("https://api.soundcloud.com/tracks/1?secret_token=s-AbC")
        );
        for bad in [
            "https://api.soundcloud.com/tracks/",
            "https://api.soundcloud.com/tracks/abc",
            "https://api.soundcloud.com/tracks/1/stream",
            "https://api.soundcloud.com/users/1",
            "https://api.evil.example/tracks/1",
        ] {
            assert_eq!(ok(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn resolve_args_download_without_deno() {
        let opts = Opts {
            format: Some(format_for("youtube").into()),
            outtmpl: Some(r"C:\t\youtube-%(id)s.%(ext)s".into()),
            ..Default::default()
        };
        assert_eq!(
            cli_args(&opts, "https://www.youtube.com/watch?v=abc"),
            ["-j", "--no-simulate", "--force-overwrites", "-o", r"C:\t\youtube-%(id)s.%(ext)s",
             "--no-warnings", "--no-progress", "-f", "bestaudio[ext=m4a]/bestaudio[ext=mp4]",
             "--", "https://www.youtube.com/watch?v=abc"]
        );
    }

    #[test]
    fn playable_extensions() {
        assert!(is_playable("m4a"));
        assert!(!is_playable("webm"));
        assert_eq!(ext_of(Path::new(r"C:\x\Song.M4A")), "m4a");
    }

    #[test]
    fn classify_youtube_refs() {
        let ok = |s: &str| classify_playlist_ref("youtube", s).unwrap();
        assert_eq!(ok("LL"), "https://www.youtube.com/playlist?list=LL");
        assert_eq!(ok("PLxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"), "https://www.youtube.com/playlist?list=PLxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx");
        assert_eq!(ok("https://www.youtube.com/playlist?list=PL123&si=x"), "https://www.youtube.com/playlist?list=PL123");
        assert_eq!(ok("music.youtube.com/playlist?list=OLAK5uy_1"), "https://www.youtube.com/playlist?list=OLAK5uy_1");
        assert_eq!(ok("  https://youtube.com/playlist?list=PL9  "), "https://www.youtube.com/playlist?list=PL9");
    }

    #[test]
    fn classify_soundcloud_refs() {
        let ok = |s: &str| classify_playlist_ref("soundcloud", s).unwrap();
        assert_eq!(ok("https://soundcloud.com/some-user/sets/my_set?si=abc"), "https://soundcloud.com/some-user/sets/my_set");
        assert_eq!(ok("https://soundcloud.com/some-user/likes"), "https://soundcloud.com/some-user/likes");
        assert_eq!(ok("https://m.soundcloud.com/u/sets/s/"), "https://soundcloud.com/u/sets/s");
    }

    #[test]
    fn classify_rejects_everything_else() {
        let code = |svc: &str, s: &str| classify_playlist_ref(svc, s).unwrap_err().code;
        assert_eq!(code("youtube", ""), UNKNOWN_SERVICE);
        assert_eq!(code("youtube", "dQw4w9WgXcQ"), UNKNOWN_SERVICE); // id видео, не плейлиста
        assert_eq!(code("soundcloud", "LL"), UNKNOWN_SERVICE); // голый id — только YouTube
        assert_eq!(code("youtube", "https://soundcloud.com/u/likes"), UNKNOWN_SERVICE);
        assert_eq!(code("soundcloud", "https://www.youtube.com/playlist?list=PL1"), UNKNOWN_SERVICE);
        assert_eq!(code("youtube", "https://www.youtube.com/watch?v=abc&list=PL1"), UNKNOWN_SERVICE);
        assert_eq!(code("youtube", "https://evil.example/playlist?list=PL1"), UNKNOWN_SERVICE);
        assert_eq!(code("soundcloud", "https://soundcloud.com/u/tracks"), UNKNOWN_SERVICE);
        assert_eq!(code("soundcloud", "https://soundcloud.com/u/sets"), UNKNOWN_SERVICE);
        let e = classify_playlist_ref("youtube", "нет").unwrap_err();
        assert_eq!(e.message, NOT_PLAYLIST);
    }

    #[test]
    fn soundcloud_user_from_link_or_name() {
        let ok = |s: &str| soundcloud_user(s);
        assert_eq!(ok("https://soundcloud.com/some-user").as_deref(), Some("some-user"));
        assert_eq!(ok("soundcloud.com/some_user/likes?si=1").as_deref(), Some("some_user"));
        assert_eq!(ok("https://m.soundcloud.com/u/sets/s").as_deref(), Some("u"));
        assert_eq!(ok("  https://WWW.SoundCloud.com/Abc/ ").as_deref(), Some("Abc"));
        assert_eq!(ok("akkiemi").as_deref(), Some("akkiemi"));
        assert_eq!(ok("  akkiemi  ").as_deref(), Some("akkiemi"));
    }

    #[test]
    fn soundcloud_user_rejects_garbage() {
        for bad in ["", "   ", "https://soundcloud.com/", "https://youtube.com/u", "bad name", "a?b", "soundcloud.com", "https://evil.example/soundcloud.com/u"] {
            assert_eq!(soundcloud_user(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn soundcloud_collections_likes_first_then_sets() {
        let sets = json!({"entries": [
            {"title": "Mix 1", "url": "https://soundcloud.com/u/sets/mix-1", "playlist_count": 7},
            {"title": "Mix 1 again", "webpage_url": "https://soundcloud.com/u/sets/mix-1/?si=x"},
            {"title": "Ссылка на лайки", "url": "https://soundcloud.com/u/likes"},
            {"title": "Чужое", "url": "https://api.soundcloud.com/playlists/99"},
            {"url": "https://soundcloud.com/u/sets/no-title"},
            {"title": "Mix 2", "url": "https://soundcloud.com/u/sets/mix-2"},
            null,
        ]});
        let cols = soundcloud_collections("u", &sets);
        assert_eq!(cols.len(), 3);
        assert_eq!(cols[0], json!({"id": "https://soundcloud.com/u/likes", "title": "Лайки", "kind": "likes", "count": null}));
        assert_eq!(cols[1], json!({"id": "https://soundcloud.com/u/sets/mix-1", "title": "Mix 1", "kind": "playlist", "count": 7}));
        assert_eq!(cols[2]["id"], "https://soundcloud.com/u/sets/mix-2");
        assert_eq!(cols[2]["count"], Value::Null);
        assert_eq!(soundcloud_collections("u", &json!({}))[0]["kind"], "likes");
    }

    #[test]
    fn collections_put_likes_first_and_skip_duplicate() {
        let info = json!({"entries": [
            {"id": "PL1", "title": "Мой", "playlist_count": 12},
            {"id": "LL", "title": "Likes again"},
            {"id": "PL2", "title": "Без счётчика"},
            {"title": "нет id"},
        ]});
        let cols = collections_from_info(&info);
        assert_eq!(cols.len(), 3);
        assert_eq!(cols[0], json!({"id": "LL", "title": "Понравившиеся", "kind": "likes", "count": null}));
        assert_eq!(cols[1], json!({"id": "PL1", "title": "Мой", "kind": "playlist", "count": 12}));
        assert_eq!(cols[2]["count"], Value::Null);
        assert_eq!(collections_from_info(&json!({}))[0]["id"], "LL");
    }

    #[test]
    fn percent_encode_keeps_unreserved_and_encodes_rest() {
        assert_eq!(percent_encode("lofi beats"), "lofi%20beats");
        assert_eq!(percent_encode("AZaz09-_.~"), "AZaz09-_.~");
        assert_eq!(percent_encode("rock & roll/ж?"), "rock%20%26%20roll%2F%D0%B6%3F");
    }

    #[test]
    fn youtube_playlist_search_url_has_filter() {
        assert_eq!(
            youtube_playlist_search_url("lofi mix"),
            "https://www.youtube.com/results?search_query=lofi%20mix&sp=EgIQAw%253D%253D"
        );
    }

    #[test]
    fn youtube_playlist_entry_from_search_result() {
        let e = json!({
            "title": "Lofi House 2026", "channel": "Lofi Girl", "uploader": "Lofi Girl",
            "thumbnails": [{"url": "s", "width": 360, "height": 202}, {"url": "b", "width": 720, "height": 404}],
            "ie_key": "YoutubeTab", "id": "PLaklDK5Yxuss", "_type": "url",
            "url": "https://www.youtube.com/playlist?list=PLaklDK5Yxuss"
        });
        assert_eq!(
            playlist_entry("youtube", &e).unwrap(),
            json!({"url": "https://www.youtube.com/playlist?list=PLaklDK5Yxuss", "title": "Lofi House 2026",
                   "owner": "Lofi Girl", "track_count": null, "cover": "s"})
        );
        // ссылка с другими параметрами и без uploader
        let watch = json!({"title": "Mix", "channel": "Chan", "url": "https://www.youtube.com/watch?v=abc&list=PL123&index=2"});
        let p = playlist_entry("youtube", &watch).unwrap();
        assert_eq!(p["url"], "https://www.youtube.com/playlist?list=PL123");
        assert_eq!(p["cover"], Value::Null);
        assert_eq!(p["track_count"], Value::Null);
        // видео без list= — не плейлист; без названия — пропуск
        assert!(playlist_entry("youtube", &json!({"title": "Clip", "url": "https://www.youtube.com/watch?v=abc"})).is_none());
        assert!(playlist_entry("youtube", &json!({"url": "https://www.youtube.com/playlist?list=PL1"})).is_none());
        assert!(playlist_entry("deezer", &e).is_none());
    }

    #[test]
    fn soundcloud_playlist_entry_is_normalised() {
        let e = json!({
            "title": "Mix 1", "uploader": "u", "playlist_count": 7,
            "url": "https://soundcloud.com/u/sets/mix-1/",
            "thumbnails": [{"url": "https://i1.sndcdn.com/artworks-x-t300x300.jpg", "width": 300, "height": 300}]
        });
        let p = playlist_entry("soundcloud", &e).unwrap();
        assert_eq!(p["url"], "https://soundcloud.com/u/sets/mix-1");
        assert_eq!(p["owner"], "u");
        assert_eq!(p["track_count"], 7);
        assert_eq!(p["cover"], "https://i1.sndcdn.com/artworks-x-t500x500.jpg");
        // ссылка не на плейлист — пропуск
        assert!(playlist_entry("soundcloud", &json!({"title": "T", "url": "https://soundcloud.com/u/track"})).is_none());
    }

    #[test]
    fn playlist_maps_tracks_and_drops_stubs() {
        let info = json!({"title": "Миксы", "entries": [
            {"_type": "url", "ie_key": "Youtube", "id": "abc", "title": "Daft Punk - One More Time", "duration": 320.0},
            null,
            {"ie_key": "Youtube", "id": "gone1", "title": "[Deleted video]"},
            {"ie_key": "Youtube", "id": "priv1", "title": "[Private video]"},
            {"ie_key": "YoutubeTab", "id": "UC1", "title": "канал"},
        ]});
        let p = playlist_from_info("youtube", &info);
        assert_eq!(p["title"], "Миксы");
        let tracks = p["tracks"].as_array().unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!((tracks[0]["id"].as_str(), tracks[0]["artist"].as_str()), (Some("abc"), Some("Daft Punk")));
        assert_eq!(playlist_from_info("youtube", &json!({}))["title"], "Плейлист");
    }

    #[test]
    fn playlist_is_capped_at_2000() {
        let entries: Vec<Value> = (0..2500)
            .map(|i| json!({"ie_key": "Youtube", "id": format!("v{i}"), "title": format!("T{i}")}))
            .collect();
        let p = playlist_from_info("youtube", &json!({"entries": entries}));
        assert_eq!(p["tracks"].as_array().unwrap().len(), PLAYLIST_CAP);
    }

    #[test]
    fn collection_and_playlist_args() {
        let opts = Opts {
            flat: true,
            cookies: vec!["--cookies-from-browser".into(), "firefox".into()],
            deno: Some("d".into()),
            ..Default::default()
        };
        assert_eq!(
            cli_args(&opts, PLAYLISTS_URL),
            ["-J", "--no-warnings", "--no-progress", "--flat-playlist", "--cookies-from-browser", "firefox",
             "--js-runtimes", "deno:d", "--", PLAYLISTS_URL]
        );
        let opts = Opts { flat: true, extra: playlist_extra(), ..Default::default() };
        assert_eq!(
            cli_args(&opts, "https://www.youtube.com/playlist?list=LL"),
            ["-J", "--no-warnings", "--no-progress", "--flat-playlist", "--playlist-end", "2000",
             "--", "https://www.youtube.com/playlist?list=LL"]
        );
    }

    #[test]
    fn youtube_channel_from_link_or_handle() {
        let ch = |s: &str| youtube_channel(s);
        assert_eq!(ch("@LofiGirl").as_deref(), Some("https://www.youtube.com/@LofiGirl"));
        assert_eq!(ch("LofiGirl").as_deref(), Some("https://www.youtube.com/@LofiGirl"));
        assert_eq!(ch("https://www.youtube.com/@LofiGirl/playlists?x=1").as_deref(), Some("https://www.youtube.com/@LofiGirl"));
        assert_eq!(ch("m.youtube.com/channel/UCSJ4gkVC6NrvII8umztf0Ow").as_deref(), Some("https://www.youtube.com/channel/UCSJ4gkVC6NrvII8umztf0Ow"));
        assert_eq!(ch("youtube.com/user/someone").as_deref(), Some("https://www.youtube.com/user/someone"));
        for bad in ["", "https://example.com/@x", "https://www.youtube.com/watch?v=abc", "a b", "youtube.com/channel/XX1"] {
            assert!(ch(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn youtube_channel_playlists_are_links() {
        let info = json!({"entries": [
            {"id": "PLD4WCKZfeUfs", "title": "lofi rain"},
            {"id": "PLD4WCKZfeUfs", "title": "дубль"},
            {"id": "bad id", "title": "x"},
            {"id": "OLAK5uy_abc", "title": "Album", "playlist_count": 9}
        ]});
        let c = youtube_channel_collections(&info);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0]["id"], "https://www.youtube.com/playlist?list=PLD4WCKZfeUfs");
        assert_eq!(c[1]["count"], 9);
        assert!(classify_playlist_ref("youtube", c[1]["id"].as_str().unwrap()).is_ok());
        assert!(is_no_playlists_tab("ERROR: [youtube:tab] @MrBeast: This channel does not have a playlists tab"));
    }

    #[test]
    fn is_forbidden_recognises_classified_403() {
        let wrapped = classify("ERROR: HTTP Error 403: Forbidden").message;
        assert!(is_forbidden(&wrapped));
        assert!(is_forbidden("Источник отказал в доступе (HTTP 403)"));
    }

    #[test]
    fn classify_orders_403_before_cookies_and_narrows_404() {
        // подсказка про cookies в ошибке 403 не должна помечать аккаунт протухшим
        let f = classify("ERROR: HTTP Error 403: Forbidden; pass --cookies to yt-dlp");
        assert_eq!(f.code, REFUSED);
        assert!(f.message.starts_with("Источник отказал в доступе"));
        // явный вход важнее 403, а одни cookies без 403 → NEED_LOGIN
        assert_eq!(classify("Sign in to confirm (HTTP 403)").code, NEED_LOGIN);
        assert_eq!(classify("ERROR: Use --cookies-from-browser").code, NEED_LOGIN);
        // «fragment 404» — не NOT_FOUND, а явный 404 — NOT_FOUND
        assert_eq!(classify("ERROR: fragment 404 failed to download").code, GENERAL);
        assert_eq!(classify("ERROR: HTTP Error 404: Not Found").code, NOT_FOUND);
        assert_eq!(classify("ERROR: 404: Not Found").code, NOT_FOUND);
    }

    #[test]
    fn untitled_entry_urls_filters_unsafe_urls() {
        let info = json!({"entries": [
            {"url": "https://soundcloud.com/u/ok"},
            {"url": "http://soundcloud.com/u/ok2"},
            {"url": "--exec=calc"},
            {"url": "file:///etc/passwd"},
            {"url": "https://soundcloud.com/u/with space"},
            {"url": "https://soundcloud.com/u/ctrl\nline"},
        ]});
        assert_eq!(
            untitled_entry_urls(&info),
            ["https://soundcloud.com/u/ok", "http://soundcloud.com/u/ok2"]
        );
    }

    #[test]
    fn url_key_normalises_soundcloud_api_urls() {
        let want = "api.soundcloud.com/tracks/47127631";
        for u in [
            "https://api.soundcloud.com/tracks/47127631",
            "https://api-v2.soundcloud.com/tracks/47127631?client_id=x",
            "https://api-v2.soundcloud.com/tracks/soundcloud%3Atracks%3A47127631",
            "https://api.soundcloud.com/tracks/soundcloud:tracks:47127631/",
        ] {
            assert_eq!(url_key(u), want, "{u:?}");
        }
    }

    #[test]
    fn classify_playlist_ref_strips_fragment() {
        assert_eq!(
            classify_playlist_ref("youtube", "https://www.youtube.com/playlist?list=PL1#x").unwrap(),
            "https://www.youtube.com/playlist?list=PL1"
        );
        assert_eq!(
            classify_playlist_ref("soundcloud", "https://soundcloud.com/u/sets/s#t=10").unwrap(),
            "https://soundcloud.com/u/sets/s"
        );
    }
}
