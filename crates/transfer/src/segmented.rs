//! Звук по частям: диапазоны одного файла (YouTube) и куски HLS (SoundCloud) как один поток байтов.

use std::io::{self, Cursor, Read};
use std::time::Duration;

use core_model::mp4;
use core_model::stream::StreamLayout;

use crate::fetch::{DownloadRequest, FetchError, OpenedStream, map_transport, parse_content_range};

/// Потолок на один короткий запрос: зависшее соединение переоткрываем, а не ждём полчаса.
const PART_TIMEOUT: Duration = Duration::from_secs(45);
/// Сколько раз подряд повторять запрос, не получив ни байта.
const RETRIES: u32 = 2;
/// Кусок HLS длится секунды: больше этого — ответ не похож на звук.
const MAX_PART_BYTES: u64 = 64 * 1024 * 1024;

type Body = Box<dyn Read + Send>;
type Headers = Vec<(String, String)>;

fn get(agent: &ureq::Agent, url: &str, headers: &Headers, range: Option<(u64, u64)>) -> Result<ureq::http::Response<ureq::Body>, FetchError> {
    let mut builder = agent.get(url).config().timeout_global(Some(PART_TIMEOUT)).build();
    for (name, value) in headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    if let Some((from, to)) = range {
        builder = builder.header("Range", format!("bytes={from}-{to}"));
    }
    builder.call().map_err(map_transport)
}

fn other(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

// ------------------------------------------------------------- диапазоны

/// Файл по адресу запроса, взятый диапазонами по `step` байт. Всегда с начала: докачивать `.part` нельзя,
/// он мог остаться от другого варианта записи, а весь файл приходит за секунду-другую.
pub fn open_ranges(agent: &ureq::Agent, req: &DownloadRequest, step: u64) -> Result<OpenedStream, FetchError> {
    let step = step.max(1);
    let response = get(agent, &req.url, &req.headers, Some((0, step - 1)))?;
    match response.status().as_u16() {
        206 => {}
        // сервер не умеет диапазоны и прислал файл целиком: берём обычным запросом со своим таймаутом
        200 => {
            drop(response);
            let whole = DownloadRequest { range_start: 0, layout: StreamLayout::Whole, ..req.clone() };
            return crate::fetch::open_whole(agent, &whole);
        }
        s => return Err(FetchError::Http(s)),
    }
    let total = content_range(&response)
        .filter(|(start, _)| *start == 0)
        .and_then(|(_, total)| total)
        .ok_or_else(|| FetchError::Network("206 без размера файла".into()))?;
    let reader = RangeReader {
        agent: agent.clone(),
        url: req.url.clone(),
        headers: req.headers.clone(),
        step,
        pos: 0,
        chunk_end: step.min(total),
        total,
        body: Some(Box::new(response.into_body().into_reader())),
        failures: 0,
    };
    Ok(OpenedStream { total_len: Some(total), accepts_range: true, start_offset: 0, reader: Box::new(reader) })
}

fn content_range(response: &ureq::http::Response<ureq::Body>) -> Option<(u64, Option<u64>)> {
    parse_content_range(response.headers().get("content-range")?.to_str().ok()?)
}

struct RangeReader {
    agent: ureq::Agent,
    url: String,
    headers: Headers,
    step: u64,
    pos: u64,
    /// Конец текущего диапазона (не включая).
    chunk_end: u64,
    total: u64,
    body: Option<Body>,
    failures: u32,
}

impl RangeReader {
    fn open_next(&mut self) -> io::Result<Body> {
        let end = self.pos.saturating_add(self.step).min(self.total);
        let response = get(&self.agent, &self.url, &self.headers, Some((self.pos, end - 1))).map_err(other)?;
        let status = response.status().as_u16();
        if status != 206 {
            return Err(other(format!("HTTP {status}")));
        }
        if content_range(&response).is_none_or(|(start, total)| start != self.pos || total != Some(self.total)) {
            return Err(other("сервер прислал другой диапазон"));
        }
        self.chunk_end = end;
        Ok(Box::new(response.into_body().into_reader()))
    }
}

impl Read for RangeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.pos < self.total {
            let result = match self.body.as_mut() {
                Some(body) => {
                    let want = (self.chunk_end - self.pos).min(buf.len() as u64) as usize;
                    body.read(&mut buf[..want])
                }
                None => match self.open_next() {
                    Ok(body) => {
                        self.body = Some(body);
                        continue;
                    }
                    Err(e) => Err(e),
                },
            };
            match result {
                Ok(n) if n > 0 => {
                    self.failures = 0;
                    self.pos += n as u64;
                    if self.pos == self.chunk_end {
                        self.body = None;
                    }
                    return Ok(n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(e),
                // обрыв посреди диапазона: продолжаем с того же байта новым запросом
                broken => {
                    self.body = None;
                    self.failures += 1;
                    if self.failures > RETRIES {
                        return Err(broken.err().unwrap_or_else(|| io::ErrorKind::UnexpectedEof.into()));
                    }
                }
            }
        }
        Ok(0)
    }
}

// ------------------------------------------------------------- куски HLS

/// Куски `urls` подряд как один файл. Размер заранее неизвестен.
pub fn open_parts(
    agent: &ureq::Agent,
    headers: &Headers,
    urls: &[String],
    duration_ms: Option<u64>,
) -> Result<OpenedStream, FetchError> {
    let mut reader = PartsReader {
        agent: agent.clone(),
        headers: headers.clone(),
        urls: urls.to_vec().into_iter(),
        duration_ms,
        current: Cursor::new(Vec::new()),
    };
    // первый кусок — сразу: отказ сервера должен стать ошибкой открытия с понятной причиной
    let first = reader.urls.next().ok_or_else(|| FetchError::Network("нет кусков звука".into()))?;
    reader.current = Cursor::new(reader.fetch(&first)?);
    Ok(OpenedStream { total_len: None, accepts_range: false, start_offset: 0, reader: Box::new(reader) })
}

struct PartsReader {
    agent: ureq::Agent,
    headers: Headers,
    urls: std::vec::IntoIter<String>,
    duration_ms: Option<u64>,
    current: Cursor<Vec<u8>>,
}

impl PartsReader {
    fn fetch(&self, url: &str) -> Result<Vec<u8>, FetchError> {
        let mut failures = 0;
        loop {
            match self.fetch_once(url) {
                Ok(bytes) => return Ok(mp4::prepare_hls_part(bytes, self.duration_ms)),
                Err(FetchError::Http(s)) if s < 500 => return Err(FetchError::Http(s)),
                Err(e) if failures >= RETRIES => return Err(e),
                Err(_) => failures += 1,
            }
        }
    }

    fn fetch_once(&self, url: &str) -> Result<Vec<u8>, FetchError> {
        let response = get(&self.agent, url, &self.headers, None)?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(FetchError::Http(status));
        }
        response.into_body().into_with_config().limit(MAX_PART_BYTES).read_to_vec().map_err(map_transport)
    }
}

impl Read for PartsReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let n = self.current.read(buf)?;
            if n > 0 {
                return Ok(n);
            }
            let Some(url) = self.urls.next() else { return Ok(0) };
            self.current = Cursor::new(self.fetch(&url).map_err(other)?);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Fetcher, HttpFetcher};
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// Сервер на localhost: на каждый запрос (путь, Range) отвечает `answer`; ведёт журнал запросов.
    fn serve(answer: impl Fn(&str, Option<(usize, usize)>) -> Vec<u8> + Send + 'static) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let log = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&log);
        std::thread::spawn(move || {
            while let Ok((mut sock, _)) = listener.accept() {
                let mut reader = BufReader::new(sock.try_clone().unwrap());
                let (mut path, mut range) = (String::new(), None);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if path.is_empty() {
                        path = line.split(' ').nth(1).unwrap_or("").to_owned();
                    }
                    if let Some(r) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        let (a, b) = r.trim().split_once('-').unwrap();
                        range = Some((a.parse().unwrap(), b.parse().unwrap()));
                    }
                }
                seen.lock().unwrap().push(format!("{path} {range:?}"));
                let _ = sock.write_all(&answer(&path, range));
            }
        });
        (base, log)
    }

    fn response(status: &str, extra: &str, len: usize, body: &[u8]) -> Vec<u8> {
        let mut out = format!("HTTP/1.1 {status}\r\nContent-Length: {len}\r\nConnection: close\r\n{extra}\r\n").into_bytes();
        out.extend_from_slice(body);
        out
    }

    fn ranged(data: &[u8], (a, b): (usize, usize), cut: usize) -> Vec<u8> {
        let b = b.min(data.len() - 1);
        let body = &data[a..=b];
        let extra = format!("Content-Range: bytes {a}-{b}/{}\r\n", data.len());
        response("206 Partial Content", &extra, body.len(), &body[..body.len().min(cut)])
    }

    fn read(url: String, layout: StreamLayout) -> io::Result<(Option<u64>, Vec<u8>)> {
        let mut s = HttpFetcher::new()
            .open(&DownloadRequest { url, layout, range_start: 7, ..Default::default() })
            .map_err(other)?;
        assert_eq!(s.start_offset, 0);
        let mut out = Vec::new();
        s.reader.read_to_end(&mut out)?;
        Ok((s.total_len, out))
    }

    fn data(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn ranges_are_joined_and_broken_one_is_resumed() {
        let body = data(2500);
        let src = body.clone();
        let broken = Mutex::new(true);
        let (base, log) = serve(move |_, r| {
            let r = r.unwrap();
            // второй диапазон в первый раз обрывается на 100 байтах
            let cut = if r.0 == 1000 && std::mem::take(&mut *broken.lock().unwrap()) { 100 } else { usize::MAX };
            ranged(&src, r, cut)
        });
        let (total, got) = read(format!("{base}/a"), StreamLayout::Ranges(1000)).unwrap();
        assert_eq!((total, got == body), (Some(2500), true));
        assert_eq!(
            *log.lock().unwrap(),
            ["/a Some((0, 999))", "/a Some((1000, 1999))", "/a Some((1100, 2099))", "/a Some((2100, 2499))"]
        );
    }

    #[test]
    fn refused_range_is_error_not_short_file() {
        let src = data(2500);
        let (base, _) = serve(move |_, r| match r.unwrap() {
            r if r.0 == 0 => ranged(&src, r, usize::MAX),
            _ => response("403 Forbidden", "", 0, b""),
        });
        assert!(read(format!("{base}/a"), StreamLayout::Ranges(1000)).is_err());
    }

    #[test]
    fn server_without_ranges_gives_whole_file() {
        let body = data(2500);
        let src = body.clone();
        let (base, _) = serve(move |_, _| response("200 OK", "", src.len(), &src));
        assert_eq!(read(format!("{base}/a"), StreamLayout::Ranges(1000)).unwrap(), (Some(2500), body));
    }

    #[test]
    fn parts_are_joined_in_order() {
        let (base, _) = serve(|path, _| match path {
            "/missing" => response("404 Not Found", "", 0, b""),
            p => response("200 OK", "", p.len(), p.as_bytes()),
        });
        let urls = |names: &[&str]| names.iter().map(|n| format!("{base}{n}")).collect::<Vec<_>>();
        let parts = |names: &[&str]| StreamLayout::Parts { urls: urls(names), duration_ms: Some(1000) };
        assert_eq!(read(String::new(), parts(&["/init", "/1", "/2"])).unwrap(), (None, b"/init/1/2".to_vec()));
        assert!(read(String::new(), parts(&["/init", "/missing"])).is_err());
        assert!(read(String::new(), parts(&[])).is_err());
    }
}
