//! Manual smoke test: `cargo run -p audio --example play -- <file>`
//! Plays the file for 3 seconds and prints engine events. Requires a real output device.

use std::path::Path;
use std::time::{Duration, Instant};

use audio::{AudioEngine, EngineConfig};

fn main() -> anyhow::Result<()> {
    let path = std::env::args()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("usage: play <audio file>"))?;

    let engine = AudioEngine::new(EngineConfig::default())?;
    let events = engine.take_events().expect("event receiver already taken");

    let info = engine.open(Path::new(&path))?;
    println!("opened: {info:?}");

    engine.play()?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match events.recv_timeout(left) {
            Ok(ev) => println!("{ev:?}"),
            Err(_) => break,
        }
    }

    engine.stop()?;
    println!("telemetry: {:?}", engine.telemetry_snapshot()?);
    Ok(())
}
