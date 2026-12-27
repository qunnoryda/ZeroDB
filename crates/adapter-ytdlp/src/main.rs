//! Адаптер ZeroDB на yt-dlp: порт zerodb_ytdlp.py без Python. Протокол — docs/adapters.md.
//! Одна строка JSON-RPC в stdin, одна строка ответа в stdout.

mod bundle;
mod config;
mod deezer;
mod direct;
mod files;
mod logic;
mod rpc;
mod soundcloud;
mod spotify;
mod ytdlp;
mod ytmusic;

use std::io::{self, BufRead, Write};

fn main() {
    if std::env::args_os().nth(1).is_some_and(|a| a == "--install-ytdlp") {
        std::process::exit(bundle::install_command());
    }
    let mut line = String::new();
    let _ = io::stdin().lock().read_line(&mut line);
    let resp = rpc::handle(&line);
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{resp}");
    let _ = out.flush();
}
