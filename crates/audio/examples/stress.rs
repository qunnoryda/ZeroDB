//! Звук под нагрузкой, как во время игры: `cargo run --release -p audio --example stress -- <файл> [секунд]`
//! Без звука (громкость 0) играет файл, занимает все ядра потоками с повышенным приоритетом, раз в
//! секунду сбрасывает рабочий набор (как плеер, уходя в фон) и печатает,
//! сколько раз опустели кольцо декодера и буфер Windows. Нужно настоящее устройство вывода.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use audio::{AudioEngine, EngineConfig};

#[cfg(windows)]
fn raise_priority() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
    };
    // SAFETY: псевдодескриптор своего потока, вызов без указателей.
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
}

#[cfg(windows)]
fn trim_memory() {
    use windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: псевдодескриптор своего процесса, вызов без указателей.
    unsafe {
        K32EmptyWorkingSet(GetCurrentProcess());
    }
}

#[cfg(not(windows))]
fn raise_priority() {}

#[cfg(not(windows))]
fn trim_memory() {}

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args.next().ok_or_else(|| anyhow::anyhow!("usage: stress <audio file> [seconds]"))?;
    let seconds: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(8);

    let engine = AudioEngine::new(EngineConfig::default())?;
    engine.set_volume(0.0);
    engine.open(&path)?;
    engine.play()?;
    thread::sleep(Duration::from_secs(2));
    let before = engine.telemetry_snapshot()?;

    let stop = Arc::new(AtomicBool::new(false));
    let threads = thread::available_parallelism().map_or(8, |n| n.get()) * 2;
    let burners: Vec<_> = (0..threads)
        .map(|_| {
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                raise_priority();
                while !stop.load(Ordering::Relaxed) {
                    std::hint::spin_loop();
                }
            })
        })
        .collect();
    for _ in 0..seconds {
        thread::sleep(Duration::from_secs(1));
        trim_memory();
    }
    stop.store(true, Ordering::Relaxed);
    for b in burners {
        let _ = b.join();
    }

    let after = engine.telemetry_snapshot()?;
    println!(
        "потоков нагрузки: {threads}, {seconds} с; кольцо опустело: {}, буфер Windows опустел: {}, сыграно: {} мс",
        after.underruns - before.underruns,
        after.device_starvations - before.device_starvations,
        after.position_ms - before.position_ms,
    );
    engine.stop()
}
