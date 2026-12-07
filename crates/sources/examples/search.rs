//! Live smoke test for one provider.
//!
//! Usage: `cargo run -p sources --example search -- <provider> <query...>`
//! Providers: `subsonic`, `jamendo`, `ia`, `audius`.
//!
//! - subsonic: reads SUBSONIC_URL, SUBSONIC_USER, SUBSONIC_PASSWORD; defaults to the public
//!   demo server https://demo.navidrome.org (demo / demo).
//! - jamendo: needs JAMENDO_CLIENT_ID; skipped with a message if it is missing.

use std::env;
use std::process::ExitCode;

use sources::{Audius, InternetArchive, Jamendo, JamendoConfig, Source, Subsonic, SubsonicConfig};

const LIMIT: usize = 5;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.len() < 2 {
        eprintln!("usage: search <subsonic|jamendo|ia|audius> <query...>");
        return ExitCode::from(2);
    }
    let query = args[1..].join(" ");

    let source: Box<dyn Source> = match args[0].as_str() {
        "subsonic" => {
            let cfg = SubsonicConfig {
                base_url: env::var("SUBSONIC_URL")
                    .unwrap_or_else(|_| "https://demo.navidrome.org".into()),
                username: env::var("SUBSONIC_USER").unwrap_or_else(|_| "demo".into()),
                password: env::var("SUBSONIC_PASSWORD").unwrap_or_else(|_| "demo".into()),
            };
            match Subsonic::new(cfg) {
                Ok(s) => Box::new(s),
                Err(e) => return fail(e),
            }
        }
        "jamendo" => match env::var("JAMENDO_CLIENT_ID") {
            Ok(id) if !id.trim().is_empty() => Box::new(Jamendo::new(JamendoConfig { client_id: id })),
            _ => {
                println!("skipped: JAMENDO_CLIENT_ID is not set");
                return ExitCode::SUCCESS;
            }
        },
        "ia" => Box::new(InternetArchive::new()),
        "audius" => Box::new(Audius::new()),
        other => {
            eprintln!("unknown provider {other:?}");
            return ExitCode::from(2);
        }
    };

    println!("provider: {:?}, query: {query:?}, limit: {LIMIT}", source.kind());
    match source.search(&query, LIMIT) {
        Ok(tracks) => {
            println!("{} result(s)", tracks.len());
            for t in tracks {
                println!(
                    "- {} | {} | {} | format={} | duration_ms={:?}",
                    t.title,
                    t.artist,
                    t.license.name.as_deref().unwrap_or("no licence info"),
                    t.format.as_deref().unwrap_or("-"),
                    t.duration_ms,
                );
                println!(
                    "    actions: stream={} download={} open_source_page={}",
                    t.actions.stream, t.actions.download, t.actions.open_source_page
                );
                if let Some(page) = &t.page_url {
                    println!("    page: {page}");
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => fail(e),
    }
}

fn fail(e: sources::SourceError) -> ExitCode {
    eprintln!("error: {e}");
    ExitCode::FAILURE
}
