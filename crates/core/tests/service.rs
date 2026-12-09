use std::path::Path;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use core_model::*;
use metadata::musicbrainz::MbRecording;
use metadata::deezer::DzTrack;
use metadata::genius::GeniusSong;
use metadata::itunes::ItTrack;
use phono_core::enrich::{LyricsQuery, LyricsSummary, MetadataSource};
use phono_core::{CoreConfig, CoreHandle, PlayerEvent, PlayerPort, spawn_with_source};
use storage::Db;

/// Источник без сети: всё «не найдено». Нужен, чтобы тесты не ходили в интернет.
pub struct NullSource;

impl MetadataSource for NullSource {
    fn lyrics(&self, _: &LyricsQuery) -> anyhow::Result<Option<LyricsSummary>> {
        Ok(None)
    }
    fn mb_search(&self, _: &str, _: &str, _: Option<u64>) -> anyhow::Result<Vec<MbRecording>> {
        Ok(Vec::new())
    }
    fn caa_front(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(None)
    }
    fn dz_by_isrc(&self, _: &str) -> anyhow::Result<Option<DzTrack>> {
        Ok(None)
    }
    fn dz_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<DzTrack>> {
        Ok(Vec::new())
    }
    fn itunes_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<ItTrack>> {
        Ok(Vec::new())
    }
    fn genius_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<GeniusSong>> {
        Ok(Vec::new())
    }
    fn genius_lyrics(&self, _: &str) -> anyhow::Result<Option<String>> {
        Ok(None)
    }
    fn download(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(None)
    }
}

#[derive(Default)]
struct FakePlayer {
    log: Arc<Mutex<Vec<String>>>,
    /// Последний выданный `seq`: открытия и предзагрузки делят счётчик, как в движке.
    last_seq: u64,
}

impl PlayerPort for FakePlayer {
    fn open(&mut self, path: &Path) -> anyhow::Result<u64> {
        self.log.lock().unwrap().push(format!("open {}", path.file_name().unwrap().to_string_lossy()));
        self.last_seq += 1;
        Ok(self.last_seq)
    }
    fn play(&mut self) -> anyhow::Result<()> {
        self.log.lock().unwrap().push("play".into());
        Ok(())
    }
    fn pause(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn stop(&mut self) -> anyhow::Result<()> {
        self.log.lock().unwrap().push("stop".into());
        Ok(())
    }
    fn seek(&mut self, _: u64) -> anyhow::Result<()> {
        Ok(())
    }
    fn set_volume(&mut self, _: f32) {}
    fn set_muted(&mut self, _: bool) {}
    fn preload(&mut self, path: &Path, _gain: f32, crossfade_ms: u32) -> anyhow::Result<u64> {
        self.log.lock().unwrap().push(format!("preload {}", path.file_name().unwrap().to_string_lossy()));
        if crossfade_ms > 0 {
            self.log.lock().unwrap().push(format!("xfade {crossfade_ms}"));
        }
        self.last_seq += 1;
        Ok(self.last_seq)
    }
    fn clear_preload(&mut self) -> anyhow::Result<()> {
        self.log.lock().unwrap().push("clear".into());
        Ok(())
    }
}

/// Минимальный PCM WAV: 0,5 с тишины, 44,1 кГц, 16 бит, моно.
fn write_wav(path: &Path) {
    let samples = 22_050u32;
    let data_len = samples * 2;
    let mut b = Vec::new();
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data_len).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&44_100u32.to_le_bytes());
    b.extend_from_slice(&88_200u32.to_le_bytes());
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&16u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data_len.to_le_bytes());
    b.resize(b.len() + data_len as usize, 0);
    std::fs::write(path, b).unwrap();
}

fn wait_for(rx: &mpsc::Receiver<CoreEvent>, mut pred: impl FnMut(&CoreEvent) -> bool) -> CoreEvent {
    loop {
        let e = rx.recv_timeout(Duration::from_secs(10)).expect("событие не пришло");
        if pred(&e) {
            return e;
        }
    }
}

#[test]
fn scan_list_play_and_auto_advance() {
    let tmp = tempfile::tempdir().unwrap();
    let music = tmp.path().join("music");
    std::fs::create_dir_all(&music).unwrap();
    write_wav(&music.join("a.wav"));
    write_wav(&music.join("b.wav"));

    let log = Arc::new(Mutex::new(Vec::new()));
    let player = FakePlayer { log: log.clone(), ..Default::default() };
    let (tx, rx) = mpsc::channel();
    let config = CoreConfig { db_path: tmp.path().join("library.db"), covers_dir: tmp.path().join("covers") };
    let (core, join) = spawn_with_source(config, Box::new(player), Box::new(move |e| {
        let _ = tx.send(e);
    }), Box::new(NullSource))
    .unwrap();

    wait_for(&rx, |e| matches!(e, CoreEvent::FullSnapshot { .. }));
    core.send(UiCommand::Library(LibraryCommand::AddRoot { path: music.to_string_lossy().into_owned() }));
    wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::ScanProgress { done: true, .. })));
    let CoreEvent::Library(LibraryEvent::Tracks { total, rows, .. }) =
        wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::Tracks { .. })))
    else {
        unreachable!()
    };
    assert_eq!(total, 2);
    let titles: Vec<_> = rows.iter().map(|r| r.title.as_str()).collect();
    assert!(titles.contains(&"a") && titles.contains(&"b"), "{titles:?}");

    // Поставить оба в очередь и включить первый.
    let a = rows.iter().find(|r| r.title == "a").unwrap().recording_id;
    let b = rows.iter().find(|r| r.title == "b").unwrap().recording_id;
    core.send(UiCommand::EnqueueRecording { recording_id: b, candidate_id: None, mode: EnqueueMode::AppendEnd });
    core.send(UiCommand::PlayRecording { recording_id: a, candidate_id: None, enqueue_mode: EnqueueMode::PlayNow });
    let sink = core.player_sink();
    sink(PlayerEvent::Playing { seq: 1, position_ms: 0, duration_ms: Some(500) });
    wait_for(&rx, |e| matches!(e, CoreEvent::PlaybackUpdated(p) if p.status == PlaybackStatus::Playing));

    // Конец трека → автоматически следующий.
    sink(PlayerEvent::EndOfTrack { seq: 1 });
    wait_for(&rx, |e| matches!(e, CoreEvent::PlaybackUpdated(p) if p.active_recording_id == Some(b)));

    // Поиск по названию файла.
    core.send(UiCommand::StartSearch {
        request_id: SearchRequestId(1),
        query: "b".into(),
        provider_filter: None,
        local_only: true,
    });
    let CoreEvent::SearchBatch { rows, .. } = wait_for(&rx, |e| matches!(e, CoreEvent::SearchBatch { .. })) else {
        unreachable!()
    };
    assert_eq!(rows.len(), 1);

    core.send(UiCommand::Shutdown);
    join.join().unwrap();
    // Only open/play calls matter here; preload and clear calls are interleaved with them.
    let log = log.lock().unwrap().clone();
    let calls: Vec<_> = log.iter().filter(|c| c.starts_with("open") || *c == "play").cloned().collect();
    assert_eq!(&calls[..4], &["open a.wav", "play", "open b.wav", "play"], "{log:?}");
}

#[test]
fn track_changed_advances_queue_without_reopening() {
    let tmp = tempfile::tempdir().unwrap();
    let music = tmp.path().join("music");
    std::fs::create_dir_all(&music).unwrap();
    write_wav(&music.join("a.wav"));
    write_wav(&music.join("b.wav"));

    let log = Arc::new(Mutex::new(Vec::new()));
    let player = FakePlayer { log: log.clone(), ..Default::default() };
    let (tx, rx) = mpsc::channel();
    let config = CoreConfig { db_path: tmp.path().join("library.db"), covers_dir: tmp.path().join("covers") };
    let (core, join) = spawn_with_source(config, Box::new(player), Box::new(move |e| {
        let _ = tx.send(e);
    }), Box::new(NullSource))
    .unwrap();

    wait_for(&rx, |e| matches!(e, CoreEvent::FullSnapshot { .. }));
    core.send(UiCommand::Library(LibraryCommand::AddRoot { path: music.to_string_lossy().into_owned() }));
    wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::ScanProgress { done: true, .. })));
    let CoreEvent::Library(LibraryEvent::Tracks { rows, .. }) =
        wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::Tracks { .. })))
    else {
        unreachable!()
    };
    let a = rows.iter().find(|r| r.title == "a").unwrap().recording_id;
    let b = rows.iter().find(|r| r.title == "b").unwrap().recording_id;

    // Queue [a, b]; starting a preloads b (the queue itself must not move on preload).
    core.send(UiCommand::EnqueueRecording { recording_id: b, candidate_id: None, mode: EnqueueMode::AppendEnd });
    core.send(UiCommand::PlayRecording { recording_id: a, candidate_id: None, enqueue_mode: EnqueueMode::PlayNow });
    let sink = core.player_sink();
    sink(PlayerEvent::Playing { seq: 1, position_ms: 0, duration_ms: Some(500) });
    wait_for(&rx, |e| matches!(e, CoreEvent::PlaybackUpdated(p) if p.status == PlaybackStatus::Playing));

    // The engine crossed into b without a stream restart.
    sink(PlayerEvent::TrackChanged { seq: 2, duration_ms: Some(900) });
    let CoreEvent::PlaybackUpdated(p) = wait_for(&rx, |e| {
        matches!(e, CoreEvent::PlaybackUpdated(p) if p.active_recording_id == Some(b) && p.status == PlaybackStatus::Playing)
    }) else {
        unreachable!()
    };
    assert_eq!(p.position_ms, 0);
    assert_eq!(p.duration_ms, Some(900));

    core.send(UiCommand::Shutdown);
    join.join().unwrap();
    let log = log.lock().unwrap().clone();
    let opens: Vec<_> = log.iter().filter(|c| c.starts_with("open")).cloned().collect();
    assert_eq!(opens, ["open a.wav"], "{log:?}");
    let preload_pos = log.iter().position(|c| c == "preload b.wav").expect("b preloaded");
    assert!(preload_pos > log.iter().position(|c| c == "play").unwrap(), "{log:?}");
    // Nothing follows b, so the preload is cleared once b is current.
    assert_eq!(log.last().map(String::as_str), Some("stop"), "{log:?}");
    assert!(log.iter().skip(preload_pos).any(|c| c == "clear"), "{log:?}");
}

/// «Стоп» за миг до бесшовного перехода: движок уже переключился, и его `TrackChanged` приходит после
/// остановки. Ядро не должно продвинуть очередь и показать «Играет».
#[test]
fn stop_right_before_gapless_switch_wins() {
    let tmp = tempfile::tempdir().unwrap();
    let music = tmp.path().join("music");
    std::fs::create_dir_all(&music).unwrap();
    write_wav(&music.join("a.wav"));
    write_wav(&music.join("b.wav"));

    let log = Arc::new(Mutex::new(Vec::new()));
    let player = FakePlayer { log: log.clone(), ..Default::default() };
    let (tx, rx) = mpsc::channel();
    let config = CoreConfig { db_path: tmp.path().join("library.db"), covers_dir: tmp.path().join("covers") };
    let (core, join) = spawn_with_source(config, Box::new(player), Box::new(move |e| {
        let _ = tx.send(e);
    }), Box::new(NullSource))
    .unwrap();

    wait_for(&rx, |e| matches!(e, CoreEvent::FullSnapshot { .. }));
    core.send(UiCommand::Library(LibraryCommand::AddRoot { path: music.to_string_lossy().into_owned() }));
    wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::ScanProgress { done: true, .. })));
    let CoreEvent::Library(LibraryEvent::Tracks { rows, .. }) =
        wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::Tracks { .. })))
    else {
        unreachable!()
    };
    let a = rows.iter().find(|r| r.title == "a").unwrap().recording_id;
    let b = rows.iter().find(|r| r.title == "b").unwrap().recording_id;

    core.send(UiCommand::EnqueueRecording { recording_id: b, candidate_id: None, mode: EnqueueMode::AppendEnd });
    core.send(UiCommand::PlayRecording { recording_id: a, candidate_id: None, enqueue_mode: EnqueueMode::PlayNow });
    let sink = core.player_sink();
    sink(PlayerEvent::Playing { seq: 1, position_ms: 480, duration_ms: Some(500) });
    wait_for(&rx, |e| matches!(e, CoreEvent::PlaybackUpdated(p) if p.status == PlaybackStatus::Playing));

    core.send(UiCommand::Stop);
    wait_for(&rx, |e| matches!(e, CoreEvent::PlaybackUpdated(p) if p.status == PlaybackStatus::Stopped));
    // Запоздалый переход на b (seq 2 — предзагрузка) и метка конца громкости как точка синхронизации.
    sink(PlayerEvent::TrackChanged { seq: 2, duration_ms: Some(500) });
    core.send(UiCommand::SetVolume { volume: 0.3 });
    let last = loop {
        let e = rx.recv_timeout(Duration::from_secs(10)).expect("событие не пришло");
        if let CoreEvent::PlaybackUpdated(p) = &e {
            assert!(
                !(p.active_recording_id == Some(b) || p.status == PlaybackStatus::Playing),
                "после «Стоп» переход не должен сработать: {p:?}"
            );
            if (p.volume - 0.3).abs() < 1e-6 {
                break p.clone();
            }
        }
    };
    assert_eq!(last.status, PlaybackStatus::Stopped);
    assert_eq!(last.active_recording_id, Some(a));

    core.send(UiCommand::Shutdown);
    join.join().unwrap();
}

/// Пауза за миг до бесшовного перехода: трек сменился, но статус остаётся «Пауза».
#[test]
fn pause_right_before_gapless_switch_stays_paused() {
    let tmp = tempfile::tempdir().unwrap();
    let music = tmp.path().join("music");
    std::fs::create_dir_all(&music).unwrap();
    write_wav(&music.join("a.wav"));
    write_wav(&music.join("b.wav"));

    let log = Arc::new(Mutex::new(Vec::new()));
    let player = FakePlayer { log: log.clone(), ..Default::default() };
    let (tx, rx) = mpsc::channel();
    let config = CoreConfig { db_path: tmp.path().join("library.db"), covers_dir: tmp.path().join("covers") };
    let (core, join) = spawn_with_source(config, Box::new(player), Box::new(move |e| {
        let _ = tx.send(e);
    }), Box::new(NullSource))
    .unwrap();

    wait_for(&rx, |e| matches!(e, CoreEvent::FullSnapshot { .. }));
    core.send(UiCommand::Library(LibraryCommand::AddRoot { path: music.to_string_lossy().into_owned() }));
    wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::ScanProgress { done: true, .. })));
    let CoreEvent::Library(LibraryEvent::Tracks { rows, .. }) =
        wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::Tracks { .. })))
    else {
        unreachable!()
    };
    let a = rows.iter().find(|r| r.title == "a").unwrap().recording_id;
    let b = rows.iter().find(|r| r.title == "b").unwrap().recording_id;

    core.send(UiCommand::EnqueueRecording { recording_id: b, candidate_id: None, mode: EnqueueMode::AppendEnd });
    core.send(UiCommand::PlayRecording { recording_id: a, candidate_id: None, enqueue_mode: EnqueueMode::PlayNow });
    let sink = core.player_sink();
    sink(PlayerEvent::Playing { seq: 1, position_ms: 480, duration_ms: Some(500) });
    wait_for(&rx, |e| matches!(e, CoreEvent::PlaybackUpdated(p) if p.status == PlaybackStatus::Playing));

    // Пауза у самой границы: движок перешёл на b и уже стоит на паузе.
    core.send(UiCommand::Pause);
    sink(PlayerEvent::Paused { seq: 1, position_ms: 495, no_device: false });
    wait_for(&rx, |e| matches!(e, CoreEvent::PlaybackUpdated(p) if p.status == PlaybackStatus::Paused));
    sink(PlayerEvent::TrackChanged { seq: 2, duration_ms: Some(500) });
    let CoreEvent::PlaybackUpdated(p) =
        wait_for(&rx, |e| matches!(e, CoreEvent::PlaybackUpdated(p) if p.active_recording_id == Some(b)))
    else {
        unreachable!()
    };
    assert_eq!(p.status, PlaybackStatus::Paused, "переход не снимает паузу");

    core.send(UiCommand::Shutdown);
    join.join().unwrap();
}

/// После `Next` события прежнего трека (с его `seq`) и заменённой предзагрузки приходят с опозданием.
/// Они не должны продвинуть очередь ещё раз и не должны перезаписать позицию или длительность.
#[test]
fn stale_events_of_previous_track_are_ignored() {
    let tmp = tempfile::tempdir().unwrap();
    let music = tmp.path().join("music");
    std::fs::create_dir_all(&music).unwrap();
    write_wav(&music.join("a.wav"));
    write_wav(&music.join("b.wav"));

    let log = Arc::new(Mutex::new(Vec::new()));
    let player = FakePlayer { log: log.clone(), ..Default::default() };
    let (tx, rx) = mpsc::channel();
    let config = CoreConfig { db_path: tmp.path().join("library.db"), covers_dir: tmp.path().join("covers") };
    let (core, join) = spawn_with_source(config, Box::new(player), Box::new(move |e| {
        let _ = tx.send(e);
    }), Box::new(NullSource))
    .unwrap();

    wait_for(&rx, |e| matches!(e, CoreEvent::FullSnapshot { .. }));
    core.send(UiCommand::Library(LibraryCommand::AddRoot { path: music.to_string_lossy().into_owned() }));
    wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::ScanProgress { done: true, .. })));
    let CoreEvent::Library(LibraryEvent::Tracks { rows, .. }) =
        wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::Tracks { .. })))
    else {
        unreachable!()
    };
    let a = rows.iter().find(|r| r.title == "a").unwrap().recording_id;
    let b = rows.iter().find(|r| r.title == "b").unwrap().recording_id;

    // FakePlayer numbers: open a = 1, preload b = 2, open b (after Next) = 3.
    core.send(UiCommand::EnqueueRecording { recording_id: b, candidate_id: None, mode: EnqueueMode::AppendEnd });
    core.send(UiCommand::PlayRecording { recording_id: a, candidate_id: None, enqueue_mode: EnqueueMode::PlayNow });
    let sink = core.player_sink();
    sink(PlayerEvent::Playing { seq: 1, position_ms: 0, duration_ms: Some(500) });
    wait_for(&rx, |e| matches!(e, CoreEvent::PlaybackUpdated(p) if p.status == PlaybackStatus::Playing));

    core.send(UiCommand::NextTrack);
    wait_for(&rx, |e| matches!(e, CoreEvent::PlaybackUpdated(p) if p.active_recording_id == Some(b)));

    // Late events of a (seq 1) and of the replaced preload (seq 2) arrive after the open of b (seq 3).
    sink(PlayerEvent::Position { seq: 1, position_ms: 3000, duration_ms: Some(500) });
    sink(PlayerEvent::EndOfTrack { seq: 1 });
    sink(PlayerEvent::TrackChanged { seq: 2, duration_ms: Some(700) });
    // The current track starts playing at 500 ms; this is the last event the core handles.
    sink(PlayerEvent::Playing { seq: 3, position_ms: 500, duration_ms: Some(900) });
    wait_for(&rx, |e| matches!(e, CoreEvent::PlaybackUpdated(p) if p.duration_ms == Some(900)));

    core.send(UiCommand::RequestFreshSnapshot);
    let CoreEvent::FullSnapshot { playback, .. } =
        wait_for(&rx, |e| matches!(e, CoreEvent::FullSnapshot { .. }))
    else {
        unreachable!()
    };
    assert_eq!(playback.active_recording_id, Some(b), "{playback:?}");
    assert_eq!(playback.status, PlaybackStatus::Playing, "{playback:?}");
    assert_eq!(playback.duration_ms, Some(900), "{playback:?}");
    assert!((500..1500).contains(&playback.position_ms), "stale position overwrote: {playback:?}");

    core.send(UiCommand::Shutdown);
    join.join().unwrap();
    let log = log.lock().unwrap().clone();
    let opens: Vec<_> = log.iter().filter(|c| c.starts_with("open")).cloned().collect();
    assert_eq!(opens, ["open a.wav", "open b.wav"], "{log:?}");
    // Only the stop on shutdown: a stale EndOfTrack would have run past b and stopped the player first.
    assert_eq!(log.iter().filter(|c| *c == "stop").count(), 1, "stale event advanced the queue: {log:?}");
}

/// Запускает ядро на `db_path` и возвращает первый `FullSnapshot` с настройками.
fn start_and_read_settings(db_path: &Path, covers: &Path) -> (ReplayGainMode, f32, UiPrefs, CoreHandle, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel();
    let config = CoreConfig { db_path: db_path.to_path_buf(), covers_dir: covers.to_path_buf() };
    let (core, join) = spawn_with_source(config, Box::new(FakePlayer::default()), Box::new(move |e| {
        let _ = tx.send(e);
    }), Box::new(NullSource))
    .unwrap();
    let CoreEvent::FullSnapshot { replay_gain_mode, replay_gain_preamp_db, ui_prefs, .. } =
        wait_for(&rx, |e| matches!(e, CoreEvent::FullSnapshot { .. }))
    else {
        unreachable!()
    };
    (replay_gain_mode, replay_gain_preamp_db, ui_prefs, core, join)
}

#[test]
fn replay_gain_and_ui_prefs_survive_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("library.db");
    let covers = tmp.path().join("covers");

    let (mode, preamp, prefs, core, join) = start_and_read_settings(&db_path, &covers);
    assert_eq!(mode, ReplayGainMode::Track);
    assert_eq!(preamp, 0.0);
    assert_eq!(prefs, UiPrefs::default());

    core.send(UiCommand::SetReplayGain { mode: ReplayGainMode::Album, preamp_db: -3.5 });
    core.send(UiCommand::SetUiPrefs { prefs: UiPrefs { theme: ThemeMode::Dark, reduce_motion: true, discord_presence: false, check_updates: false } });
    core.send(UiCommand::Shutdown);
    join.join().unwrap();

    let (mode, preamp, prefs, core, join) = start_and_read_settings(&db_path, &covers);
    assert_eq!(mode, ReplayGainMode::Album);
    assert_eq!(preamp, -3.5);
    assert_eq!(prefs, UiPrefs { theme: ThemeMode::Dark, reduce_motion: true, discord_presence: false, check_updates: false });
    core.send(UiCommand::Shutdown);
    join.join().unwrap();
}

#[test]
fn equalizer_survives_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("library.db");
    let covers = tmp.path().join("covers");
    let read_eq = || {
        let (tx, rx) = mpsc::channel();
        let config = CoreConfig { db_path: db_path.clone(), covers_dir: covers.clone() };
        let (core, join) = spawn_with_source(config, Box::new(FakePlayer::default()), Box::new(move |e| {
            let _ = tx.send(e);
        }), Box::new(NullSource))
        .unwrap();
        let CoreEvent::FullSnapshot { equalizer, .. } = wait_for(&rx, |e| matches!(e, CoreEvent::FullSnapshot { .. }))
        else {
            unreachable!()
        };
        (equalizer, core, join)
    };

    let (eq, core, join) = read_eq();
    assert_eq!(eq, Equalizer::default());
    let mut custom = Equalizer::default().with_preset(5);
    custom.enabled = true;
    custom.bands_db[4] = 30.0; // обрежется до предела
    core.send(UiCommand::SetEqualizer { eq: custom });
    core.send(UiCommand::Shutdown);
    join.join().unwrap();

    let (eq, core, join) = read_eq();
    assert!(eq.enabled);
    assert_eq!(eq.preset, Some(5));
    assert_eq!(eq.bands_db[4], EQ_LIMIT_DB);
    core.send(UiCommand::Shutdown);
    join.join().unwrap();
}

#[test]
fn invalid_saved_settings_fall_back_to_defaults() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("library.db");
    let covers = tmp.path().join("covers");
    {
        let db = Db::open(&db_path).unwrap();
        db.set_setting("playback.rg_mode", "loud").unwrap();
        db.set_setting("playback.rg_preamp_db", "nan").unwrap();
        db.set_setting("ui.theme", "auto").unwrap();
        db.set_setting("ui.reduce_motion", "yes").unwrap();
    }

    let (mode, preamp, prefs, core, join) = start_and_read_settings(&db_path, &covers);
    assert_eq!(mode, ReplayGainMode::Track);
    assert_eq!(preamp, 0.0);
    assert_eq!(prefs, UiPrefs::default());
    core.send(UiCommand::Shutdown);
    join.join().unwrap();
}

#[test]
fn favorites_order_history_and_clear() {
    let tmp = tempfile::tempdir().unwrap();
    let music = tmp.path().join("music");
    std::fs::create_dir_all(&music).unwrap();
    for name in ["a", "b", "c"] {
        write_wav(&music.join(format!("{name}.wav")));
    }

    let db_path = tmp.path().join("library.db");
    let (tx, rx) = mpsc::channel();
    let config = CoreConfig { db_path: db_path.clone(), covers_dir: tmp.path().join("covers") };
    let (core, join) = spawn_with_source(config, Box::new(FakePlayer::default()), Box::new(move |e| {
        let _ = tx.send(e);
    }), Box::new(NullSource))
    .unwrap();

    wait_for(&rx, |e| matches!(e, CoreEvent::FullSnapshot { .. }));
    core.send(UiCommand::Library(LibraryCommand::AddRoot { path: music.to_string_lossy().into_owned() }));
    wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::ScanProgress { done: true, .. })));
    let CoreEvent::Library(LibraryEvent::Tracks { rows, .. }) =
        wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::Tracks { .. })))
    else {
        unreachable!()
    };
    let id = |title: &str| rows.iter().find(|r| r.title == title).unwrap().recording_id;
    let (a, b, c) = (id("a"), id("b"), id("c"));

    // Избранное: каждое изменение присылает полный список; порядок — от новых к старым.
    core.send(UiCommand::Library(LibraryCommand::ListFavorites));
    let CoreEvent::Library(LibraryEvent::Favorites { rows }) =
        wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::Favorites { .. })))
    else {
        unreachable!()
    };
    assert!(rows.is_empty());
    for rec in [a, c, b] {
        core.send(UiCommand::Library(LibraryCommand::SetFavorite { recording_id: rec, favorite: true }));
        std::thread::sleep(Duration::from_millis(3));
    }
    let CoreEvent::Library(LibraryEvent::Favorites { rows }) =
        wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::Favorites { rows }) if rows.len() == 3))
    else {
        unreachable!()
    };
    let titles: Vec<_> = rows.iter().map(|r| r.title.as_str()).collect();
    assert_eq!(titles, ["b", "c", "a"]);
    assert!(rows.iter().all(|r| r.is_favorite));

    core.send(UiCommand::Library(LibraryCommand::SetFavorite { recording_id: c, favorite: false }));
    let CoreEvent::Library(LibraryEvent::Favorites { rows }) =
        wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::Favorites { rows }) if rows.len() == 2))
    else {
        unreachable!()
    };
    assert_eq!(rows.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(), ["b", "a"]);

    // История: записи появляются в обратном порядке; очистка присылает пустой список.
    // Прослушивание от 30 с в тесте не воспроизводим, поэтому пишем в БД напрямую.
    let seed = Db::open(&db_path).unwrap();
    seed.append_history(a, 1_000, 40_000).unwrap();
    seed.append_history(b, 2_000, 31_000).unwrap();
    drop(seed);
    core.send(UiCommand::Library(LibraryCommand::ListHistory { limit: 10 }));
    let CoreEvent::Library(LibraryEvent::History { rows }) =
        wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::History { .. })))
    else {
        unreachable!()
    };
    let played: Vec<_> = rows.iter().map(|h| (h.track.title.as_str(), h.played_at_ms, h.listened_ms)).collect();
    assert_eq!(played, [("b", 2_000, 31_000), ("a", 1_000, 40_000)]);

    core.send(UiCommand::Library(LibraryCommand::ClearHistory));
    let CoreEvent::Library(LibraryEvent::History { rows }) =
        wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::History { .. })))
    else {
        unreachable!()
    };
    assert!(rows.is_empty());
    // Очистка истории не трогает избранное.
    core.send(UiCommand::Library(LibraryCommand::ListFavorites));
    let CoreEvent::Library(LibraryEvent::Favorites { rows }) =
        wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::Favorites { rows }) if rows.len() == 2))
    else {
        unreachable!()
    };
    assert_eq!(rows.len(), 2);

    core.send(UiCommand::Shutdown);
    join.join().unwrap();
}

#[test]
fn artists_list_resent_after_scan_and_artist_detail_opens() {
    let tmp = tempfile::tempdir().unwrap();
    let music = tmp.path().join("music");
    std::fs::create_dir_all(&music).unwrap();
    for name in ["a", "b", "c"] {
        write_wav(&music.join(format!("{name}.wav")));
    }

    let db_path = tmp.path().join("library.db");
    let (tx, rx) = mpsc::channel();
    let config = CoreConfig { db_path, covers_dir: tmp.path().join("covers") };
    let (core, join) = spawn_with_source(config, Box::new(FakePlayer::default()), Box::new(move |e| {
        let _ = tx.send(e);
    }), Box::new(NullSource))
    .unwrap();

    wait_for(&rx, |e| matches!(e, CoreEvent::FullSnapshot { .. }));
    core.send(UiCommand::Library(LibraryCommand::AddRoot { path: music.to_string_lossy().into_owned() }));
    wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::ScanProgress { done: true, .. })));

    // После сканирования ядро само присылает список исполнителей (все три файла одного исполнителя).
    let CoreEvent::Library(LibraryEvent::Artists { rows }) =
        wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::Artists { .. })))
    else {
        unreachable!()
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].track_count, 3);
    let name = rows[0].name.clone();

    core.send(UiCommand::Library(LibraryCommand::ListArtists));
    let CoreEvent::Library(LibraryEvent::Artists { rows: again }) =
        wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::Artists { .. })))
    else {
        unreachable!()
    };
    assert_eq!(again, rows);

    core.send(UiCommand::Library(LibraryCommand::OpenArtist { name: name.clone() }));
    let CoreEvent::Library(LibraryEvent::ArtistDetail { name: got, albums, tracks }) =
        wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::ArtistDetail { .. })))
    else {
        unreachable!()
    };
    assert_eq!(got, name);
    assert_eq!(tracks.len(), 3);
    assert_eq!(albums.iter().map(|a| a.track_count).sum::<u32>(), 3);

    core.send(UiCommand::Shutdown);
    join.join().unwrap();
}

/// Скорость, кроссфейд и устройство вывода сохраняются; скорость зажимается в пределы.
#[test]
fn speed_crossfade_and_device_survive_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("library.db");
    let covers = tmp.path().join("covers");
    let start = || {
        let (tx, rx) = mpsc::channel();
        let config = CoreConfig { db_path: db_path.clone(), covers_dir: covers.clone() };
        let (core, join) = spawn_with_source(config, Box::new(FakePlayer::default()), Box::new(move |e| {
            let _ = tx.send(e);
        }), Box::new(NullSource))
        .unwrap();
        let CoreEvent::FullSnapshot { playback, crossfade_ms, output_device, .. } =
            wait_for(&rx, |e| matches!(e, CoreEvent::FullSnapshot { .. }))
        else {
            unreachable!()
        };
        (playback.speed, crossfade_ms, output_device, core, join, rx)
    };

    let (speed, xfade, device, core, join, rx) = start();
    assert_eq!((speed, xfade, device), (1.0, 0, None));
    core.send(UiCommand::SetSpeed { speed: 9.0 });
    let CoreEvent::PlaybackUpdated(p) = wait_for(&rx, |e| matches!(e, CoreEvent::PlaybackUpdated(_))) else {
        unreachable!()
    };
    assert_eq!(p.speed, 2.0, "скорость зажата");
    core.send(UiCommand::SetSpeed { speed: 1.25 });
    core.send(UiCommand::SetCrossfade { ms: 60_000 });
    core.send(UiCommand::SetOutputDevice { device: Some("Наушники".into()) });
    wait_for(&rx, |e| matches!(e, CoreEvent::OutputDevices { selected: Some(_), .. }));
    core.send(UiCommand::Shutdown);
    join.join().unwrap();

    let (speed, xfade, device, core, join, _rx) = start();
    assert_eq!(speed, 1.25);
    assert_eq!(xfade, phono_core::service::CROSSFADE_MAX_MS, "кроссфейд зажат");
    assert_eq!(device.as_deref(), Some("Наушники"));
    core.send(UiCommand::Shutdown);
    join.join().unwrap();
}

/// Кроссфейд передаётся в предзагрузку; таймер сна «после трека» снимает предзагрузку
/// и останавливает воспроизведение в конце трека вместо перехода к следующему.
#[test]
fn crossfade_preload_and_sleep_after_track() {
    let tmp = tempfile::tempdir().unwrap();
    let music = tmp.path().join("music");
    std::fs::create_dir_all(&music).unwrap();
    write_wav(&music.join("a.wav"));
    write_wav(&music.join("b.wav"));

    let log = Arc::new(Mutex::new(Vec::new()));
    let player = FakePlayer { log: log.clone(), ..Default::default() };
    let (tx, rx) = mpsc::channel();
    let config = CoreConfig { db_path: tmp.path().join("library.db"), covers_dir: tmp.path().join("covers") };
    let (core, join) = spawn_with_source(config, Box::new(player), Box::new(move |e| {
        let _ = tx.send(e);
    }), Box::new(NullSource))
    .unwrap();

    wait_for(&rx, |e| matches!(e, CoreEvent::FullSnapshot { .. }));
    core.send(UiCommand::SetCrossfade { ms: 4000 });
    core.send(UiCommand::Library(LibraryCommand::AddRoot { path: music.to_string_lossy().into_owned() }));
    wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::ScanProgress { done: true, .. })));
    let CoreEvent::Library(LibraryEvent::Tracks { rows, .. }) =
        wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::Tracks { .. })))
    else {
        unreachable!()
    };
    let a = rows.iter().find(|r| r.title == "a").unwrap().recording_id;
    let b = rows.iter().find(|r| r.title == "b").unwrap().recording_id;

    core.send(UiCommand::EnqueueRecording { recording_id: b, candidate_id: None, mode: EnqueueMode::AppendEnd });
    core.send(UiCommand::PlayRecording { recording_id: a, candidate_id: None, enqueue_mode: EnqueueMode::PlayNow });
    let sink = core.player_sink();
    sink(PlayerEvent::Playing { seq: 1, position_ms: 0, duration_ms: Some(500) });
    wait_for(&rx, |e| matches!(e, CoreEvent::PlaybackUpdated(p) if p.status == PlaybackStatus::Playing));
    assert!(log.lock().unwrap().iter().any(|c| c == "xfade 4000"), "{:?}", log.lock().unwrap());

    core.send(UiCommand::SetSleepTimer { timer: Some(SleepTimerRequest::EndOfTrack) });
    wait_for(&rx, |e| matches!(e, CoreEvent::PlaybackUpdated(p) if p.sleep_timer == Some(SleepTimer::EndOfTrack)));
    sink(PlayerEvent::EndOfTrack { seq: 1 });
    let CoreEvent::PlaybackUpdated(p) =
        wait_for(&rx, |e| matches!(e, CoreEvent::PlaybackUpdated(p) if p.status == PlaybackStatus::Stopped))
    else {
        unreachable!()
    };
    assert_eq!(p.active_recording_id, Some(a), "очередь не продвинулась");
    assert_eq!(p.sleep_timer, None, "таймер сработал и выключился");

    // Таймер на минуты виден в снимке как остаток времени.
    core.send(UiCommand::SetSleepTimer { timer: Some(SleepTimerRequest::Minutes(30)) });
    let CoreEvent::PlaybackUpdated(p) = wait_for(&rx, |e| matches!(e, CoreEvent::PlaybackUpdated(p) if p.sleep_timer.is_some()))
    else {
        unreachable!()
    };
    let Some(SleepTimer::At { remaining_ms }) = p.sleep_timer else { panic!("{:?}", p.sleep_timer) };
    assert!((29 * 60_000..=30 * 60_000).contains(&remaining_ms), "{remaining_ms}");

    core.send(UiCommand::Shutdown);
    join.join().unwrap();
    let log = log.lock().unwrap().clone();
    assert!(!log.iter().any(|c| c == "open b.wav"), "{log:?}");
    let sleep_set = log.iter().rposition(|c| c == "clear").expect("предзагрузка снята");
    assert!(sleep_set > log.iter().position(|c| c == "preload b.wav").unwrap(), "{log:?}");
}

// ---------------------------------------------------------------- 1.4: фонотека

fn start_library(tmp: &Path) -> (CoreHandle, JoinHandle<()>, mpsc::Receiver<CoreEvent>, std::path::PathBuf) {
    let music = tmp.join("music");
    std::fs::create_dir_all(&music).unwrap();
    write_wav(&music.join("a.wav"));
    let (tx, rx) = mpsc::channel();
    let config = CoreConfig { db_path: tmp.join("library.db"), covers_dir: tmp.join("covers") };
    let (core, join) = spawn_with_source(config, Box::new(FakePlayer::default()), Box::new(move |e| {
        let _ = tx.send(e);
    }), Box::new(NullSource))
    .unwrap();
    wait_for(&rx, |e| matches!(e, CoreEvent::FullSnapshot { .. }));
    core.send(UiCommand::Library(LibraryCommand::AddRoot { path: music.to_string_lossy().into_owned() }));
    wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::ScanProgress { done: true, .. })));
    (core, join, rx, music)
}

#[test]
fn watched_folder_picks_up_new_files() {
    let tmp = tempfile::tempdir().unwrap();
    let (core, join, rx, music) = start_library(tmp.path());
    write_wav(&music.join("b.wav"));
    // Без Rescan: наблюдатель замечает файл и после паузы пересканирует папку.
    wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::Tracks { total: 2, .. })));
    core.send(UiCommand::Shutdown);
    join.join().unwrap();
}

#[test]
fn edit_tags_writes_file_and_updates_library() {
    let tmp = tempfile::tempdir().unwrap();
    let (core, join, rx, _music) = start_library(tmp.path());
    let CoreEvent::Library(LibraryEvent::Tracks { rows, .. }) =
        wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::Tracks { total: 1, .. })))
    else {
        unreachable!()
    };
    let id = rows[0].recording_id;
    let edit = TagEdit { title: Some("Новое".into()), artist: Some("Кто-то".into()), year: Some("2001".into()), ..TagEdit::default() };
    core.send(UiCommand::Library(LibraryCommand::EditTags { recording_ids: vec![id], edit }));
    let CoreEvent::Library(LibraryEvent::TagsWritten { written, errors }) =
        wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::TagsWritten { .. })))
    else {
        unreachable!()
    };
    assert_eq!((written, errors), (1, Vec::<String>::new()));
    wait_for(&rx, |e| {
        matches!(e, CoreEvent::Library(LibraryEvent::Tracks { rows, .. }) if rows.iter().any(|r| r.title == "Новое" && r.artist == "Кто-то"))
    });
    core.send(UiCommand::Library(LibraryCommand::GetTags { recording_ids: vec![id] }));
    let CoreEvent::Library(LibraryEvent::TagInfo { fields, editable, .. }) =
        wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::TagInfo { .. })))
    else {
        unreachable!()
    };
    assert_eq!(editable, 1);
    assert_eq!((fields.title.as_str(), fields.year.as_str()), ("Новое", "2001"));
    core.send(UiCommand::Shutdown);
    join.join().unwrap();
}

#[test]
fn backup_roundtrip_restores_favorites_and_playlists() {
    let tmp = tempfile::tempdir().unwrap();
    let (core, join, rx, _music) = start_library(tmp.path());
    let CoreEvent::Library(LibraryEvent::Tracks { rows, .. }) =
        wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::Tracks { total: 1, .. })))
    else {
        unreachable!()
    };
    let id = rows[0].recording_id;
    core.send(UiCommand::Library(LibraryCommand::SetFavorite { recording_id: id, favorite: true }));
    core.send(UiCommand::Library(LibraryCommand::SetRating { recording_id: id, rating: 3 }));
    let file = tmp.path().join("backup.json");
    core.send(UiCommand::Library(LibraryCommand::ExportBackup { path: file.to_string_lossy().into_owned() }));
    wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::BackupDone { .. })));
    core.send(UiCommand::Library(LibraryCommand::SetFavorite { recording_id: id, favorite: false }));
    core.send(UiCommand::Library(LibraryCommand::SetRating { recording_id: id, rating: 0 }));
    core.send(UiCommand::Library(LibraryCommand::ImportBackup { path: file.to_string_lossy().into_owned() }));
    // Списки приходят раньше сообщения об итоге.
    wait_for(&rx, |e| {
        matches!(e, CoreEvent::Library(LibraryEvent::Favorites { rows }) if rows.len() == 1 && rows[0].rating == 3)
    });
    let CoreEvent::Library(LibraryEvent::BackupDone { message }) =
        wait_for(&rx, |e| matches!(e, CoreEvent::Library(LibraryEvent::BackupDone { .. })))
    else {
        unreachable!()
    };
    assert!(message.starts_with("Восстановлено"), "{message}");
    core.send(UiCommand::Shutdown);
    join.join().unwrap();
}
