//! Ручная проверка перемотки движком без окна (беззвучно, нужно устройство вывода):
//! `cargo run -p audio --example seek -- <файл>...`. Для каждого файла прыгает вперёд и назад
//! и проверяет, что позиция после перемотки идёт дальше.

use std::path::Path;
use std::thread::sleep;
use std::time::Duration;

use audio::{AudioEngine, EngineConfig};

fn main() -> anyhow::Result<()> {
    let files: Vec<String> = std::env::args().skip(1).collect();
    anyhow::ensure!(!files.is_empty(), "usage: seek <файл>...");
    let engine = AudioEngine::new(EngineConfig::default())?;
    engine.set_muted(true);
    let mut stuck = 0;
    for f in &files {
        let info = engine.open(Path::new(f))?;
        let duration = info.duration_ms.unwrap_or(0);
        println!("{f}: {} {} Гц, {duration} мс", info.codec_name, info.source_sample_rate);
        engine.play()?;
        sleep(Duration::from_millis(500));
        for percent in [50, 20, 80, 10, 60, 30, 70, 5] {
            let target = duration * percent / 100;
            engine.seek(target)?;
            // Ядро после перемотки заново готовит следующий трек.
            engine.preload(Path::new(&files[0]), 1.0, 0)?;
            sleep(Duration::from_millis(700));
            let t = engine.telemetry_snapshot()?;
            let ok = t.position_ms > target + 200 && t.position_ms < target + 1500;
            engine.pause()?;
            let paused = engine.telemetry_snapshot()?.position_ms;
            engine.play()?;
            let ok = ok && paused >= t.position_ms && paused < t.position_ms + 500;
            stuck += usize::from(!ok);
            println!("  {target} -> {}, пауза {paused} {:?} {}", t.position_ms, t.state, if ok { "ок" } else { "ЗАСТРЯЛО" });
        }
        // Частые команды: две перемотки подряд и пауза через короткое время.
        for i in 0..40u64 {
            let target = duration * (i * 37 % 95) / 100;
            let wait = i * 13 % 120;
            engine.seek(duration / 2)?;
            engine.seek(target)?;
            engine.preload(Path::new(&files[0]), 1.0, 0)?;
            sleep(Duration::from_millis(wait));
            engine.pause()?;
            let paused = engine.telemetry_snapshot()?.position_ms;
            engine.play()?;
            if paused < target || paused > target + wait + 400 {
                stuck += 1;
                println!("  частые: {target} через {wait} мс -> {paused} ОШИБКА");
            }
        }
        engine.stop()?;
    }
    anyhow::ensure!(stuck == 0, "перемоток с ошибкой: {stuck}");
    Ok(())
}
