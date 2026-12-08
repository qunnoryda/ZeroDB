//! Проверка кроссфейда и скорости на синтезированных тонах (тихо, громкость 3 %).
//! `cargo run -p audio --example crossfade -- [скорость] [кроссфейд_мс]`

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use audio::{AudioEngine, AudioEvent, EngineConfig};

fn write_tone(path: &Path, rate: u32, freq: f32, secs: f32) {
    let frames = (rate as f32 * secs) as u32;
    let data_len = frames * 2 * 2;
    let mut f = std::fs::File::create(path).unwrap();
    f.write_all(b"RIFF").unwrap();
    f.write_all(&(36 + data_len).to_le_bytes()).unwrap();
    f.write_all(b"WAVEfmt ").unwrap();
    f.write_all(&16u32.to_le_bytes()).unwrap();
    f.write_all(&1u16.to_le_bytes()).unwrap();
    f.write_all(&2u16.to_le_bytes()).unwrap();
    f.write_all(&rate.to_le_bytes()).unwrap();
    f.write_all(&(rate * 4).to_le_bytes()).unwrap();
    f.write_all(&4u16.to_le_bytes()).unwrap();
    f.write_all(&16u16.to_le_bytes()).unwrap();
    f.write_all(b"data").unwrap();
    f.write_all(&data_len.to_le_bytes()).unwrap();
    let mut buf = Vec::with_capacity(data_len as usize);
    for i in 0..frames {
        let s = ((2.0 * std::f32::consts::PI * freq * i as f32 / rate as f32).sin() * 12000.0) as i16;
        buf.extend_from_slice(&s.to_le_bytes());
        buf.extend_from_slice(&s.to_le_bytes());
    }
    f.write_all(&buf).unwrap();
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let speed: f32 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(1.0);
    let xfade: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(3000);
    let dir = std::env::temp_dir().join("zerodb-xfade-test");
    std::fs::create_dir_all(&dir)?;
    let a: PathBuf = dir.join("a.wav");
    let b: PathBuf = dir.join("b.wav");
    write_tone(&a, 44_100, 440.0, 8.0);
    write_tone(&b, 48_000, 660.0, 6.0);

    let engine = AudioEngine::new(EngineConfig::default())?;
    let events = engine.take_events().unwrap();
    engine.set_volume(0.03_f32.sqrt());
    engine.set_speed(speed);
    println!("устройства: {:?}", engine.output_devices()?);
    let t0 = Instant::now();
    engine.open(&a)?;
    engine.preload(&b, 1.0, xfade)?;
    engine.play()?;
    let deadline = Duration::from_secs(20);
    let mut last_pos = 0;
    while t0.elapsed() < deadline {
        match events.recv_timeout(Duration::from_millis(200)) {
            Ok(AudioEvent::Position { seq, position_ms, .. }) => {
                if position_ms / 1000 != last_pos / 1000 {
                    println!("{:6.2} с  трек {seq} позиция {position_ms} мс", t0.elapsed().as_secs_f32());
                }
                last_pos = position_ms;
            }
            Ok(AudioEvent::TrackChanged { seq, duration_ms }) => {
                println!("{:6.2} с  ПЕРЕХОД на трек {seq} ({duration_ms:?} мс)", t0.elapsed().as_secs_f32());
            }
            Ok(AudioEvent::EndOfTrack { seq }) => {
                println!("{:6.2} с  КОНЕЦ трека {seq}", t0.elapsed().as_secs_f32());
                break;
            }
            Ok(other) => println!("{:6.2} с  {other:?}", t0.elapsed().as_secs_f32()),
            Err(_) => {}
        }
    }
    let tel = engine.telemetry_snapshot()?;
    println!("устройство: {}, недогрузок: {}", tel.device_name, tel.underruns);
    Ok(())
}
