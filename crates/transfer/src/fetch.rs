//! Источник байтов: абстракция над HTTP и её реализация на ureq 3 (rustls).

use std::io::Read;
use std::time::Duration;

/// Запрос на скачивание. `range_start > 0` — докачка: менеджер выставляет его по размеру `.part`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DownloadRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub range_start: u64,
}

/// Открытый поток ответа.
pub struct OpenedStream {
    /// Полный размер объекта (не остатка), если сервер его сообщил.
    pub total_len: Option<u64>,
    /// Сервер поддерживает Range (`Accept-Ranges: bytes` или ответ 206).
    pub accepts_range: bool,
    /// С какого байта объекта идёт `reader`. Меньше `range_start`, если сервер проигнорировал Range
    /// (тогда менеджер обрезает `.part`). Всегда 0 для ответа 200.
    pub start_offset: u64,
    pub reader: Box<dyn Read + Send>,
}

/// Ошибки открытия потока.
#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("таймаут: {0}")]
    Timeout(String),
    #[error("сетевая ошибка: {0}")]
    Network(String),
    #[error("HTTP {0}")]
    Http(u16),
}

/// Открывает поток байтов. Реализация может быть фейковой (тесты) или HTTP.
pub trait Fetcher: Send + Sync {
    fn open(&self, req: &DownloadRequest) -> Result<OpenedStream, FetchError>;
}

/// User-Agent вида `Phonotheque/<версия> (personal desktop music player)`.
pub const USER_AGENT: &str = concat!("Phonotheque/", env!("CARGO_PKG_VERSION"), " (personal desktop music player)");

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
/// Потолок на чтение всего тела: большие файлы качаются долго, но зависший сокет должен закрыться.
const BODY_TIMEOUT: Duration = Duration::from_secs(60 * 30);

/// Fetcher поверх ureq 3. Один агент на все загрузки.
pub struct HttpFetcher {
    agent: ureq::Agent,
}

impl HttpFetcher {
    pub fn new() -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_recv_response(Some(RESPONSE_TIMEOUT))
            .timeout_recv_body(Some(BODY_TIMEOUT))
            .user_agent(USER_AGENT)
            // Статусы разбираем сами: 206 и 416 нужны для докачки.
            .http_status_as_error(false)
            .build();
        Self { agent: ureq::Agent::new_with_config(config) }
    }
}

impl Default for HttpFetcher {
    fn default() -> Self {
        Self::new()
    }
}

fn map_transport(err: ureq::Error) -> FetchError {
    match err {
        ureq::Error::Timeout(t) => FetchError::Timeout(t.to_string()),
        other => FetchError::Network(other.to_string()),
    }
}

/// `Content-Range: bytes 100-999/1000` → (начало, полный размер).
fn parse_content_range(value: &str) -> Option<(u64, Option<u64>)> {
    let rest = value.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (start, _end) = range.split_once('-')?;
    let start = start.trim().parse().ok()?;
    let total = match total.trim() {
        "*" => None,
        t => Some(t.parse().ok()?),
    };
    Some((start, total))
}

/// Файл, уже скачанный адаптером (`file:<путь>`): только из `adapter_files_dir()`.
fn open_adapter_file(path: &str, range_start: u64) -> Result<OpenedStream, FetchError> {
    use std::io::{Seek, SeekFrom};
    let path = std::path::Path::new(path);
    if !core_model::adapters::is_adapter_file(path) {
        return Err(FetchError::Network(format!("файл вне папки адаптеров: {}", path.display())));
    }
    let mut f = std::fs::File::open(path).map_err(|e| FetchError::Network(e.to_string()))?;
    let total = f.metadata().map_err(|e| FetchError::Network(e.to_string()))?.len();
    let start = range_start.min(total);
    f.seek(SeekFrom::Start(start)).map_err(|e| FetchError::Network(e.to_string()))?;
    Ok(OpenedStream { total_len: Some(total), accepts_range: true, start_offset: start, reader: Box::new(f) })
}

impl Fetcher for HttpFetcher {
    fn open(&self, req: &DownloadRequest) -> Result<OpenedStream, FetchError> {
        if let Some(path) = req.url.strip_prefix(core_model::adapters::ADAPTER_FILE_PREFIX) {
            return open_adapter_file(path, req.range_start);
        }
        let mut builder = self.agent.get(&req.url);
        for (name, value) in &req.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        if req.range_start > 0 {
            builder = builder.header("Range", format!("bytes={}-", req.range_start));
        }
        let response = builder.call().map_err(map_transport)?;
        let status = response.status().as_u16();
        let headers = response.headers();
        let header_str = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_owned);

        let (start_offset, total_len, accepts_range) = match status {
            206 => {
                let (start, total) = header_str("content-range")
                    .as_deref()
                    .and_then(parse_content_range)
                    .unwrap_or((req.range_start, None));
                (start, total, true)
            }
            200 => {
                let len = header_str("content-length").and_then(|v| v.parse().ok());
                let ranges = header_str("accept-ranges").is_some_and(|v| v.contains("bytes"));
                (0, len, ranges)
            }
            s if (200..300).contains(&s) => (0, None, false),
            s => return Err(FetchError::Http(s)),
        };

        let reader = response.into_body().into_reader();
        Ok(OpenedStream { total_len, accepts_range, start_offset, reader: Box::new(reader) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_parses_start_and_total() {
        assert_eq!(parse_content_range("bytes 100-999/1000"), Some((100, Some(1000))));
        assert_eq!(parse_content_range("bytes 0-9/*"), Some((0, None)));
        assert_eq!(parse_content_range("items 1-2/3"), None);
    }

    #[test]
    fn adapter_file_only_from_adapter_dir() {
        let dir = core_model::adapters::adapter_files_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let ok = dir.join(format!("fetch-test-{}.m4a", std::process::id()));
        std::fs::write(&ok, b"0123456789").unwrap();
        let mut s = HttpFetcher::new()
            .open(&DownloadRequest { url: format!("file:{}", ok.display()), headers: vec![], range_start: 4 })
            .unwrap();
        assert_eq!((s.total_len, s.start_offset), (Some(10), 4));
        let mut rest = String::new();
        s.reader.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "456789");
        drop(s);
        std::fs::remove_file(&ok).unwrap();

        let outside = std::env::temp_dir().join(format!("fetch-outside-{}.m4a", std::process::id()));
        std::fs::write(&outside, b"x").unwrap();
        let sneaky = format!("file:{}", dir.join("..").join(outside.file_name().unwrap()).display());
        assert!(HttpFetcher::new().open(&DownloadRequest { url: sneaky, headers: vec![], range_start: 0 }).is_err());
        std::fs::remove_file(&outside).unwrap();
    }

    #[test]
    fn user_agent_names_the_app() {
        assert!(USER_AGENT.starts_with("Phonotheque/"));
        assert!(USER_AGENT.ends_with("(personal desktop music player)"));
    }
}
