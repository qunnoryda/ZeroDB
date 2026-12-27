//! Синхронизация коллекции: таблица `sync_rows` в Supabase (схема — `server/supabase/migrations`).
//!
//! - отправка — `POST /rest/v1/rpc/push_rows` с пачкой строк; сервер заменяет строку, только если
//!   присланная новее (`updated_at`), и сам выдаёт ей новый `server_seq`;
//! - получение — `GET /rest/v1/sync_rows?server_seq=gt.N`, по порядку `server_seq`, страницами;
//! - дозапрос — строки по списку `uid` (запись или плейлист, на которые ссылается полученная строка).
//!
//! Правила доступа на сервере пропускают только строки вошедшего пользователя, поэтому `user_id`
//! клиент не передаёт и не видит. [`SyncApi`] — общий вид для настоящего сервера и для тестового в памяти.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Config;

/// Строк в одном запросе отправки.
pub const PUSH_CHUNK: usize = 500;
/// Строк на странице получения (столько же отдаёт Supabase по умолчанию).
pub const PULL_PAGE: usize = 1000;
/// `uid` в одном дозапросе.
const FETCH_CHUNK: usize = 100;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(60);

/// Виды строк (как в ограничении `kind` на сервере).
pub mod kind {
    pub const RECORDING: &str = "recording";
    pub const PLAYLIST: &str = "playlist";
    pub const PLAYLIST_ITEM: &str = "playlist_item";
    pub const FAVORITE: &str = "favorite";
    pub const HISTORY: &str = "history";
    /// Настройка (uid — ключ). Нужен SQL 0002 на сервере.
    pub const SETTING: &str = "setting";
    /// Сохранённый альбом каталога (uid — `deezer:<id>`). Нужен SQL 0002 на сервере.
    pub const SAVED_RELEASE: &str = "saved_release";
}

/// Строка синхронизации.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SyncRow {
    pub kind: String,
    pub uid: String,
    #[serde(default)]
    pub data: Value,
    #[serde(default)]
    pub deleted: bool,
    /// Время изменения на устройстве, мс Unix.
    pub updated_at: i64,
    /// Номер изменения на сервере (только в ответах; при отправке не передаётся).
    #[serde(default, skip_serializing)]
    pub server_seq: i64,
}

/// Ошибка синхронизации.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncError {
    /// Нет связи, таймаут.
    Network(String),
    /// Токен доступа не принят (истёк или отозван): нужно продлить сессию.
    Unauthorized,
    /// На сервере нет таблицы или функции синхронизации: SQL из `server/supabase` не применён.
    NotSetUp,
    /// Сервер не знает новых видов строк (настройки, альбомы): не применён SQL 0002.
    Outdated,
    /// Сервер временно недоступен или перегружен.
    Unavailable(u16),
    /// Прочее: код и текст сервера (для журнала).
    Other(u16, String),
}

impl SyncError {
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Network(_) | Self::Unavailable(_))
    }
}

/// Разбор ошибки PostgREST по коду ответа и телу `{"code":"PGRST…","message":"…"}`.
pub fn parse_error(status: u16, body: &str) -> SyncError {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let code = v["code"].as_str().unwrap_or("");
    let message = v["message"].as_str().unwrap_or("").to_owned();
    match (status, code) {
        (_, "PGRST202" | "PGRST205" | "42P01" | "42883") => SyncError::NotSetUp,
        (_, "23514") if message.contains("kind") => SyncError::Outdated,
        (401, _) | (_, "PGRST301" | "PGRST302" | "PGRST303") => SyncError::Unauthorized,
        (403, _) if message.to_lowercase().contains("jwt") => SyncError::Unauthorized,
        (429 | 500..=599, _) => SyncError::Unavailable(status),
        _ => SyncError::Other(status, message),
    }
}

/// Сервер синхронизации.
pub trait SyncApi: Send + Sync {
    /// Отправляет строки (не больше [`PUSH_CHUNK`]); возвращает, сколько изменилось на сервере.
    fn push(&self, token: &str, rows: &[SyncRow]) -> Result<u64, SyncError>;
    /// Строки с `server_seq > after` по возрастанию, не больше `limit`.
    fn pull(&self, token: &str, after: i64, limit: usize) -> Result<Vec<SyncRow>, SyncError>;
    /// Строки вида `kind` с перечисленными `uid` (не больше 100 за раз).
    fn fetch(&self, token: &str, kind: &str, uids: &[String]) -> Result<Vec<SyncRow>, SyncError>;
}

/// Побеждает ли `new` строку `old` с тем же (`kind`, `uid`): новее `updated_at`; при равном времени
/// удаление побеждает изменение. Те же правила, что на сервере (SQL 0001) и в [`MemoryServer`].
pub fn supersedes(new: &SyncRow, old: &SyncRow) -> bool {
    new.updated_at > old.updated_at || (new.updated_at == old.updated_at && new.deleted && !old.deleted)
}

/// Отправка любого числа строк кусками; дубликаты (`kind`, `uid`) в одной пачке сервер не принимает,
/// поэтому остаётся победившая версия каждой строки (см. [`supersedes`]).
pub fn push_all(api: &dyn SyncApi, token: &str, rows: &[SyncRow]) -> Result<u64, SyncError> {
    let mut seen: HashMap<(&str, &str), usize> = HashMap::new();
    let mut unique: Vec<&SyncRow> = Vec::with_capacity(rows.len());
    for row in rows {
        match seen.get(&(row.kind.as_str(), row.uid.as_str())) {
            Some(&i) if !supersedes(row, unique[i]) => {}
            Some(&i) => unique[i] = row,
            None => {
                seen.insert((row.kind.as_str(), row.uid.as_str()), unique.len());
                unique.push(row);
            }
        }
    }
    let mut changed = 0;
    if unique.len() == rows.len() {
        // Дубликатов нет — отправляем исходные срезы без клонирования.
        for chunk in rows.chunks(PUSH_CHUNK) {
            changed += api.push(token, chunk)?;
        }
    } else {
        for chunk in unique.chunks(PUSH_CHUNK) {
            let owned: Vec<SyncRow> = chunk.iter().map(|r| (*r).clone()).collect();
            changed += api.push(token, &owned)?;
        }
    }
    Ok(changed)
}

/// Все строки новее `after`; второе значение — наибольший полученный `server_seq` (или `after`).
pub fn pull_all(api: &dyn SyncApi, token: &str, after: i64) -> Result<(Vec<SyncRow>, i64), SyncError> {
    let mut cursor = after;
    let mut all = Vec::new();
    loop {
        let page = api.pull(token, cursor, PULL_PAGE)?;
        let full = page.len() >= PULL_PAGE;
        if let Some(last) = page.iter().map(|r| r.server_seq).max() {
            cursor = cursor.max(last);
        }
        all.extend(page);
        if !full {
            return Ok((all, cursor));
        }
    }
}

/// Дозапрос строк по `uid` любым числом.
pub fn fetch_all(api: &dyn SyncApi, token: &str, kind: &str, uids: &[String]) -> Result<Vec<SyncRow>, SyncError> {
    let mut out = Vec::new();
    for chunk in uids.chunks(FETCH_CHUNK) {
        out.extend(api.fetch(token, kind, chunk)?);
    }
    Ok(out)
}

/// Настоящий сервер: Supabase Data API.
pub struct RestSync {
    config: Config,
    agent: ureq::Agent,
}

impl RestSync {
    pub fn new(config: Config) -> Self {
        let agent_config = ureq::Agent::config_builder()
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_global(Some(TOTAL_TIMEOUT))
            .user_agent(concat!("ZeroDB/", env!("CARGO_PKG_VERSION")))
            .http_status_as_error(false)
            .build();
        Self { config, agent: ureq::Agent::new_with_config(agent_config) }
    }

    fn rest_url(&self, path: &str) -> String {
        format!("{}/rest/v1/{}", self.config.url, path)
    }

    fn get_rows(&self, token: &str, query: &str) -> Result<Vec<SyncRow>, SyncError> {
        let url = self.rest_url(&format!("sync_rows?select=kind,uid,data,deleted,updated_at,server_seq&{query}"));
        let mut resp = self
            .agent
            .get(url.as_str())
            .header("apikey", self.config.key.as_str())
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/json")
            .call()
            .map_err(|e| SyncError::Network(e.to_string()))?;
        let status = resp.status().as_u16();
        let body = resp.body_mut().read_to_string().map_err(|e| SyncError::Network(e.to_string()))?;
        if !(200..300).contains(&status) {
            return Err(parse_error(status, &body));
        }
        serde_json::from_str(&body).map_err(|e| SyncError::Other(status, format!("ответ не разобран: {e}")))
    }
}

/// `uid` годится для фильтра `in.(…)`: буквы, цифры, `-`, `_`, `:` (`deezer:<id>`) и `.` (`ui.theme`).
/// Запятая, скобки, кавычки и пробелы запрещены: они ломают список в фильтре. В URL `:` и `.`
/// допустимы как есть (RFC 3986, query), поэтому процентное кодирование не нужно.
fn safe_uid(uid: &str) -> bool {
    !uid.is_empty() && uid.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
}

impl SyncApi for RestSync {
    fn push(&self, token: &str, rows: &[SyncRow]) -> Result<u64, SyncError> {
        if rows.is_empty() {
            return Ok(0);
        }
        let url = self.rest_url("rpc/push_rows");
        let body = json!({ "rows": rows }).to_string();
        let mut resp = self
            .agent
            .post(url.as_str())
            .header("apikey", self.config.key.as_str())
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .send(body)
            .map_err(|e| SyncError::Network(e.to_string()))?;
        let status = resp.status().as_u16();
        let text = resp.body_mut().read_to_string().map_err(|e| SyncError::Network(e.to_string()))?;
        if !(200..300).contains(&status) {
            return Err(parse_error(status, &text));
        }
        // неразобранное число — не «0 строк», а ошибка ответа
        text.trim().parse::<u64>().map_err(|_| SyncError::Other(status, format!("не число в ответе: {text}")))
    }

    fn pull(&self, token: &str, after: i64, limit: usize) -> Result<Vec<SyncRow>, SyncError> {
        self.get_rows(token, &format!("server_seq=gt.{after}&order=server_seq.asc&limit={limit}"))
    }

    fn fetch(&self, token: &str, kind: &str, uids: &[String]) -> Result<Vec<SyncRow>, SyncError> {
        let list: Vec<&str> = uids.iter().map(String::as_str).filter(|u| safe_uid(u)).collect();
        if list.is_empty() || !safe_uid(kind) {
            return Ok(Vec::new());
        }
        self.get_rows(token, &format!("kind=eq.{kind}&uid=in.({})", list.join(",")))
    }
}

/// Сервер в памяти с теми же правилами (тесты ядра: два «устройства» на одном сервере).
#[derive(Default)]
pub struct MemoryServer {
    inner: Mutex<MemoryState>,
}

#[derive(Default)]
struct MemoryState {
    /// Сервер без SQL 0002: строки настроек и альбомов отклоняются всей пачкой, как в Postgres.
    old_schema: bool,
    seq: i64,
    rows: HashMap<(String, String), SyncRow>,
}

impl MemoryServer {
    /// Сервер без SQL 0002 (не знает настроек и альбомов).
    pub fn with_old_schema() -> Self {
        let server = Self::default();
        server.inner.lock().unwrap_or_else(|e| e.into_inner()).old_schema = true;
        server
    }

    /// Применить SQL 0002 к серверу в памяти.
    pub fn upgrade_schema(&self) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).old_schema = false;
    }

    /// Все строки сервера по порядку `server_seq` (для проверок в тестах).
    pub fn snapshot(&self) -> Vec<SyncRow> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut rows: Vec<SyncRow> = state.rows.values().cloned().collect();
        rows.sort_by_key(|r| r.server_seq);
        rows
    }
}

impl SyncApi for MemoryServer {
    fn push(&self, _token: &str, rows: &[SyncRow]) -> Result<u64, SyncError> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if state.old_schema && rows.iter().any(|r| r.kind == kind::SETTING || r.kind == kind::SAVED_RELEASE) {
            return Err(SyncError::Outdated);
        }
        let mut changed = 0;
        for row in rows {
            let key = (row.kind.clone(), row.uid.clone());
            // Как на сервере: новее — заменяет; при равном времени удаление побеждает изменение.
            if state.rows.get(&key).is_some_and(|old| !supersedes(row, old)) {
                continue;
            }
            state.seq += 1;
            let mut stored = row.clone();
            stored.server_seq = state.seq;
            state.rows.insert(key, stored);
            changed += 1;
        }
        Ok(changed)
    }

    fn pull(&self, _token: &str, after: i64, limit: usize) -> Result<Vec<SyncRow>, SyncError> {
        let mut rows: Vec<SyncRow> = self.snapshot().into_iter().filter(|r| r.server_seq > after).collect();
        rows.truncate(limit);
        Ok(rows)
    }

    fn fetch(&self, _token: &str, kind: &str, uids: &[String]) -> Result<Vec<SyncRow>, SyncError> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Ok(uids.iter().filter_map(|u| state.rows.get(&(kind.to_owned(), u.clone())).cloned()).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: &str, uid: &str, at: i64) -> SyncRow {
        SyncRow { kind: kind.into(), uid: uid.into(), data: json!({"n": at}), deleted: false, updated_at: at, server_seq: 0 }
    }

    #[test]
    fn memory_server_keeps_newest_and_ignores_repeats() {
        let s = MemoryServer::default();
        assert_eq!(s.push("t", &[row("playlist", "a", 10)]).unwrap(), 1);
        assert_eq!(s.push("t", &[row("playlist", "a", 10)]).unwrap(), 0, "повтор не меняет сервер");
        assert_eq!(s.push("t", &[row("playlist", "a", 5)]).unwrap(), 0, "старое не затирает новое");
        assert_eq!(s.push("t", &[row("playlist", "a", 20)]).unwrap(), 1);
        let rows = s.pull("t", 0, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].updated_at, rows[0].server_seq), (20, 2));
        assert!(s.pull("t", 2, 10).unwrap().is_empty());
    }

    #[test]
    fn deletion_wins_a_tie() {
        let s = MemoryServer::default();
        s.push("t", &[row("playlist", "a", 10)]).unwrap();
        let mut del = row("playlist", "a", 10);
        del.deleted = true;
        assert_eq!(s.push("t", &[del.clone()]).unwrap(), 1);
        assert_eq!(s.push("t", &[row("playlist", "a", 10)]).unwrap(), 0, "изменение с тем же временем не воскрешает");
        assert_eq!(s.push("t", &[del]).unwrap(), 0);
    }

    #[test]
    fn push_all_dedups_and_pull_all_pages() {
        let s = MemoryServer::default();
        let rows: Vec<SyncRow> = (0..1200).map(|i| row("history", &format!("h{i}"), i)).chain([row("history", "h1", 5000)]).collect();
        assert_eq!(push_all(&s, "t", &rows).unwrap(), 1200);
        let (all, cursor) = pull_all(&s, "t", 0).unwrap();
        assert_eq!(all.len(), 1200);
        assert_eq!(cursor, 1200);
        assert_eq!(all.iter().find(|r| r.uid == "h1").unwrap().updated_at, 5000);
        let got = fetch_all(&s, "t", "history", &["h3".into(), "nope".into()]).unwrap();
        assert_eq!(got.len(), 1);
    }

    #[test]
    fn push_all_deletion_wins_a_tie_inside_batch() {
        // Внутри одной пачки при равном updated_at удаление побеждает в любом порядке, как на сервере.
        let mut del = row("playlist", "a", 10);
        del.deleted = true;
        for batch in [vec![row("playlist", "a", 10), del.clone()], vec![del.clone(), row("playlist", "a", 10)]] {
            let s = MemoryServer::default();
            push_all(&s, "t", &batch).unwrap();
            let rows = s.snapshot();
            assert_eq!(rows.len(), 1);
            assert!(rows[0].deleted, "удаление должно остаться: {batch:?}");
        }
    }

    #[test]
    fn row_json_has_no_server_seq_when_sent() {
        let mut r = row("favorite", "f", 1);
        r.server_seq = 99;
        let text = serde_json::to_string(&r).unwrap();
        assert!(!text.contains("server_seq"));
        let back: SyncRow = serde_json::from_str(r#"{"kind":"favorite","uid":"f","data":{},"deleted":true,"updated_at":3,"server_seq":7}"#).unwrap();
        assert!(back.deleted);
        assert_eq!(back.server_seq, 7);
    }

    #[test]
    fn errors_are_classified() {
        assert_eq!(parse_error(404, r#"{"code":"PGRST205","message":"no table"}"#), SyncError::NotSetUp);
        assert_eq!(parse_error(404, r#"{"code":"PGRST202","message":"no fn"}"#), SyncError::NotSetUp);
        assert_eq!(parse_error(401, r#"{"code":"PGRST301","message":"JWT expired"}"#), SyncError::Unauthorized);
        assert_eq!(parse_error(503, ""), SyncError::Unavailable(503));
        assert_eq!(
            parse_error(400, r#"{"code":"23514","message":"new row for relation \"sync_rows\" violates check constraint \"sync_rows_kind_check\""}"#),
            SyncError::Outdated
        );
        assert_eq!(parse_error(400, r#"{"code":"22P02","message":"bad"}"#), SyncError::Other(400, "bad".into()));
        assert!(safe_uid("ab12-_") && !safe_uid("a,b") && !safe_uid(""));
        // Реальные uid: `deezer:<id>` для альбомов и `ui.theme` для настроек.
        assert!(safe_uid("deezer:12345") && safe_uid("ui.theme"));
        // Запятая, скобки, кавычки и пробелы ломают фильтр `in.(…)`: запрещены.
        for bad in ["a,b", "a)b", "a(b", "a\"b", "a'b", "a b", "a%2Cb", "a/b"] {
            assert!(!safe_uid(bad), "{bad}");
        }
    }

    #[test]
    fn push_reports_broken_body_instead_of_zero() {
        // Обрыв тела и нечисловой ответ раньше давали `Ok(0)`: «ни одна строка не изменилась».
        let api = RestSync::new(Config::new(&crate::testutil::serve_truncated(200), "k"));
        assert!(matches!(api.push("t", &[row("playlist", "a", 1)]), Err(SyncError::Network(_))));
        let (addr, join) = crate::testutil::serve_once(200, "oops");
        let api = RestSync::new(Config::new(&addr, "k"));
        assert!(matches!(api.push("t", &[row("playlist", "a", 1)]), Err(SyncError::Other(200, _))));
        join.join().unwrap();
    }
}
