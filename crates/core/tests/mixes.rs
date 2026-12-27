//! Миксы «Главной» через ядро: сборка, кеш, сетевая часть, воспроизведение и сохранение. Сети нет:
//! каталог исполнителей и источник Deezer подставные.

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use common::*;
use core_model::*;
use metadata::{DzArtist, DzTrack, YtTrack};
use phono_core::{
    BuildOutcome, CoreConfig, CoreHandle, CredentialStore, DownloadDeps, MemoryCredentials, MixCatalog, SourceBuilder,
    SourcesConfig, SourcesOptions, spawn_with_sources,
};
use sources::{DownloadSpec, ProviderKind, RemoteTrack, Source, SourceError};
use storage::Db;

const DAY: i64 = 86_400_000;

/// Источник Deezer: треки каталога считаются играбельными, но сам он ничего не отдаёт.
struct DeezerStub;

impl Source for DeezerStub {
    fn kind(&self) -> ProviderKind {
        ProviderKind::External
    }
    fn search(&self, _: &str, _: usize) -> sources::Result<Vec<RemoteTrack>> {
        Ok(Vec::new())
    }
    fn resolve_stream(&self, _: &RemoteTrack) -> sources::Result<DownloadSpec> {
        Err(SourceError::Unavailable { provider: ProviderKind::External, reason: "тест".into() })
    }
    fn resolve_download(&self, t: &RemoteTrack) -> sources::Result<DownloadSpec> {
        self.resolve_stream(t)
    }
}

struct Builder(bool);

impl SourceBuilder for Builder {
    fn build(&self, _: &SourcesConfig, _: &dyn CredentialStore) -> Vec<BuildOutcome> {
        let one = |service: &str| {
            let id = ProviderId::ExternalAdapter { adapter_id: format!("zerodb-ytdlp/{service}") };
            (id, Ok(Arc::new(DeezerStub) as Arc<dyn Source>))
        };
        if self.0 { vec![one("deezer"), one("ytmusic")] } else { Vec::new() }
    }
}

/// Каталог: у каждого исполнителя двадцать похожих по пять треков.
#[derive(Default)]
struct Catalog {
    calls: AtomicUsize,
    fail: AtomicBool,
    names: Mutex<Vec<String>>,
    /// YouTube Music отвечает; сколько раз его спросили.
    music: AtomicBool,
    songs: AtomicUsize,
}

impl Catalog {
    fn artist(id: u64, name: String) -> DzArtist {
        DzArtist { id, name, picture_big: None, picture_xl: None, nb_fan: None, nb_album: None }
    }
}

impl MixCatalog for Catalog {
    fn search_artist(&self, name: &str) -> Result<Vec<DzArtist>, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            return Err("нет сети".into());
        }
        let mut names = self.names.lock().unwrap();
        names.push(name.to_owned());
        Ok(vec![Self::artist(names.len() as u64, name.to_owned())])
    }
    fn artist_top(&self, id: u64, limit: u32) -> Result<Vec<DzTrack>, String> {
        let track = |i| DzTrack {
            id: id * 100 + i,
            title: format!("Сетевая {id}-{i}"),
            artist: format!("Похожий {id}"),
            album_title: None,
            duration_s: 200,
            isrc: None,
            cover_small: None,
            cover_medium: None,
            cover_big: None,
            cover_xl: None,
        };
        Ok(if id < 100 { Vec::new() } else { (0..u64::from(limit)).map(track).collect() })
    }
    fn find_song(&self, query: &str) -> Result<Vec<YtTrack>, String> {
        let n = self.songs.fetch_add(1, Ordering::SeqCst);
        if self.music.load(Ordering::SeqCst) { Ok(vec![yt(n, query, query)]) } else { Err("не ответил".into()) }
    }
    /// Половина радио у всех песен общая.
    fn song_radio(&self, id: &str) -> Result<Vec<YtTrack>, String> {
        let n: usize = id.parse().unwrap();
        let own = (0..20).map(|i| yt(1000 * (n + 1) + i, &format!("Одиночка {n}-{i}"), &format!("Редкий {n}-{i}")));
        Ok(own.chain((0..30).map(|i| yt(500 + i, &format!("Общая {i}"), &format!("Общий {}", i / 2)))).collect())
    }
    fn artist_related(&self, id: u64, limit: u32) -> Result<Vec<DzArtist>, String> {
        Ok((0..u64::from(limit)).map(|i| Self::artist(id * 100 + i, format!("Похожий {}", id * 100 + i))).collect())
    }
}

fn yt(n: usize, title: &str, artist: &str) -> YtTrack {
    let (title, artist) = (title.into(), artist.into());
    YtTrack { video_id: format!("{n:011}"), title, artist, album: None, duration_s: 200, cover: None }
}

struct App {
    core: CoreHandle,
    join: Option<JoinHandle<()>>,
    rx: Receiver<CoreEvent>,
}

impl App {
    /// `playable` — есть ли источник Deezer, через который играют треки из сети.
    fn start(dir: &Path, catalog: &Arc<Catalog>, playable: bool) -> Self {
        let (tx, rx) = mpsc::channel();
        let (core, join) = spawn_with_sources(
            CoreConfig { db_path: dir.join("lib.db"), covers_dir: dir.join("covers") },
            Box::new(FakePlayer),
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
            DownloadDeps::system(),
            SourcesOptions {
                credentials: Arc::new(MemoryCredentials::default()),
                builder: Arc::new(Builder(playable)),
                search_timeout: std::time::Duration::from_secs(1),
                sync_api: None,
                mix_catalog: Some(catalog.clone()),
            },
        )
        .unwrap();
        wait_for(&rx, |e| matches!(e, CoreEvent::FullSnapshot { .. }));
        Self { core, join: Some(join), rx }
    }

    fn home(&self, cmd: HomeCommand) {
        self.core.send(UiCommand::Home(cmd));
    }

    /// Открывает «Главную» и возвращает первый набор.
    fn open(&self) -> Vec<Mix> {
        self.home(HomeCommand::Open { tz_offset_min: 180 });
        self.mixes()
    }

    fn mixes(&self) -> Vec<Mix> {
        match wait_for(&self.rx, |e| matches!(e, CoreEvent::Home(HomeEvent::Mixes { .. }))) {
            CoreEvent::Home(HomeEvent::Mixes { items }) => items,
            _ => unreachable!(),
        }
    }

    fn open_mix(&self, id: &str) -> (Mix, Vec<MixTrack>) {
        self.home(HomeCommand::OpenMix { id: id.into() });
        match wait_for(&self.rx, |e| matches!(e, CoreEvent::Home(HomeEvent::MixOpened { .. }))) {
            CoreEvent::Home(HomeEvent::MixOpened { mix, tracks }) => (mix, tracks),
            _ => unreachable!(),
        }
    }

    /// Все события до ответа на контрольный запрос и последняя очередь из них.
    fn queue(&self) -> (Vec<CoreEvent>, Vec<QueueRow>) {
        let events = sync(&self.core, &self.rx);
        let queue = events.iter().rev().find_map(|e| match e {
            CoreEvent::FullSnapshot { queue, .. } => Some(queue.clone()),
            _ => None,
        });
        (events, queue.unwrap())
    }

    fn stop(mut self) {
        self.core.send(UiCommand::Shutdown);
        self.join.take().unwrap().join().unwrap();
    }
}

/// Ошибки про миксы (о папке `/m`, которой нет на диске, ядро тоже сообщает).
fn errors(events: &[CoreEvent]) -> usize {
    events.iter().filter(|e| matches!(e, CoreEvent::Error { message, .. } if message.contains("микс"))).count()
}

fn mix_count(events: &[CoreEvent]) -> usize {
    events.iter().filter(|e| matches!(e, CoreEvent::Home(HomeEvent::Mixes { .. }))).count()
}

/// Папка с фонотекой: 12 исполнителей по 6 песен, каждая прослушана трижды за последние дни.
/// Кеш релизов свежий: «Главная» не пойдёт за ними в сеть.
fn seeded(online: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Db::open(&dir.path().join("lib.db")).unwrap();
    let tracks: Vec<ScannedTrack> = (0..72)
        .map(|i| ScannedTrack {
            path: format!("/m/{i}.mp3"),
            title: format!("Песня {i}"),
            artist: format!("Группа {}", i / 6),
            duration_ms: Some(200_000),
            ..Default::default()
        })
        .collect();
    db.add_root("/m").unwrap();
    db.upsert_local_tracks("/m", &tracks).unwrap();
    for (i, t) in db.list_tracks(0, 100).unwrap().iter().enumerate() {
        for d in 0..3 {
            let at = now_ms() - (d + i as i64 % 4) * DAY - (i as i64 + 1) * 240_000;
            db.append_history_full(t.recording_id, None, at, 200_000, true).unwrap();
        }
    }
    db.set_setting("metadata.online", if online { "1" } else { "0" }).unwrap();
    db.set_setting("home.releases", &format!("{{\"at_ms\":{},\"items\":[]}}", now_ms())).unwrap();
    // Папки «/m» нет на диске: такую проверка при запуске считает отключённой и файлы не удаляет.
    drop(db);
    dir
}

fn edit_cache(dir: &Path, edit: impl FnOnce(&mut serde_json::Value)) {
    let db = Db::open(&dir.join("lib.db")).unwrap();
    let mut json: serde_json::Value = serde_json::from_str(&db.get_setting("home.mixes").unwrap().unwrap()).unwrap();
    edit(&mut json);
    db.set_setting("home.mixes", &json.to_string()).unwrap();
}

fn cache(dir: &Path) -> serde_json::Value {
    let db = Db::open(&dir.join("lib.db")).unwrap();
    serde_json::from_str(&db.get_setting("home.mixes").unwrap().unwrap()).unwrap()
}

#[test]
fn no_history_means_no_mixes() {
    let dir = tempfile::tempdir().unwrap();
    set_setting(&dir.path().join("lib.db"), "metadata.online", "0");
    let app = App::start(dir.path(), &Arc::default(), true);
    assert!(app.open().is_empty());
    app.stop();
}

#[test]
fn network_off_means_no_requests() {
    let dir = seeded(false);
    let catalog = Arc::new(Catalog::default());
    let app = App::start(dir.path(), &catalog, true);
    let mixes = app.open();
    assert_eq!(mixes[0].kind, MixKind::Daily);
    assert!(mixes.iter().all(|m| m.kind != MixKind::Discover));
    let (events, _) = app.queue();
    assert_eq!(mix_count(&events), 0, "второго набора нет");
    app.stop();
    assert_eq!(catalog.calls.load(Ordering::SeqCst) + catalog.songs.load(Ordering::SeqCst), 0);
}

#[test]
fn network_part_comes_second_and_survives_restart() {
    let dir = seeded(true);
    let catalog = Arc::new(Catalog::default());
    let app = App::start(dir.path(), &catalog, true);
    let local = app.open();
    assert!(!local.is_empty() && local.iter().all(|m| m.kind != MixKind::Discover));
    let full = app.mixes();
    let discover = full.iter().find(|m| m.kind == MixKind::Discover).expect("открытия");
    assert!(discover.track_count >= 20);
    assert!(discover.artists.len() == 3 && discover.artists[0].starts_with("Похожий"));
    let (_, tracks) = app.open_mix(&discover.id);
    assert_eq!(tracks.len(), discover.track_count as usize);
    assert!(tracks.iter().all(|t| t.recording_id.0 < 0 && !t.source.is_empty()));
    app.stop();

    // После перезапуска — тот же набор из кеша, без сети; временные записи создаются заново.
    let calls = catalog.calls.load(Ordering::SeqCst);
    let app = App::start(dir.path(), &catalog, true);
    assert_eq!(app.open(), full);
    let (_, again) = app.open_mix(&discover.id);
    let titles = |t: &[MixTrack]| t.iter().map(|t| t.title.clone()).collect::<Vec<_>>();
    assert_eq!(titles(&again), titles(&tracks));

    // Играть с третьей строки: очередь — весь микс, записи сохранены.
    app.home(HomeCommand::PlayMix { id: discover.id.clone(), start: Some(2), shuffle: false });
    let (_, queue) = app.queue();
    assert_eq!(queue.iter().map(|r| r.title.clone()).collect::<Vec<_>>(), titles(&tracks));
    assert!(queue.iter().all(|r| r.recording_id.0 > 0));
    app.stop();
    assert_eq!(catalog.calls.load(Ordering::SeqCst), calls, "сеть второй раз за день не нужна");
}

#[test]
fn failed_network_is_retried_on_a_later_opening() {
    let dir = seeded(true);
    let catalog = Arc::new(Catalog::default());
    catalog.fail.store(true, Ordering::SeqCst);
    let app = App::start(dir.path(), &catalog, true);
    let local = app.open();
    wait_until(|| catalog.calls.load(Ordering::SeqCst) == 2);
    std::thread::sleep(std::time::Duration::from_millis(100));
    let (events, _) = app.queue();
    assert_eq!((mix_count(&events), errors(&events)), (0, 0), "остаётся местный набор, без ошибок на экране");
    assert_eq!(catalog.calls.load(Ordering::SeqCst), 2, "сама по себе сеть не опрашивается");
    // Открытый микс сеть уже не меняет.
    let (_, before) = app.open_mix(&local[0].id);
    catalog.fail.store(false, Ordering::SeqCst);
    assert_eq!(app.open(), local);
    let full = app.mixes();
    assert!(full.iter().any(|m| m.kind == MixKind::Discover));
    assert_eq!(app.open_mix(&local[0].id).1, before);
    app.stop();
}

#[test]
fn without_a_playable_deezer_the_catalog_is_not_asked() {
    let dir = seeded(true);
    let catalog = Arc::new(Catalog::default());
    let app = App::start(dir.path(), &catalog, false);
    assert!(!app.open().is_empty());
    app.queue();
    app.stop();
    assert_eq!(catalog.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn new_day_rebuilds_and_new_part_changes_only_its_mix() {
    let dir = seeded(false);
    let app = App::start(dir.path(), &Arc::default(), true);
    let first = app.open();
    assert_eq!(app.open(), first, "за день набор не меняется");
    app.stop();

    // Другое время суток: старый микс утра/вечера уходит, остальное на месте.
    let part = cache(dir.path())["part"].as_u64().unwrap();
    edit_cache(dir.path(), |c| {
        c["part"] = ((part + 1) % 4).into();
        let mut stale = c["mixes"][0].clone();
        stale["id"] = "part:stale".into();
        stale["kind"] = ["Day", "Evening", "Night", "Morning"][part as usize].into();
        c["mixes"].as_array_mut().unwrap().insert(1, stale);
        c["mixes"][0]["id"] = "daily@метка".into();
    });
    let app = App::start(dir.path(), &Arc::default(), true);
    let second = app.open();
    assert_eq!(second[0].id, "daily@метка", "остальные миксы не пересобраны");
    assert!(second.iter().all(|m| m.id != "part:stale"));
    assert_eq!(second.len(), first.len());
    assert_eq!(cache(dir.path())["part"].as_u64().unwrap(), part);
    app.stop();

    // Вчерашний набор собирается заново, старые id больше не действуют.
    edit_cache(dir.path(), |c| c["day"] = (c["day"].as_i64().unwrap() - 1).into());
    let app = App::start(dir.path(), &Arc::default(), true);
    assert_eq!(app.open()[0].id, first[0].id);
    app.home(HomeCommand::PlayMix { id: "daily@метка".into(), start: None, shuffle: false });
    let (events, queue) = app.queue();
    assert_eq!((errors(&events), queue.len()), (1, 0));
    app.stop();
}

#[test]
fn play_shuffle_save_and_deleted_tracks() {
    let dir = seeded(false);
    let app = App::start(dir.path(), &Arc::default(), true);
    let id = app.open()[0].id.clone();
    let (mix, tracks) = app.open_mix(&id);
    assert_eq!(mix.track_count as usize, tracks.len());

    let active = |events: &[CoreEvent]| {
        events.iter().rev().find_map(|e| match e {
            CoreEvent::FullSnapshot { playback, .. } => Some(playback.clone()),
            _ => None,
        })
    };
    app.home(HomeCommand::PlayMix { id: id.clone(), start: Some(4), shuffle: false });
    let (events, queue) = app.queue();
    let ids: Vec<RecordingId> = tracks.iter().map(|t| t.recording_id).collect();
    assert_eq!(queue.iter().map(|r| r.recording_id).collect::<Vec<_>>(), ids);
    let state = active(&events).unwrap();
    assert_eq!(state.active_entry_id, Some(queue[4].entry_id));
    assert!(!state.shuffle);

    // Перемешанный микс заменяет очередь целиком и доигрывает все треки.
    app.home(HomeCommand::PlayMix { id: id.clone(), start: None, shuffle: true });
    let (events, queue) = app.queue();
    assert_eq!(queue.len(), tracks.len());
    let state = active(&events).unwrap();
    assert!(state.shuffle && state.active_entry_id.is_some());
    let mut heard = vec![state.active_entry_id.unwrap()];
    for _ in 1..queue.len() {
        app.core.send(UiCommand::NextTrack);
        let (events, _) = app.queue();
        heard.push(active(&events).unwrap().active_entry_id.unwrap());
    }
    heard.sort_by_key(|e| e.0);
    heard.dedup();
    assert_eq!(heard.len(), tracks.len());

    // Пятый и второй треки удалили: играем с шестого, хотя номер строки — старый.
    let mut db = Db::open(&dir.path().join("lib.db")).unwrap();
    let keep: std::collections::HashSet<String> = {
        let gone = [&tracks[1].title, &tracks[4].title];
        (0..72).filter(|i| !gone.contains(&&format!("Песня {i}"))).map(|i| format!("/m/{i}.mp3")).collect()
    };
    db.remove_local_files_not_in("/m", &keep).unwrap();
    drop(db);
    app.home(HomeCommand::PlayMix { id: id.clone(), start: Some(4), shuffle: false });
    let (events, queue) = app.queue();
    assert_eq!(queue.len(), tracks.len() - 2);
    let now = active(&events).unwrap().active_entry_id;
    assert_eq!(queue.iter().find(|r| Some(r.entry_id) == now).unwrap().title, tracks[5].title);

    app.home(HomeCommand::SaveMix { id: id.clone(), name: "Мой микс".into() });
    wait_for(&app.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::Created { .. })));
    let list = wait_for(&app.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::List { .. })));
    let CoreEvent::Playlist(PlaylistEvent::List { rows }) = list else { unreachable!() };
    assert_eq!(rows[0].name, "Мой микс");
    let db = Db::open(&dir.path().join("lib.db")).unwrap();
    let saved: Vec<String> = db.playlist_tracks(rows[0].id).unwrap().into_iter().map(|t| t.title).collect();
    assert_eq!(saved, queue.iter().map(|r| r.title.clone()).collect::<Vec<_>>());

    app.home(HomeCommand::OpenMix { id: "нет такого".into() });
    app.home(HomeCommand::SaveMix { id: "нет такого".into(), name: "Х".into() });
    assert_eq!(errors(&app.queue().0), 2);

    // Очистка истории убирает и миксы по ней.
    app.core.send(UiCommand::Library(LibraryCommand::ClearHistory));
    assert!(app.open().is_empty());
    app.stop();
}

/// Новое — то, на чём сходятся радио нескольких любимых песен; такие треки играют через YouTube Music.
#[test]
fn song_radios_shape_the_discoveries() {
    let dir = seeded(true);
    let catalog = Arc::new(Catalog::default());
    catalog.music.store(true, Ordering::SeqCst);
    let app = App::start(dir.path(), &catalog, true);
    app.open();
    let full = app.mixes();
    let discover = full.iter().find(|m| m.kind == MixKind::Discover).expect("открытия");
    let (_, tracks) = app.open_mix(&discover.id);
    assert!(tracks.iter().filter(|t| t.title.starts_with("Общая")).count() >= 15);
    app.home(HomeCommand::PlayMix { id: discover.id.clone(), start: None, shuffle: false });
    assert_eq!(app.queue().1.len(), tracks.len());
    app.stop();
    let db = Db::open(&dir.path().join("lib.db")).unwrap();
    let id = db.mix_tracks(&(1..2000).map(RecordingId).collect::<Vec<_>>()).unwrap();
    let common = id.iter().find(|r| r.title.starts_with("Общая")).unwrap();
    let copies = db.candidate_rows_for_recording(common.recording_id).unwrap();
    assert!(copies[0].provider_key.ends_with("/ytmusic"), "{}", copies[0].provider_key);
}

/// Набор, собранный по прежним правилам, собирается заново в тот же день.
#[test]
fn new_rules_rebuild_the_set_at_once() {
    let dir = seeded(false);
    let app = App::start(dir.path(), &Arc::default(), true);
    let first = app.open();
    app.stop();
    edit_cache(dir.path(), |c| {
        c.as_object_mut().unwrap().remove("rules");
        c["mixes"][0]["id"] = "daily@старые правила".into();
    });
    let app = App::start(dir.path(), &Arc::default(), true);
    assert_eq!(app.open()[0].id, first[0].id);
    app.stop();
}

/// Замер на большой фонотеке: `cargo test -p phono-core --release --test mixes -- --ignored --nocapture`.
#[test]
#[ignore]
fn big_library_timing() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Db::open(&dir.path().join("lib.db")).unwrap();
    db.add_root("/m").unwrap();
    let tracks: Vec<ScannedTrack> = (0..50_000)
        .map(|i| ScannedTrack {
            path: format!("/m/{i}.mp3"),
            title: format!("Песня {i}"),
            artist: format!("Группа {}", i % 2500),
            genre: ["Rock", "Jazz", "Pop", "Metal"][i % 4].into(),
            ..Default::default()
        })
        .collect();
    db.upsert_local_tracks("/m", &tracks).unwrap();
    let rows = db.list_tracks(0, 50_000).unwrap();
    for i in 0..20_000usize {
        let t = &rows[(i * i) % 6_007];
        db.append_history_full(t.recording_id, None, now_ms() - i as i64 * 1_800_000, 200_000, i % 3 > 0).unwrap();
    }
    db.set_setting("metadata.online", "0").unwrap();
    drop(db);
    let app = App::start(dir.path(), &Arc::default(), true);
    app.queue();
    let began = std::time::Instant::now();
    let n = app.open().len();
    let first = began.elapsed();
    // Итоги месяца и года считаются после миксов: в замер кеша они не входят.
    app.queue();
    let began = std::time::Instant::now();
    app.open();
    println!("{n} миксов: сборка {first:?}, из кеша {:?}", began.elapsed());

    app.stop();
}

/// Набор пришёл с другого устройства: он показан вместо своего, сеть за своим не нужна, свои файлы играют здесь.
#[test]
fn a_set_from_another_device_is_shown_instead_of_the_own_one() {
    let dir = seeded(true);
    let day = (now_ms() + 180 * 60_000).div_euclid(DAY);
    let track = |i: usize| {
        if i < 10 {
            format!(r#"{{"title":"Песня {i}","artist":"Группа {}","duration_ms":200000}}"#, i / 6)
        } else {
            format!(r#"{{"title":"Чужая {i}","artist":"Автор {i}","provider":"adapter:zerodb-ytdlp/deezer","external_id":"{i}"}}"#)
        }
    };
    let tracks: Vec<String> = (0..20).map(track).collect();
    let doc = format!(r#"{{"day":{day},"mixes":[{{"id":"daily@чужой","kind":["daily"],"tracks":[{}],"lead":[12,0]}}]}}"#, tracks.join(","));
    let (head, tail): (String, String) = (doc.chars().take(700).collect(), doc.chars().skip(700).collect());
    let db = Db::open(&dir.path().join("lib.db")).unwrap();
    db.set_setting("mix.set.0", &format!("5/2/{head}")).unwrap();
    db.set_setting("mix.set.1", &format!("5/2/{tail}")).unwrap();
    drop(db);

    let catalog = Arc::new(Catalog::default());
    let app = App::start(dir.path(), &catalog, true);
    let mixes = app.open();
    let rest: Vec<&Mix> = mixes.iter().filter(|m| !matches!(m.kind, MixKind::PartOfDay { .. })).collect();
    assert_eq!(rest.len(), 1);
    assert_eq!((rest[0].id.as_str(), rest[0].track_count), ("daily@чужой", 20));
    assert_eq!(rest[0].artists, ["Автор 12", "Группа 0"]);
    let (_, rows) = app.open_mix("daily@чужой");
    assert!(rows[..10].iter().all(|t| t.source.is_empty() && t.recording_id.0 > 0), "свои файлы");
    assert!(rows[10..].iter().all(|t| !t.source.is_empty()));
    assert_eq!(app.open(), mixes);
    app.stop();
    assert_eq!(catalog.calls.load(Ordering::SeqCst), 0);
}
