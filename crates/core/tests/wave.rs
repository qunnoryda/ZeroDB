//! «Моя волна» и радио через ядро: старт, сигналы, настройки, «Не нравится», конец, перезапуск, неудачи. Сети нет:
//! каталоги Deezer и YouTube Music, их источники, загрузчик и плеер подставные.

mod common;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use common::*;
use core_model::*;
use metadata::{DzArtist, DzRanked, DzSound, DzTrack, YtTrack};
use phono_core::{
    BuildOutcome, CoreConfig, CoreHandle, CredentialStore, DownloadDeps, MemoryCredentials, MixCatalog, PlayerEvent,
    PlayerPort, SourceBuilder, SourcesConfig, SourcesOptions, spawn_with_sources,
};
use sources::{DownloadSpec, ProviderKind, RemoteTrack, Source, SourceError};
use storage::Db;
use transfer::{DownloadRequest, FetchError, Fetcher, OpenedStream};

/// Источник Deezer: ссылка есть у всех треков, пока он включён.
struct DeezerStub(Arc<AtomicBool>);

impl Source for DeezerStub {
    fn kind(&self) -> ProviderKind {
        ProviderKind::External
    }
    fn search(&self, _: &str, _: usize) -> sources::Result<Vec<RemoteTrack>> {
        Ok(Vec::new())
    }
    fn resolve_stream(&self, t: &RemoteTrack) -> sources::Result<DownloadSpec> {
        if self.0.load(Ordering::SeqCst) {
            return Err(SourceError::Unavailable { provider: ProviderKind::External, reason: "тест".into() });
        }
        Ok(DownloadSpec {
            url: format!("fake://{}", t.remote_id),
            headers: Vec::new(),
            ext: "wav".into(),
            expected_size: None,
            supports_range: false,
            layout: Default::default(),
        })
    }
    fn resolve_download(&self, t: &RemoteTrack) -> sources::Result<DownloadSpec> {
        self.resolve_stream(t)
    }
}

struct Builder {
    playable: bool,
    broken: Arc<AtomicBool>,
}

impl SourceBuilder for Builder {
    fn build(&self, _: &SourcesConfig, _: &dyn CredentialStore) -> Vec<BuildOutcome> {
        let one = |service: &str| {
            let id = ProviderId::ExternalAdapter { adapter_id: format!("zerodb-ytdlp/{service}") };
            (id, Ok(Arc::new(DeezerStub(self.broken.clone())) as Arc<dyn Source>))
        };
        if self.playable { vec![one("deezer"), one("ytmusic")] } else { Vec::new() }
    }
}

struct Wav(Vec<u8>);

impl Fetcher for Wav {
    fn open(&self, _: &DownloadRequest) -> Result<OpenedStream, FetchError> {
        Ok(OpenedStream {
            total_len: Some(self.0.len() as u64),
            accepts_range: false,
            start_offset: 0,
            reader: Box::new(std::io::Cursor::new(self.0.clone())),
        })
    }
}

/// Плеер: файлы из `broken` не открываются.
#[derive(Clone, Default)]
struct Player {
    seq: Arc<AtomicU64>,
    broken: Arc<Mutex<HashSet<PathBuf>>>,
    preloaded: Arc<Mutex<Vec<(u64, PathBuf)>>>,
    pauses: Arc<AtomicU64>,
}

impl PlayerPort for Player {
    fn open(&mut self, path: &Path) -> anyhow::Result<u64> {
        let broken = self.broken.lock().unwrap();
        // Пустой путь — «не открывается ничего».
        if broken.contains(path) || broken.contains(Path::new("")) {
            anyhow::bail!("испорчен");
        }
        Ok(self.seq.fetch_add(1, Ordering::SeqCst) + 1)
    }
    fn preload(&mut self, path: &Path, _: f32, _: u32) -> anyhow::Result<u64> {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        self.preloaded.lock().unwrap().push((seq, path.to_owned()));
        Ok(seq)
    }
    fn play(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn pause(&mut self) -> anyhow::Result<()> {
        self.pauses.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn stop(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn seek(&mut self, _: u64) -> anyhow::Result<()> {
        Ok(())
    }
    fn set_volume(&mut self, _: f32) {}
    fn set_muted(&mut self, _: bool) {}
}

/// Каталог: у исполнителя тридцать новых песен разных людей; чётные номера — громкие, нечётные — тихие.
#[derive(Default)]
struct Catalog {
    down: AtomicBool,
    /// Пока поднято, поиск не отвечает.
    hold: AtomicBool,
    searches: AtomicUsize,
    sounds: AtomicUsize,
    charts: AtomicUsize,
    /// YouTube Music отвечает, у исполнителей Deezer есть популярные треки.
    music: AtomicBool,
    tops: AtomicBool,
    /// Песни, которые искали в YouTube Music; номер видео — место в списке.
    songs: Mutex<Vec<String>>,
    /// Песни, радио которых спросили.
    radios: Mutex<Vec<String>>,
}

fn dz(id: u64, title: String, artist: String) -> DzTrack {
    DzTrack {
        id,
        title,
        artist,
        album_title: None,
        duration_s: 200,
        isrc: None,
        cover_small: None,
        cover_medium: None,
        cover_big: None,
        cover_xl: None,
    }
}

fn yt(n: usize, title: String, artist: String) -> YtTrack {
    YtTrack { video_id: format!("{n:011}"), title, artist, album: None, duration_s: 200, cover: None }
}

impl Catalog {
    fn list(&self, from: u64, n: u64) -> Result<Vec<DzRanked>, String> {
        let one = |i| {
            let kind = if i % 2 == 0 { "Громкая" } else { "Тихая" };
            DzRanked { track: dz(i, format!("{kind} {i}"), format!("Новый {i}")), rank: 100_000 }
        };
        Ok((from..from + n).map(one).collect())
    }
}

impl MixCatalog for Catalog {
    fn search_artist(&self, name: &str) -> Result<Vec<DzArtist>, String> {
        let n = self.searches.fetch_add(1, Ordering::SeqCst) as u64 + 1;
        while self.hold.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        if self.down.load(Ordering::SeqCst) {
            return Err("нет сети".into());
        }
        Ok(vec![DzArtist { id: n, name: name.into(), picture_big: None, picture_xl: None, nb_fan: None, nb_album: None }])
    }
    fn artist_top(&self, id: u64, n: u32) -> Result<Vec<DzTrack>, String> {
        if !self.tops.load(Ordering::SeqCst) {
            return Ok(Vec::new());
        }
        Ok((0..u64::from(n)).map(|i| dz(id * 100 + i, format!("Хит {id}-{i}"), format!("Звезда {id}-{i}"))).collect())
    }
    fn find_song(&self, query: &str) -> Result<Vec<YtTrack>, String> {
        let mut songs = self.songs.lock().unwrap();
        songs.push(query.to_owned());
        if !self.music.load(Ordering::SeqCst) {
            return Err("YouTube Music не ответил".into());
        }
        Ok(vec![yt(songs.len() - 1, query.to_owned(), query.to_owned())])
    }
    fn song_radio(&self, id: &str) -> Result<Vec<YtTrack>, String> {
        let n: usize = id.parse().unwrap();
        self.radios.lock().unwrap().push(self.songs.lock().unwrap()[n].clone());
        let mut list: Vec<YtTrack> = (1..45).map(|i| yt((n + 1) * 1000 + i, format!("Похожая {n}-{i}"), format!("Сосед {n}-{i}"))).collect();
        list.insert(0, yt((n + 1) * 1000 + 90, format!("Похожая {n} (Karaoke)"), "Караоке".into()));
        Ok(list)
    }
    fn artist_related(&self, _: u64, _: u32) -> Result<Vec<DzArtist>, String> {
        Ok(Vec::new())
    }
    fn artist_radio(&self, id: u64, _: u32) -> Result<Vec<DzRanked>, String> {
        let mut list = self.list(id * 1000, 30)?;
        // Песня из фонотеки слушателя: она ему знакома.
        list.push(DzRanked { track: dz(1, "Песня 1".into(), "Группа 0".into()), rank: 1_000_000 });
        Ok(list)
    }
    fn artist_top_ranked(&self, id: u64, _: u32) -> Result<Vec<DzRanked>, String> {
        self.list(id * 1000, 10)
    }
    fn chart(&self, _: u32) -> Result<Vec<DzRanked>, String> {
        self.charts.fetch_add(1, Ordering::SeqCst);
        self.list(900_000, 50)
    }
    fn find_track(&self, title: &str, artist: &str) -> Result<Vec<DzTrack>, String> {
        Ok(vec![dz(77, title.to_owned(), artist.to_owned())])
    }
    fn track_sound(&self, id: u64) -> Result<Option<DzSound>, String> {
        self.sounds.fetch_add(1, Ordering::SeqCst);
        let gain = if id.is_multiple_of(2) { -6.0 } else { -14.0 };
        Ok(Some(DzSound { gain, bpm: 0.0 }))
    }
}

/// Что видно снаружи.
#[derive(Clone, Debug)]
struct View {
    queue: Vec<QueueRow>,
    play: PlaybackSnapshot,
    wave: WaveState,
}

impl View {
    fn at(&self) -> usize {
        self.queue.iter().position(|r| Some(r.entry_id) == self.play.active_entry_id).expect("активного трека нет")
    }
    fn ahead(&self) -> Vec<String> {
        self.queue[self.at() + 1..].iter().map(|r| r.title.clone()).collect()
    }
    fn title(&self) -> &str {
        &self.queue[self.at()].title
    }
}

struct App {
    dir: PathBuf,
    core: CoreHandle,
    join: Option<JoinHandle<()>>,
    rx: Receiver<CoreEvent>,
    player: Player,
    broken: Arc<AtomicBool>,
}

impl App {
    fn start(dir: &Path, catalog: &Arc<Catalog>, playable: bool) -> Self {
        let (tx, rx) = mpsc::channel();
        let (player, broken) = (Player::default(), Arc::new(AtomicBool::new(false)));
        write_wav(&dir.join("sample.wav"), None);
        let (core, join) = spawn_with_sources(
            CoreConfig { db_path: dir.join("lib.db"), covers_dir: dir.join("covers") },
            Box::new(player.clone()),
            Box::new(move |e| {
                let _ = tx.send(e);
            }),
            Box::new(FakeSource {
                calls: Default::default(),
                serve: Default::default(),
                lyrics: Arc::new(Mutex::new(LyricsMode::Missing)),
                cover: Vec::new(),
                lyrics_delay: Default::default(),
            }),
            DownloadDeps { fetcher: Arc::new(Wav(std::fs::read(dir.join("sample.wav")).unwrap())), ..DownloadDeps::system() },
            SourcesOptions {
                credentials: Arc::new(MemoryCredentials::default()),
                builder: Arc::new(Builder { playable, broken: broken.clone() }),
                search_timeout: Duration::from_secs(1),
                sync_api: None,
                mix_catalog: Some(catalog.clone()),
            },
        )
        .unwrap();
        // Снимок при запуске и состояние волны, которое идёт за ним.
        wait_for(&rx, |e| matches!(e, CoreEvent::Wave(_)));
        Self { dir: dir.to_owned(), core, join: Some(join), rx, player, broken }
    }

    fn wave(&self, cmd: WaveCommand) {
        self.core.send(UiCommand::Wave(cmd));
    }

    fn set(&self, s: WaveSettings) {
        self.wave(WaveCommand::SetSettings(s));
    }

    fn view(&self) -> View {
        self.view_and_events().0
    }

    /// Состояние сейчас и события, которые пришли до него.
    fn view_and_events(&self) -> (View, Vec<CoreEvent>) {
        let mut events = sync(&self.core, &self.rx);
        let Some(CoreEvent::FullSnapshot { queue, playback, .. }) = events.pop() else { unreachable!() };
        let CoreEvent::Wave(wave) = wait_for(&self.rx, |e| matches!(e, CoreEvent::Wave(_))) else { unreachable!() };
        (View { queue, play: playback, wave }, events)
    }

    fn until(&self, what: &str, pred: impl Fn(&View) -> bool) -> View {
        let start = Instant::now();
        loop {
            let v = self.view();
            if pred(&v) {
                return v;
            }
            assert!(start.elapsed() < Duration::from_secs(15), "не дождались: {what}\n{:?}\n{v:?}", v.ahead());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Волна включена и первый трек открыт.
    fn go(&self) -> View {
        self.wave(WaveCommand::Start);
        self.until("старт", |v| v.wave.active && !v.wave.loading && v.play.active_entry_id.is_some() && v.ahead().len() >= 5)
    }

    fn event(&self, e: PlayerEvent) {
        (self.core.player_sink())(e);
    }

    /// `seq` открытого трека; предзагрузка берёт следующие номера, поэтому считаем до неё.
    fn playing(&self, position_ms: u64) {
        // Лишние события чужого `seq` ядро отбрасывает.
        for seq in 1..=self.player.seq.load(Ordering::SeqCst) {
            self.event(PlayerEvent::Playing { seq, position_ms, duration_ms: Some(200_000) });
        }
    }

    fn finish_track(&self) {
        let before = self.view().play.active_entry_id;
        for seq in 1..=self.player.seq.load(Ordering::SeqCst) {
            self.event(PlayerEvent::EndOfTrack { seq });
            if self.view().play.active_entry_id != before {
                break;
            }
        }
    }

    fn stop(mut self) {
        self.core.send(UiCommand::Shutdown);
        self.join.take().unwrap().join().unwrap();
    }

    /// Память о реакциях, по строке на каждую.
    fn reactions(&self) -> String {
        let rows = Db::open(&self.dir.join("lib.db")).unwrap().settings_with_prefix("wave.r.").unwrap();
        rows.into_iter().map(|r| r.1).collect::<Vec<_>>().join("\n")
    }

    fn setting(&self, key: &str) -> Option<String> {
        Db::open(&self.dir.join("lib.db")).unwrap().get_setting(key).unwrap()
    }
}

/// Фонотека: `n` песен по две на исполнителя; первые `heard` слушали неделю назад.
fn library(n: usize, heard: usize, online: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Db::open(&dir.path().join("lib.db")).unwrap();
    let tracks: Vec<ScannedTrack> = (0..n)
        .map(|i| {
            let path = dir.path().join(format!("{i}.mp3"));
            std::fs::write(&path, b"x").unwrap();
            ScannedTrack {
                path: path.to_string_lossy().into_owned(),
                title: format!("Песня {i}"),
                artist: format!("Группа {}", i / 2),
                duration_ms: Some(200_000),
                ..Default::default()
            }
        })
        .collect();
    // Папки «/m» на диске нет: при запуске ядро считает её отключённой и файлы не перечитывает.
    db.add_root("/m").unwrap();
    db.upsert_local_tracks("/m", &tracks).unwrap();
    for t in db.list_tracks(0, 1000).unwrap().iter().filter(|t| number(&t.title) < heard) {
        db.append_history_full(t.recording_id, None, now_ms() - 7 * 86_400_000, 200_000, true).unwrap();
    }
    db.set_setting("metadata.online", if online { "1" } else { "0" }).unwrap();
    db.set_setting("playback.repeat", RepeatMode::All.as_setting()).unwrap();
    dir
}

fn number(title: &str) -> usize {
    title.rsplit(' ').next().unwrap().parse().unwrap()
}

fn mood(m: WaveMood) -> WaveSettings {
    WaveSettings { mood: Some(m), ..Default::default() }
}

fn familiar(f: WaveFamiliarity) -> WaveSettings {
    WaveSettings { familiarity: Some(f), ..Default::default() }
}

/// Сообщения о треках (о папке `/m`, которой нет на диске, ядро тоже сообщает).
fn track_errors(events: &[CoreEvent]) -> usize {
    events.iter().filter(|e| matches!(e, CoreEvent::Error { message, .. } if message.contains("воспроизвести"))).count()
}

fn wave_states(events: &[CoreEvent]) -> Vec<WaveState> {
    events.iter().filter_map(|e| if let CoreEvent::Wave(w) = e { Some(w.clone()) } else { None }).collect()
}

#[test]
fn offline_wave_plays_the_library_and_reports_its_state() {
    let dir = library(30, 4, false);
    let catalog = Arc::new(Catalog::default());
    let app = App::start(dir.path(), &catalog, true);
    assert_eq!(app.view().wave, WaveState::default());
    app.core.send(UiCommand::SetShuffle { enabled: true });
    app.wave(WaveCommand::Start);
    let (v, events) = app.view_and_events();
    let states = wave_states(&events);
    assert!(states[0].loading && !states[0].active, "сначала — «подбирается»: {states:?}");
    assert!(states.last().unwrap().active && !states.last().unwrap().loading);
    assert!(states.windows(2).all(|w| w[0] != w[1]), "одинаковых подряд нет: {states:?}");
    assert_eq!((v.queue.len(), v.at()), (6, 0));
    assert!(v.wave.can_dislike && v.wave.error.is_none());
    assert_eq!((v.play.repeat_mode, v.play.shuffle), (RepeatMode::Off, false));
    let artists: HashSet<&str> = v.queue[..4].iter().map(|r| r.artist.as_str()).collect();
    assert_eq!(artists.len(), 4, "исполнители разные");
    assert_eq!(catalog.searches.load(Ordering::SeqCst) + catalog.sounds.load(Ordering::SeqCst), 0);

    // Свёрнутое окно тоже узнаёт о волне.
    app.core.send(UiCommand::SetWindowState { minimized: true, visible: true });
    app.set(mood(WaveMood::Calm));
    wait_for(&app.rx, |e| matches!(e, CoreEvent::Wave(w) if w.settings == mood(WaveMood::Calm)));
    app.stop();
}

#[test]
fn small_library_goes_round_and_round() {
    let dir = library(4, 0, false);
    let app = App::start(dir.path(), &Arc::default(), true);
    app.wave(WaveCommand::Start);
    let v = app.until("старт", |v| v.wave.active);
    assert_eq!(v.queue.len(), 4);
    for _ in 0..12 {
        let before = app.view();
        app.core.send(UiCommand::NextTrack);
        let now = app.view();
        assert_ne!(now.play.active_entry_id, before.play.active_entry_id, "музыка не кончается");
        assert_ne!(now.play.status, PlaybackStatus::Stopped);
        assert_ne!(now.title(), before.title());
    }
    app.stop();
}

#[test]
fn nothing_to_play_is_explained() {
    let dir = library(0, 0, false);
    let app = App::start(dir.path(), &Arc::default(), true);
    for f in [None, Some(WaveFamiliarity::Favorite), Some(WaveFamiliarity::Discover)] {
        app.set(WaveSettings { familiarity: f, ..Default::default() });
        app.wave(WaveCommand::Start);
        let w = app.view().wave;
        assert!(!w.active && !w.loading && w.error.is_some_and(|e| !e.is_empty()), "{f:?}");
    }
    // Новые пожелания — ошибка больше не относится к делу.
    app.set(WaveSettings::default());
    assert_eq!(app.view().wave.error, None);
    app.stop();
}

#[test]
fn empty_collection_starts_from_the_chart() {
    let dir = library(0, 0, true);
    let catalog = Arc::new(Catalog::default());
    let app = App::start(dir.path(), &catalog, true);
    let v = app.go();
    assert_eq!(catalog.charts.load(Ordering::SeqCst), 1);
    assert!(v.queue.iter().all(|r| r.artist.starts_with("Новый") && r.recording_id.0 > 0));
    app.stop();
}

#[test]
fn network_wave_blends_known_and_new() {
    let dir = library(30, 10, true);
    let catalog = Arc::new(Catalog::default());
    let app = App::start(dir.path(), &catalog, true);
    let v = app.go();
    let kinds: Vec<bool> = v.queue.iter().map(|r| r.title.starts_with("Песня")).collect();
    assert_eq!(kinds[..6], [false, false, true, false, false, true]);
    // Звучание узнаётся уже во время игры: музыка его не ждала.
    wait_until(|| catalog.sounds.load(Ordering::SeqCst) > 10);
    app.stop();
}

#[test]
fn discover_has_nothing_from_the_collection() {
    let dir = library(30, 10, true);
    let app = App::start(dir.path(), &Arc::default(), true);
    app.set(familiar(WaveFamiliarity::Discover));
    let mut v = app.go();
    for _ in 0..6 {
        app.core.send(UiCommand::NextTrack);
        let before = v.play.active_entry_id;
        v = app.until("следующий", |v| v.play.active_entry_id != before && v.ahead().len() >= 5);
    }
    assert!(v.queue.iter().all(|r| r.artist.starts_with("Новый")));
    app.stop();
}

#[test]
fn wish_is_heard_from_the_first_track_and_changes_on_the_fly() {
    let dir = library(6, 6, true);
    let app = App::start(dir.path(), &Arc::default(), true);
    app.set(mood(WaveMood::Energetic));
    let v = app.go();
    assert!(v.queue.iter().all(|r| r.title.starts_with("Громкая")), "{:?}", v.ahead());
    app.playing(10_000);
    // Текущий доигрывает, все следующие — другие.
    app.set(mood(WaveMood::Calm));
    let calm = app.until("спокойное", |v| v.ahead().len() == 5 && v.ahead().iter().all(|t| !t.starts_with("Громкая")));
    assert_eq!(calm.play.active_entry_id, v.play.active_entry_id);
    assert_eq!(app.setting("wave.settings").as_deref(), Some(",,calm"));
    app.stop();
}

#[test]
fn signals_change_what_comes_after_the_next_track() {
    let dir = library(6, 6, true);
    let catalog = Arc::new(Catalog::default());
    let app = App::start(dir.path(), &catalog, true);
    let v = app.go();
    app.playing(1_000);
    wait_until(|| catalog.sounds.load(Ordering::SeqCst) >= 30);
    let next = v.ahead()[0].clone();
    // Добавленный руками трек остаётся на своём месте.
    let db = Db::open(&dir.path().join("lib.db")).unwrap();
    let own = db.list_tracks(0, 10).unwrap()[0].recording_id;
    app.core.send(UiCommand::EnqueueRecordings { recording_ids: vec![own], mode: EnqueueMode::AppendEnd });
    let mine = app.view().queue.last().unwrap().entry_id;
    app.core.send(UiCommand::NextTrack);
    let mut v = app.until("следующий", |v| v.title() == next && v.ahead().len() >= 6);
    assert!(v.queue.iter().any(|r| r.entry_id == mine));
    // Тихое пропускаем, громкое дослушиваем — впереди остаётся громкое.
    for _ in 0..12 {
        let (loud, before) = (v.title().starts_with("Громкая"), v.play.active_entry_id);
        app.playing(if loud { 190_000 } else { 1_000 });
        app.core.send(UiCommand::NextTrack);
        v = app.until("следующий", |v| v.play.active_entry_id != before && v.ahead().len() >= 5);
    }
    let v = app.until("громкое впереди", |v| v.ahead().iter().filter(|t| t.starts_with("Тихая")).count() <= 1);
    assert!(v.queue.iter().any(|r| r.entry_id == mine));
    app.stop();
}

#[test]
fn like_through_favorites_is_noticed() {
    let dir = library(30, 4, false);
    let app = App::start(dir.path(), &Arc::default(), true);
    let v = app.go();
    let id = v.play.active_recording_id.unwrap();
    app.core.send(UiCommand::Library(LibraryCommand::SetFavorite { recording_id: id, favorite: true }));
    let liked = app.view();
    assert_eq!(liked.play.active_entry_id, v.play.active_entry_id);
    assert_eq!(liked.ahead()[0], v.ahead()[0], "следующий остаётся");
    assert_ne!(liked.queue[2..].iter().map(|r| r.entry_id).collect::<Vec<_>>(), v.queue[2..].iter().map(|r| r.entry_id).collect::<Vec<_>>());
    app.stop();
}

#[test]
fn dislike_moves_on_and_is_remembered() {
    let dir = library(8, 0, false);
    let app = App::start(dir.path(), &Arc::default(), true);
    app.wave(WaveCommand::Dislike);
    assert_eq!(app.view().wave.dislikes, 0, "волны нет — нечего отвергать");
    let v = app.go();
    let (bad, next) = (v.title().to_owned(), v.ahead()[0].clone());
    app.wave(WaveCommand::Dislike);
    let v = app.view();
    assert_eq!((v.title(), v.wave.dislikes), (next.as_str(), 1));
    assert_eq!(app.player.pauses.load(Ordering::SeqCst), 0, "готовый следующий трек играет сразу");
    app.stop();

    let app = App::start(dir.path(), &Arc::default(), true);
    assert_eq!(app.view().wave.dislikes, 1);
    let v = app.go();
    let mut heard = vec![v.title().to_owned()];
    for _ in 0..15 {
        app.core.send(UiCommand::NextTrack);
        heard.push(app.view().title().to_owned());
    }
    assert!(!heard.contains(&bad), "{bad} снова в {heard:?}");
    app.wave(WaveCommand::ForgetDislikes);
    assert_eq!(app.view().wave.dislikes, 0);
    assert!(app.setting("wave.forgiven").is_some());
    app.stop();
}

#[test]
fn disliked_track_that_is_still_loading_is_passed_over() {
    let dir = library(0, 0, true);
    let app = App::start(dir.path(), &Arc::default(), true);
    app.go();
    app.core.send(UiCommand::NextTrack);
    let v = app.view();
    let current = v.play.pending_entry_id.or(v.play.active_entry_id);
    let i = v.queue.iter().position(|r| Some(r.entry_id) == current).unwrap();
    app.wave(WaveCommand::Dislike);
    app.view();
    assert!(app.player.pauses.load(Ordering::SeqCst) > 0, "пока готовится следующий, отвергнутый молчит");
    let next = v.queue[i + 1].entry_id;
    app.until("следующий за отвергнутым", |v| v.play.active_entry_id == Some(next));
    app.stop();
}

#[test]
fn wave_ends_when_the_queue_is_replaced() {
    let dir = library(30, 4, false);
    let app = App::start(dir.path(), &Arc::default(), true);
    let row = |v: &View| v.queue[0].recording_id;
    for keep_active in [false, true] {
        app.go();
        app.core.send(UiCommand::ClearQueue { keep_active });
        let v = app.view();
        assert!(!v.wave.active && !v.wave.can_dislike);
        assert_eq!(app.setting("wave.queue").as_deref(), Some(""));
    }
    // Радио заканчивает волну, волна — радио.
    let id = row(&app.go());
    app.core.send(UiCommand::StartRadio { seed: RadioSeed::Track { recording_id: id } });
    let v = app.view();
    assert!(!v.wave.active && v.queue[0].recording_id == id);
    let v = app.go();
    let mut len = v.queue.len();
    for _ in 0..4 {
        app.core.send(UiCommand::NextTrack);
        let v = app.view();
        assert!(v.wave.active && v.ahead().len() == 5);
        len += 1;
        assert_eq!(v.queue.len(), len, "радио очередь не пополняет");
    }
    // Все треки волны убрали руками, свой остался.
    app.core.send(UiCommand::EnqueueRecordings { recording_ids: vec![id], mode: EnqueueMode::AppendEnd });
    let v = app.view();
    let (mine, ours) = v.queue.split_last().unwrap();
    for r in ours {
        app.core.send(UiCommand::RemoveQueueEntry { entry_id: r.entry_id });
    }
    let v = app.view();
    assert!(!v.wave.active);
    assert_eq!(v.queue.iter().map(|r| r.entry_id).collect::<Vec<_>>(), [mine.entry_id]);
    app.stop();
}

#[test]
fn late_answers_do_not_bring_the_wave_back() {
    let dir = library(6, 6, true);
    let catalog = Arc::new(Catalog::default());
    catalog.hold.store(true, Ordering::SeqCst);
    let app = App::start(dir.path(), &catalog, true);
    let own = app.dir.join("lib.db");
    let own = recording_titled(&own, "Песня 3");
    app.wave(WaveCommand::Start);
    assert!(app.view().wave.loading);
    app.core.send(UiCommand::PlayRecording { recording_id: own, candidate_id: None, enqueue_mode: EnqueueMode::PlayNow });
    let v = app.view();
    assert!(!v.wave.loading && !v.wave.active);
    catalog.hold.store(false, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(150));
    let v = app.view();
    assert!(!v.wave.active);
    assert_eq!((v.queue.len(), v.title()), (1, "Песня 3"));
    // Два старта подряд — одна волна.
    app.wave(WaveCommand::Start);
    let v = app.go();
    assert_eq!(v.queue.len(), 6);
    app.stop();
}

#[test]
fn wave_survives_a_restart() {
    let dir = library(40, 4, false);
    let app = App::start(dir.path(), &Arc::default(), true);
    app.set(familiar(WaveFamiliarity::Popular));
    let v = app.go();
    app.stop();
    let app = App::start(dir.path(), &Arc::default(), true);
    let back = app.view();
    assert!(back.wave.active && !back.wave.can_dislike, "ещё не играет");
    assert_eq!(back.wave.settings, familiar(WaveFamiliarity::Popular));
    assert_eq!(back.queue.iter().map(|r| r.entry_id).collect::<Vec<_>>(), v.queue.iter().map(|r| r.entry_id).collect::<Vec<_>>());
    app.core.send(UiCommand::Resume);
    app.core.send(UiCommand::NextTrack);
    let v = app.view();
    assert!(v.wave.active && v.wave.can_dislike);
    assert_eq!((v.at(), v.ahead().len()), (1, 5), "поток идёт дальше");
    let titles: HashSet<&str> = v.queue.iter().map(|r| r.title.as_str()).collect();
    assert_eq!(titles.len(), v.queue.len(), "без повторов");
    app.core.send(UiCommand::ClearQueue { keep_active: true });
    app.view();
    app.stop();
    let app = App::start(dir.path(), &Arc::default(), true);
    assert!(!app.view().wave.active, "законченная волна не возвращается");
    app.stop();
}

#[test]
fn settings_without_a_wave_are_only_saved() {
    let dir = library(10, 0, false);
    let app = App::start(dir.path(), &Arc::default(), true);
    app.set(mood(WaveMood::Sad));
    app.set(mood(WaveMood::Sad));
    let (v, events) = app.view_and_events();
    // Первое событие — со снимком при запуске, второе — новые настройки; повтор ничего не меняет.
    assert_eq!(wave_states(&events).iter().filter(|w| w.settings == mood(WaveMood::Sad)).count(), 1);
    assert!(!v.wave.active && !v.wave.loading && v.queue.is_empty());
    app.stop();
}

#[test]
fn tracks_that_do_not_play_are_skipped_but_not_forever() {
    let dir = library(30, 0, false);
    let app = App::start(dir.path(), &Arc::default(), true);
    let v = app.go();
    let path = |title: &str| dir.path().join(format!("{}.mp3", number(title)));
    let ahead = v.ahead();
    app.player.broken.lock().unwrap().extend([path(&ahead[0]), path(&ahead[1])]);
    app.core.send(UiCommand::NextTrack);
    let (v, events) = app.view_and_events();
    assert_eq!(v.title(), ahead[2]);
    assert!(v.wave.active && v.play.status != PlaybackStatus::Error);
    assert_eq!(track_errors(&events), 0, "о пропущенных на экран не сообщаем");
    app.playing(1_000);

    app.player.broken.lock().unwrap().insert(PathBuf::new());
    let at = v.at();
    app.core.send(UiCommand::NextTrack);
    let (v, events) = app.view_and_events();
    assert_eq!((v.at(), v.play.status), (at + 3, PlaybackStatus::Error), "три неудачи подряд — стоп");
    assert_eq!(track_errors(&events), 1);
    // Починилось — волна продолжается.
    app.player.broken.lock().unwrap().clear();
    app.core.send(UiCommand::NextTrack);
    let v = app.view();
    assert!(v.at() == at + 4 && v.play.status != PlaybackStatus::Error && v.ahead().len() == 5);
    app.stop();
}

#[test]
fn network_tracks_that_do_not_load_stop_the_wave_after_three() {
    let dir = library(0, 0, true);
    let app = App::start(dir.path(), &Arc::default(), true);
    app.broken.store(true, Ordering::SeqCst);
    app.wave(WaveCommand::Start);
    let v = app.until("отказ", |v| v.play.status == PlaybackStatus::Error);
    assert!(v.wave.active);
    assert_eq!(v.at(), 2, "третий подряд");
    app.stop();
}

#[test]
fn dead_network_leaves_the_library() {
    let dir = library(20, 4, true);
    let catalog = Arc::new(Catalog::default());
    catalog.down.store(true, Ordering::SeqCst);
    let app = App::start(dir.path(), &catalog, true);
    let v = app.go();
    assert!(v.queue.iter().all(|r| r.title.starts_with("Песня")));
    app.stop();

    // Слушать нечем: Deezer не играет — каталог не спрашиваем.
    let catalog = Arc::new(Catalog::default());
    let app = App::start(dir.path(), &catalog, false);
    app.core.send(UiCommand::ClearQueue { keep_active: false });
    let v = app.go();
    assert!(v.queue.iter().all(|r| r.title.starts_with("Песня")));
    assert_eq!(catalog.searches.load(Ordering::SeqCst), 0);
    app.stop();
}

#[test]
fn favorites_only_and_round_again() {
    let dir = library(20, 10, true);
    let db = Db::open(&dir.path().join("lib.db")).unwrap();
    let liked: Vec<RecordingId> =
        db.list_tracks(0, 100).unwrap().iter().filter(|t| number(&t.title) % 2 == 0).take(7).map(|t| t.recording_id).collect();
    for id in &liked {
        db.set_favorite(*id, true).unwrap();
    }
    drop(db);
    let app = App::start(dir.path(), &Arc::default(), true);
    app.set(familiar(WaveFamiliarity::Favorite));
    app.go();
    for _ in 0..15 {
        app.core.send(UiCommand::NextTrack);
        app.view();
    }
    let v = app.view();
    assert!(v.queue.len() > 15 && v.queue.iter().all(|r| liked.contains(&r.recording_id)));
    assert_ne!(v.play.status, PlaybackStatus::Stopped);
    app.stop();
}

#[test]
fn finished_and_gapless_tracks_keep_the_stream_going() {
    let dir = library(40, 0, false);
    let app = App::start(dir.path(), &Arc::default(), true);
    let v = app.go();
    app.playing(1_000);
    app.finish_track();
    let after = app.view();
    assert_eq!((after.title(), after.ahead().len()), (v.ahead()[0].as_str(), 5));
    // Беспрерывный переход: плеер сам начал подготовленный трек, и это следующий по очереди.
    app.playing(1_000);
    app.view();
    let (seq, path) = app.player.preloaded.lock().unwrap().last().cloned().unwrap();
    let next = after.ahead()[0].clone();
    assert!(path.ends_with(format!("{}.mp3", number(&next))));
    app.event(PlayerEvent::TrackChanged { seq, duration_ms: Some(200_000) });
    let v = app.view();
    assert_eq!((v.title(), v.ahead().len()), (next.as_str(), 5));
    // В последние секунды смена настроек следующий трек не трогает: плеер уже к нему переходит.
    let next = v.ahead()[0].clone();
    app.event(PlayerEvent::Playing { seq, position_ms: 198_500, duration_ms: Some(200_000) });
    app.set(familiar(WaveFamiliarity::Popular));
    let v = app.view();
    assert_eq!((v.ahead()[0].as_str(), v.ahead().len()), (next.as_str(), 5));
    app.stop();
}

#[test]
fn sleep_timer_after_the_track_stops_the_wave() {
    let dir = library(20, 0, false);
    let app = App::start(dir.path(), &Arc::default(), true);
    app.go();
    app.playing(1_000);
    app.core.send(UiCommand::SetSleepTimer { timer: Some(SleepTimerRequest::EndOfTrack) });
    for seq in 1..=app.player.seq.load(Ordering::SeqCst) {
        app.event(PlayerEvent::EndOfTrack { seq });
    }
    let v = app.view();
    assert_eq!((v.play.status, v.at()), (PlaybackStatus::Stopped, 0));
    assert!(v.wave.active);
    app.stop();
}

/// Волна ищет вокруг любимых песен, а понравившаяся новинка сразу становится ориентиром.
#[test]
fn wave_looks_around_songs_and_finds() {
    let dir = library(6, 6, true);
    let catalog = Arc::new(Catalog::default());
    catalog.music.store(true, Ordering::SeqCst);
    let app = App::start(dir.path(), &catalog, true);
    app.set(familiar(WaveFamiliarity::Discover));
    let v = app.go();
    assert!(v.queue.iter().all(|r| r.title.starts_with("Похожая")), "радио песен ближе советов Deezer: {:?}", v.ahead());
    assert!(v.queue.iter().all(|r| !r.title.contains("Karaoke")));
    assert!(catalog.radios.lock().unwrap().iter().all(|q| q.contains("Песня")));
    let (id, title) = (v.play.active_recording_id.unwrap(), v.title().to_owned());
    app.core.send(UiCommand::Library(LibraryCommand::SetFavorite { recording_id: id, favorite: true }));
    wait_until(|| catalog.radios.lock().unwrap().iter().any(|q| q.contains(&title)));
    app.stop();
}

/// Пропущенное не возвращается и после перезапуска.
#[test]
fn wave_remembers_skips_between_launches() {
    let dir = library(6, 6, true);
    let catalog = Arc::new(Catalog::default());
    let app = App::start(dir.path(), &catalog, true);
    app.set(familiar(WaveFamiliarity::Discover));
    let mut v = app.go();
    let mut skipped = HashSet::new();
    for _ in 0..8 {
        app.playing(2_000);
        skipped.insert(v.title().to_owned());
        let before = v.play.active_entry_id;
        app.core.send(UiCommand::NextTrack);
        v = app.until("следующий", |v| v.play.active_entry_id != before && v.ahead().len() >= 5);
    }
    let memory = app.reactions();
    assert_eq!(memory.matches("Skip").count(), 8);
    app.core.send(UiCommand::ClearQueue { keep_active: false });
    app.view();
    app.stop();

    // Каталог отвечает теми же треками, что и в первый раз.
    let app = App::start(dir.path(), &Arc::default(), true);
    let mut v = app.go();
    for _ in 0..25 {
        assert!(!skipped.contains(v.title()), "{} снова в волне", v.title());
        let before = v.play.active_entry_id;
        app.core.send(UiCommand::NextTrack);
        v = app.until("следующий", |v| v.play.active_entry_id != before && v.ahead().len() >= 2);
    }
    app.stop();
}

/// С настроением волна узнаёт, как звучат любимые песни, и помнит это.
#[test]
fn wish_remembers_how_the_favourites_sound() {
    let dir = library(6, 6, true);
    let app = App::start(dir.path(), &Arc::default(), true);
    app.set(mood(WaveMood::Calm));
    app.go();
    let sounds = app.setting("wave.sounds").expect("звучание сохранено");
    assert!(sounds.contains("песня"), "{sounds}");
    app.stop();
}

// ---------------------------------------------------------------- радио

fn radio(app: &App, seed: &str) -> View {
    let recording_id = recording_titled(&app.dir.join("lib.db"), seed);
    app.core.send(UiCommand::StartRadio { seed: RadioSeed::Track { recording_id } });
    app.until("радио", |v| v.play.active_entry_id.is_some() && v.queue[0].title == seed && v.queue.len() > 1)
}

#[test]
fn radio_follows_the_song_and_learns_from_reactions() {
    let dir = library(4, 4, true);
    let catalog = Arc::new(Catalog::default());
    catalog.music.store(true, Ordering::SeqCst);
    let app = App::start(dir.path(), &catalog, true);
    let v = radio(&app, "Песня 0");
    assert_eq!((v.at(), v.queue.len()), (0, 6));
    assert!(v.ahead().iter().all(|t| t.starts_with("Похожая 0-")), "{:?}", v.ahead());
    assert_eq!(*catalog.radios.lock().unwrap(), ["Группа 0 Песня 0"]);

    // Лайк новинки: она становится ориентиром, и её радио спрашивают сразу.
    let liked = v.queue[1].clone();
    app.core.send(UiCommand::Library(LibraryCommand::SetFavorite { recording_id: liked.recording_id, favorite: true }));
    wait_until(|| catalog.radios.lock().unwrap().iter().any(|q| q.contains(&liked.title)));

    // Пропуски запоминаются на этом компьютере, очередь не кончается, повторов нет.
    for _ in 0..12 {
        app.until("трек открыт", |v| v.play.pending_entry_id.is_none() && v.play.active_entry_id.is_some());
        app.playing(5_000);
        app.core.send(UiCommand::NextTrack);
        app.until("впереди есть треки", |v| v.ahead().len() >= 2);
    }
    let v = app.view();
    let titles: HashSet<&str> = v.queue.iter().map(|r| r.title.as_str()).collect();
    assert_eq!(titles.len(), v.queue.len());
    assert!(!titles.iter().any(|t| t.contains("Karaoke")));
    let memory = app.reactions();
    assert!(memory.contains("Like") && memory.contains("Skip") && memory.contains(&liked.title), "{memory}");
    app.core.send(UiCommand::Library(LibraryCommand::ClearHistory));
    app.view();
    assert!(app.setting("wave.forgotten").is_some(), "прежние реакции не в счёт");
    app.stop();
}

#[test]
fn radio_works_without_youtube_music() {
    let dir = library(4, 4, true);
    let catalog = Arc::new(Catalog::default());
    catalog.tops.store(true, Ordering::SeqCst);
    let app = App::start(dir.path(), &catalog, true);
    let v = radio(&app, "Песня 0");
    assert!(v.ahead().iter().all(|t| t.starts_with("Хит ")), "{:?}", v.ahead());
    let asked = catalog.songs.lock().unwrap().len();
    assert!(asked > 0, "спросили и обошлись");
    app.stop();
}

#[test]
fn radio_without_network_asks_nobody() {
    let dir = library(4, 4, false);
    let catalog = Arc::new(Catalog::default());
    catalog.music.store(true, Ordering::SeqCst);
    let app = App::start(dir.path(), &catalog, true);
    let v = radio(&app, "Песня 0");
    assert_eq!(v.ahead(), ["Песня 1"], "остаётся своя музыка исполнителя");
    app.core.send(UiCommand::NextTrack);
    app.view();
    assert_eq!(catalog.searches.load(Ordering::SeqCst) + catalog.songs.lock().unwrap().len(), 0);
    app.stop();
}

/// На другом устройстве волна ушла вперёд: здесь она начинается с её следующих треков и помнит тамошние реакции.
#[test]
fn wave_goes_on_from_another_device() {
    let dir = library(12, 0, false);
    let next = [9, 3, 7].map(|i| format!(r#"{{"title":"Песня {i}","artist":"Группа {}","duration_ms":200000}}"#, i / 2)).join(",");
    let db = Db::open(&dir.path().join("lib.db")).unwrap();
    db.set_setting("wave.next.0", &format!(r#"{}/1/{{"device":"телефон","settings":",,","tracks":[{next}]}}"#, now_ms())).unwrap();
    db.set_setting("wave.r.1", "5\tDislike\tПесня 3\tГруппа 1").unwrap();
    db.set_setting("wave.dislikes", r#"[["песня 5","группа 2"]]"#).unwrap();
    drop(db);
    let app = App::start(dir.path(), &Arc::default(), true);
    assert_eq!(app.view().wave.dislikes, 2, "общие и прежние свои");
    let v = app.go();
    assert_eq!((v.title(), v.ahead()[0].as_str()), ("Песня 9", "Песня 7"));
    assert!(!v.ahead().contains(&"Песня 5".to_owned()));
    let left = app.setting("wave.next.0").unwrap();
    let (ahead, past) = left.split_once("\"past\"").unwrap();
    assert!(!left.contains("телефон") && ahead.contains("Песня 7") && !ahead.contains("Песня 9") && past.contains("Песня 9"), "{left}");
    app.stop();
}

fn entries(v: &View) -> Vec<QueueEntryId> {
    v.queue.iter().map(|r| r.entry_id).collect()
}

/// Назад и снова вперёд: сыгранное и пропущенное стоят на своих местах, и проход через них — не новый пропуск.
#[test]
fn played_tracks_stay_when_the_listener_goes_back() {
    let dir = library(60, 4, false);
    let app = App::start(dir.path(), &Arc::default(), true);
    app.go();
    for _ in 0..6 {
        app.playing(1_000);
        app.core.send(UiCommand::NextTrack);
    }
    let v = app.view();
    assert_eq!((v.at(), v.ahead().len()), (6, 5));
    let past = entries(&v)[..=6].to_vec();
    for i in (1..6).rev() {
        app.core.send(UiCommand::PreviousTrack);
        let v = app.view();
        assert_eq!((v.at(), &entries(&v)[..=6]), (i, &past[..]));
    }
    // Лайк в прошлом меняет только то, что ещё не звучало.
    let id = app.view().play.active_recording_id.unwrap();
    app.core.send(UiCommand::Library(LibraryCommand::SetFavorite { recording_id: id, favorite: true }));
    app.view();
    app.stop();

    let app = App::start(dir.path(), &Arc::default(), true);
    app.core.send(UiCommand::Resume);
    for i in 2..=6 {
        app.playing(1_000);
        app.core.send(UiCommand::NextTrack);
        let v = app.view();
        assert_eq!((v.at(), &entries(&v)[..=6]), (i, &past[..]), "и после перезапуска");
        assert!(v.ahead().len() >= 5);
    }
    assert_eq!(app.reactions().matches("Skip").count(), 6, "одно мнение о треке");
    app.stop();
}

/// Волну включили снова после другой музыки: она продолжается, а сыгранное — позади.
#[test]
fn wave_goes_on_after_other_music() {
    let dir = library(60, 4, false);
    let app = App::start(dir.path(), &Arc::default(), true);
    app.go();
    for _ in 0..3 {
        app.playing(1_000);
        app.core.send(UiCommand::NextTrack);
    }
    let v = app.view();
    let titles = |v: &View| v.queue.iter().map(|r| r.title.clone()).collect::<Vec<_>>();
    app.core.send(UiCommand::ClearQueue { keep_active: false });
    app.view();
    let back = app.go();
    assert_eq!(titles(&back)[..=3], titles(&v)[..=3]);
    assert_eq!((back.at(), back.title()), (4, v.ahead()[0].as_str()));
    app.core.send(UiCommand::PreviousTrack);
    assert_eq!(app.view().title(), v.title());
    app.stop();
}

/// Пока здесь стояла старая очередь, волну слушали на другом устройстве: «Играть» продолжает её вместе с прошлым.
#[test]
fn play_goes_on_with_the_wave_of_the_account() {
    let dir = library(60, 0, false);
    let app = App::start(dir.path(), &Arc::default(), true);
    app.go();
    app.stop();
    let track = |i: usize| format!(r#"{{"title":"Песня {i}","artist":"Группа {}","duration_ms":200000}}"#, i / 2);
    let list = |ids: &[usize]| ids.iter().map(|i| track(*i)).collect::<Vec<_>>().join(",");
    let doc = format!(r#"{{"device":"телефон","settings":",,","tracks":[{}],"past":[{}]}}"#, list(&[9, 3]), list(&[20, 31]));
    let db = Db::open(&dir.path().join("lib.db")).unwrap();
    db.set_setting("wave.next.0", &format!("{}/1/{doc}", now_ms() + 1)).unwrap();
    db.set_setting("wave.next.1", "").unwrap();
    drop(db);
    let app = App::start(dir.path(), &Arc::default(), true);
    app.core.send(UiCommand::Resume);
    let v = app.until("волна аккаунта", |v| v.play.active_entry_id.is_some() && v.title() == "Песня 9");
    let titles: Vec<&str> = v.queue.iter().take(4).map(|r| r.title.as_str()).collect();
    assert_eq!((v.at(), titles), (2, vec!["Песня 20", "Песня 31", "Песня 9", "Песня 3"]));
    app.stop();
}
