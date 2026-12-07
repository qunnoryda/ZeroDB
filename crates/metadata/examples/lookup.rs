//! Live lookup across all services for one track. Not run by tests.
//!
//! Usage: cargo run -p metadata --example lookup -- "Artist - Title"

use metadata::{CoverArtArchive, Deezer, Http, Itunes, Lrclib, MusicBrainz};

fn main() {
    let arg = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
    let Some((artist, title)) = arg.split_once(" - ") else {
        eprintln!("usage: lookup \"Artist - Title\"");
        std::process::exit(2);
    };

    let http = Http::new();

    let mb = MusicBrainz::new(http.clone());
    match mb.search_recordings(title, artist, None) {
        Ok(list) => {
            for r in list.iter().take(5) {
                println!(
                    "MB   {} | {} | {:?} ms | score {} | releases {}",
                    r.title,
                    r.artist_credit,
                    r.length_ms,
                    r.score,
                    r.releases.len()
                );
            }
            if let Some(rel) = list.first().and_then(|r| r.releases.first()) {
                let caa = CoverArtArchive::new(http.clone());
                match caa.front_cover(&rel.id, 500) {
                    Ok(Some(bytes)) => {
                        println!("CAA  front cover for {}: {} bytes", rel.id, bytes.len())
                    }
                    Ok(None) => println!("CAA  no front cover for {}", rel.id),
                    Err(e) => println!("CAA  error: {e}"),
                }
            }
        }
        Err(e) => println!("MB   error: {e}"),
    }

    let dz = Deezer::new(http.clone());
    match dz.search_track(title, artist) {
        Ok(list) => {
            for t in list.iter().take(5) {
                println!(
                    "DZ   {} | {} | {} s | isrc {:?} | cover {:?}",
                    t.title, t.artist, t.duration_s, t.isrc, t.cover_xl
                );
            }
        }
        Err(e) => println!("DZ   error: {e}"),
    }

    let it = Itunes::new(http.clone());
    match it.search_song(title, artist) {
        Ok(list) => {
            for t in list.iter().take(5) {
                println!(
                    "iT   {} | {} | {:?} ms | art600 {:?}",
                    t.track_name,
                    t.artist_name,
                    t.track_time_millis,
                    t.artwork_600()
                );
            }
        }
        Err(e) => println!("iT   error: {e}"),
    }

    let lr = Lrclib::new(http);
    match lr.lyrics(title, artist, None, None) {
        Ok(Some(l)) => println!(
            "LRC  plain: {} | synced: {} | instrumental: {}",
            l.plain.as_deref().map_or(0, str::len),
            l.synced.as_deref().map_or(0, str::len),
            l.instrumental
        ),
        Ok(None) => println!("LRC  no lyrics"),
        Err(e) => println!("LRC  error: {e}"),
    }
}
