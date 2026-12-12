//! Вход через внешний сервис (Google, GitHub) по схеме Supabase OAuth с PKCE.
//!
//! Программа открывает в браузере `…/auth/v1/authorize`. После входа Supabase перенаправляет на
//! `http://127.0.0.1:<порт>/callback?code=…` — локальный приёмник [`Loopback`] забирает код.
//! Код меняется на сессию только вместе с `code_verifier` ([`crate::AuthClient::exchange_code`]),
//! поэтому перехваченный код без верификатора бесполезен. Страницы в браузере короткие: русский
//! текст и английская строка, как в остальных экранах входа Supabase.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::Config;
use crate::auth::AuthError;

/// Первый порт локального приёмника.
pub const PORT_FIRST: u16 = 47821;
/// Последний порт локального приёмника (берётся первый свободный из диапазона).
pub const PORT_LAST: u16 = 47830;
/// Как часто проверяем приход соединения и отмену.
const POLL: Duration = Duration::from_millis(150);
/// Сколько ждём первую строку запроса от браузера.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Пара PKCE: `verifier` остаётся у программы, в браузер уходит только `challenge`.
#[derive(Clone, PartialEq, Eq)]
pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

impl std::fmt::Debug for Pkce {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pkce").field("challenge", &self.challenge).finish_non_exhaustive()
    }
}

impl Pkce {
    /// Новая пара: случайный `verifier` из 32 байт и его хеш SHA-256 как `challenge`.
    pub fn new() -> Self {
        let mut bytes = [0u8; 32];
        getrandom::getrandom(&mut bytes).expect("системный генератор случайных чисел недоступен");
        let verifier = base64url(&bytes);
        let challenge = challenge_for(&verifier);
        Self { verifier, challenge }
    }
}

impl Default for Pkce {
    fn default() -> Self {
        Self::new()
    }
}

/// `code_challenge` для `verifier` (метод S256).
pub fn challenge_for(verifier: &str) -> String {
    base64url(&Sha256::digest(verifier.as_bytes()))
}

/// Base64 в варианте URL (`-`, `_`) без дополнения `=`.
pub fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len() * 4 / 3 + 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        // Из трёх байтов выходит 4 символа; неполный хвост даёт 2 или 3 символа без дополнения.
        for i in 0..=chunk.len() {
            let index = ((n >> (18 - 6 * i)) & 0x3f) as usize;
            out.push(char::from(ALPHABET[index]));
        }
    }
    out
}

/// Адрес входа: `…/auth/v1/authorize?provider=…&redirect_to=…&code_challenge=…`.
pub fn authorize_url(config: &Config, provider: &str, redirect_to: &str, challenge: &str) -> String {
    format!(
        "{}/auth/v1/authorize?provider={}&redirect_to={}&code_challenge={}&code_challenge_method=s256",
        config.url,
        percent_encode(provider),
        percent_encode(redirect_to),
        percent_encode(challenge)
    )
}

/// Процентное кодирование для значения параметра запроса (кроме unreserved символов).
pub fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Декодирование значения параметра: `%XX` и `+` (пробел). Битые последовательности остаются как есть.
pub fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                match u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Локальный приёмник ответа входа на `127.0.0.1`.
pub struct Loopback {
    listener: TcpListener,
    port: u16,
}

impl Loopback {
    /// Занимает первый свободный порт из диапазона [`PORT_FIRST`]..=[`PORT_LAST`].
    pub fn bind() -> Result<Self, AuthError> {
        for port in PORT_FIRST..=PORT_LAST {
            if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) {
                return Ok(Self { listener, port });
            }
        }
        Err(AuthError::Other(0, format!("нет свободного порта {PORT_FIRST}–{PORT_LAST} для входа")))
    }

    /// Адрес, куда Supabase вернёт браузер.
    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}/callback", self.port)
    }

    /// Ждёт код входа. Выходит по таймауту, по отмене (`cancel`) или при ответе провайдера с ошибкой.
    pub fn wait(self, timeout: Duration, cancel: &AtomicBool) -> Result<String, AuthError> {
        self.listener.set_nonblocking(true).map_err(|e| AuthError::Other(0, e.to_string()))?;
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.load(Ordering::SeqCst) {
                return Err(AuthError::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(AuthError::BrowserTimeout);
            }
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if let Some(result) = handle_request(stream) {
                        return result;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(POLL),
                Err(e) => return Err(AuthError::Other(0, e.to_string())),
            }
        }
    }
}

/// Разбирает один запрос браузера. `None` — это не ответ входа (например `/favicon.ico`), ждём дальше.
fn handle_request(stream: TcpStream) -> Option<Result<String, AuthError>> {
    // На Windows принятое соединение может унаследовать неблокирующий режим слушающего сокета.
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let mut stream = stream;
    let mut line = String::new();
    if BufReader::new(&stream).read_line(&mut line).is_err() {
        return None;
    }
    // Первая строка: `GET /callback?code=… HTTP/1.1`.
    let target = line.split_whitespace().nth(1).unwrap_or("");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != "/callback" {
        respond(&mut stream, "404 Not Found", &page("Страница не найдена", "Not found", ""));
        return None;
    }
    let params: Vec<(String, String)> = query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (percent_decode(k), percent_decode(v)))
        .collect();
    let get = |key: &str| params.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());

    if let Some(error) = get("error") {
        let detail = get("error_description").filter(|d| !d.is_empty()).unwrap_or(error);
        respond(&mut stream, "200 OK", &page("Вход не выполнен", "Sign-in failed.", &escape_html(&detail)));
        return Some(Err(AuthError::ProviderDenied(detail)));
    }
    match get("code").filter(|c| !c.is_empty()) {
        Some(code) => {
            respond(
                &mut stream,
                "200 OK",
                &page("ZeroDB: вход выполнен. Вкладку можно закрыть.", "Signed in. You can close this tab.", ""),
            );
            Some(Ok(code))
        }
        None => {
            respond(&mut stream, "400 Bad Request", &page("Вход не выполнен", "Sign-in failed.", "Нет кода входа."));
            None
        }
    }
}

fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
}

/// Простая страница ответа: тёмный фон, заголовок и строки по центру.
fn page(heading: &str, english: &str, detail: &str) -> String {
    format!(
        r##"<!DOCTYPE html><html lang="ru"><head><meta charset="utf-8"><title>ZeroDB</title>
<style>html,body{{margin:0;height:100%;background:#1b1b1f;color:#eeeeee;font-family:"Segoe UI",sans-serif}}
main{{height:100%;display:flex;flex-direction:column;align-items:center;justify-content:center;text-align:center}}
p{{margin:8px 0;color:#9a9aa3}}</style></head>
<body><main><h1>{heading}</h1><p>{detail}</p><p>{english}</p></main></body></html>"##
    )
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn pkce_challenge_matches_rfc7636_vector() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(challenge_for(verifier), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn new_pkce_pair_is_consistent_and_random() {
        let a = Pkce::new();
        let b = Pkce::new();
        assert_eq!(a.verifier.len(), 43);
        assert!(a.verifier.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        assert_eq!(challenge_for(&a.verifier), a.challenge);
        assert_ne!(a.verifier, b.verifier);
        assert!(!format!("{a:?}").contains(&a.verifier));
    }

    #[test]
    fn base64url_handles_tails_without_padding() {
        assert_eq!(base64url(b""), "");
        assert_eq!(base64url(b"f"), "Zg");
        assert_eq!(base64url(b"fo"), "Zm8");
        assert_eq!(base64url(b"foo"), "Zm9v");
        assert_eq!(base64url(&[0xfb, 0xff]), "-_8");
    }

    #[test]
    fn percent_encoding_round_trips() {
        assert_eq!(percent_encode("http://127.0.0.1:47821/callback"), "http%3A%2F%2F127.0.0.1%3A47821%2Fcallback");
        assert_eq!(percent_decode("a%20b+c%2F"), "a b c/");
        assert_eq!(percent_decode("bad%zz%"), "bad%zz%");
        assert_eq!(percent_decode(&percent_encode("к+ы")), "к+ы");
    }

    #[test]
    fn authorize_url_has_pkce_parameters() {
        let c = Config::new("https://x.supabase.co", "k");
        let url = authorize_url(&c, "github", "http://127.0.0.1:47821/callback", "abc");
        assert_eq!(
            url,
            "https://x.supabase.co/auth/v1/authorize?provider=github&redirect_to=http%3A%2F%2F127.0.0.1%3A47821%2Fcallback&code_challenge=abc&code_challenge_method=s256"
        );
    }

    /// Имитация браузера: отправляет запрос на порт приёмника (в отдельном потоке).
    fn browser(port: u16, request: &'static str) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
            s.write_all(request.as_bytes()).unwrap();
            let mut answer = String::new();
            let _ = s.read_to_string(&mut answer);
            answer
        })
    }

    #[test]
    fn loopback_returns_code_and_ignores_other_paths() {
        let lb = Loopback::bind().unwrap();
        let port = lb.port;
        assert_eq!(lb.redirect_uri(), format!("http://127.0.0.1:{port}/callback"));
        let waiter = std::thread::spawn(move || {
            let cancel = AtomicBool::new(false);
            lb.wait(Duration::from_secs(10), &cancel)
        });
        // Сначала запрос не того пути: приёмник отвечает 404 и продолжает ждать.
        let favicon = browser(port, "GET /favicon.ico HTTP/1.1\r\nHost: x\r\n\r\n").join().unwrap();
        assert!(favicon.starts_with("HTTP/1.1 404"), "{favicon}");
        let callback = browser(port, "GET /callback?code=abc%2B1&state=s HTTP/1.1\r\nHost: x\r\n\r\n");
        assert_eq!(waiter.join().unwrap().unwrap(), "abc+1");
        assert!(callback.join().unwrap().starts_with("HTTP/1.1 200"));
    }

    #[test]
    fn loopback_reports_provider_error() {
        let lb = Loopback::bind().unwrap();
        let port = lb.port;
        let answer = browser(port, "GET /callback?error=access_denied&error_description=User+said+no HTTP/1.1\r\n\r\n");
        let cancel = AtomicBool::new(false);
        let err = lb.wait(Duration::from_secs(10), &cancel).unwrap_err();
        assert_eq!(err, AuthError::ProviderDenied("User said no".into()));
        assert!(answer.join().unwrap().contains("Вход не выполнен"));
    }

    #[test]
    fn loopback_stops_on_cancel_and_timeout() {
        let cancel = AtomicBool::new(true);
        let lb = Loopback::bind().unwrap();
        assert_eq!(lb.wait(Duration::from_secs(10), &cancel).unwrap_err(), AuthError::Cancelled);

        let cancel = AtomicBool::new(false);
        let lb = Loopback::bind().unwrap();
        assert_eq!(lb.wait(Duration::from_millis(300), &cancel).unwrap_err(), AuthError::BrowserTimeout);
    }
}
