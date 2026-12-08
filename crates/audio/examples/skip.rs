//! Manual smoke test of skipping with a gapless preload, the way the core drives the engine:
//! `cargo run -p audio --example skip -- <a> <b> <c>`. Requires a real output device.

use std::path::Path;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use audio::{AudioEngine, AudioEvent, EngineConfig};

fn drain(events: &Receiver<AudioEvent>, secs: f32, label: &str) {
    let deadline = Instant::now() + Duration::from_secs_f32(secs);
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match events.recv_timeout(left) {
            Ok(AudioEvent::Position { seq, position_ms, .. }) => println!("[{label}] seq {seq} pos {position_ms}"),
            Ok(ev) => println!("[{label}] {ev:?}"),
            Err(_) => break,
        }
    }
}

fn main() -> anyhow::Result<()> {
    let files: Vec<String> = std::env::args().skip(1).collect();
    anyhow::ensure!(files.len() >= 3, "usage: skip <a> <b> <c>");
    let engine = AudioEngine::new(EngineConfig::default())?;
    engine.set_volume(0.05);
    let events = engine.take_events().expect("events");
    for (i, f) in files.iter().enumerate() {
        let label = format!("track{i}");
        engine.set_track_gain(1.0);
        println!("open {i}: {:?}", engine.open(Path::new(f)).map(|i| (i.seq, i.duration_ms)));
        println!("play {i}: {:?}", engine.play());
        if let Some(next) = files.get(i + 1) {
            println!("preload {}: {:?}", i + 1, engine.preload(Path::new(next), 1.0, 0));
        }
        drain(&events, 1.0, &label);
    }
    engine.stop()?;
    Ok(())
}
