//! Адаптер ZeroDB на yt-dlp: порт zerodb_ytdlp.py без Python. Протокол — docs/adapters.md.
//! Одна строка JSON-RPC в stdin, одна строка ответа в stdout.

mod config;
mod deezer;
mod files;
mod logic;
mod mp4;
mod rpc;
mod spotify;
mod ytdlp;
mod ytmusic;

use std::io::{self, BufRead, Write};

fn main() {
    let mut line = String::new();
    let _ = io::stdin().lock().read_line(&mut line);
    let resp = rpc::handle(&line);
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{resp}");
    let _ = out.flush();
}
