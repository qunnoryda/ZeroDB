//! Общий тестовый сервер: отвечает на один запрос заданным ответом и отдаёт то, что пришло.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

/// Локальный сервер на свободном порту. Возвращает адрес и поток, который после ответа отдаст
/// полученный запрос (строка + заголовки + тело).
pub fn serve_once(status: u16, body: &'static str) -> (String, std::thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", listener.local_addr().unwrap());
    let join = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut head = String::new();
        let mut len = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = v.trim().parse().unwrap();
            }
            if line == "\r\n" || line.is_empty() {
                break;
            }
            head.push_str(&line);
        }
        let mut body_in = vec![0u8; len];
        reader.read_exact(&mut body_in).unwrap();
        let mut out = stream;
        write!(
            out,
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        head + &String::from_utf8(body_in).unwrap()
    });
    (addr, join)
}

/// Как `serve_once`, но тело обрывается: объявлено 100 байт, отправлено 3, соединение закрыто.
pub fn serve_truncated(status: u16) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut len = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = v.trim().parse().unwrap();
            }
            if line == "\r\n" || line.is_empty() {
                break;
            }
        }
        let mut body_in = vec![0u8; len];
        reader.read_exact(&mut body_in).unwrap();
        let mut out = stream;
        write!(out, "HTTP/1.1 {status} X\r\nContent-Length: 100\r\nConnection: close\r\n\r\nabc").unwrap();
    });
    addr
}
