//! Миксы аккаунта целиком: два ядра с одним аккаунтом и общим сервером синхронизации. Какое бы устройство ни открыло «Главную»
//! первым, набор выходит один и тот же. Сети нет: вход отвечает сервер на 127.0.0.1.

mod common;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use core_model::*;
use phono_core::{ConfigSourceBuilder, CoreConfig, CoreHandle, DownloadDeps, MemoryCredentials, SourcesOptions, spawn_with_sources};
use storage::Db;

const DAY: i64 = 86_400_000;
const TZ: i32 = 180;

/// Вход по любой почте; остальное — пустой ответ.
fn answer(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
    let (mut req, mut buf) = (Vec::new(), [0u8; 4096]);
    while let Ok(n @ 1..) = stream.read(&mut buf) {
        req.extend_from_slice(&buf[..n]);
        if req.ends_with(b"}") {
            break;
        }
    }
    let body = if req.starts_with(b"POST /auth/v1/token") {
        r#"{"access_token":"t","refresh_token":"r","expires_in":36000,"user":{"id":"u","email":"a@test.local","user_metadata":{}}}"#
    } else {
        "[]"
    };
    let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length:";
    let _ = write!(stream, "{head} {}\r\n\r\n{body}", body.len());
}

struct Device {
    core: CoreHandle,
    rx: Receiver<CoreEvent>,
    dir: tempfile::TempDir,
}

impl Device {
    /// Файлы у устройств разные; история — только у `history`.
    fn new(server: &Arc<cloud::MemoryServer>, name: &str, history: Option<i64>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        seed(dir.path(), name, history);
        let (tx, rx) = mpsc::channel();
        let options = SourcesOptions {
            credentials: Arc::new(MemoryCredentials::default()),
            builder: Arc::new(ConfigSourceBuilder),
            search_timeout: Duration::from_secs(1),
            sync_api: Some(server.clone()),
            mix_catalog: None,
        };
        let source = FakeSource {
            calls: Default::default(),
            serve: Default::default(),
            lyrics: Arc::new(Mutex::new(LyricsMode::Missing)),
            cover: Vec::new(),
            lyrics_delay: Default::default(),
        };
        let config = CoreConfig { db_path: dir.path().join("lib.db"), covers_dir: dir.path().join("covers") };
        let events = Box::new(move |e| {
            let _ = tx.send(e);
        });
        let (core, _) =
            spawn_with_sources(config, Box::new(FakePlayer), events, Box::new(source), DownloadDeps::system(), options).unwrap();
        core.send(UiCommand::Account(AccountCommand::SignIn { email: "a@test.local".into(), password: "secret-1".into() }));
        Self { core, rx, dir }
    }

    fn db(&self) -> Db {
        Db::open(&self.dir.path().join("lib.db")).unwrap()
    }

    /// История пришла.
    fn synced(self) -> Self {
        self.until("история", |d| d.db().history_dump().unwrap().len() >= 200);
        self
    }

    fn until(&self, what: &str, ready: impl Fn(&Self) -> bool) {
        let began = Instant::now();
        while !ready(self) {
            assert!(began.elapsed() < Duration::from_secs(20), "не дождались: {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn open(&self) -> Vec<Mix> {
        self.core.send(UiCommand::Home(HomeCommand::Open { tz_offset_min: TZ }));
        match wait_for(&self.rx, |e| matches!(e, CoreEvent::Home(HomeEvent::Mixes { .. }))) {
            CoreEvent::Home(HomeEvent::Mixes { items }) => items,
            _ => unreachable!(),
        }
    }

    /// Набор аккаунта, каким его держит это устройство: название микса и песни. Части документа — уже склеены.
    fn account_set(&self) -> Option<Vec<(String, Vec<String>)>> {
        let db = self.db();
        let part = |i: usize| db.get_setting(&format!("mix.set.{i}")).unwrap();
        let count: usize = part(0)?.split('/').nth(1)?.parse().ok()?;
        let text: String = (0..count).map(|i| part(i).unwrap_or_default().splitn(3, '/').nth(2).unwrap_or("").to_owned()).collect();
        let doc: serde_json::Value = serde_json::from_str(&text).ok()?;
        let titles = |m: &serde_json::Value| m["tracks"].as_array().unwrap().iter().map(|t| t["title"].to_string()).collect();
        Some(doc["mixes"].as_array()?.iter().map(|m| (m["id"].to_string(), titles(m))).collect())
    }
}

/// 12 исполнителей по 6 песен. У каждого устройства есть и свои непрослушанные файлы тех же исполнителей.
fn seed(dir: &Path, name: &str, history: Option<i64>) {
    let mut db = Db::open(&dir.join("lib.db")).unwrap();
    let track = |title: String, i: usize| ScannedTrack {
        path: format!("/m/{title}.mp3"),
        title,
        artist: format!("Группа {}", i / 6),
        genre: "Rock".into(),
        duration_ms: Some(200_000),
        ..Default::default()
    };
    let mut tracks: Vec<ScannedTrack> = (0..40).map(|i| track(format!("Только на {name} {i}"), i)).collect();
    if history.is_some() {
        tracks.extend((0..72).map(|i| track(format!("Песня {i}"), i)));
    }
    db.add_root("/m").unwrap();
    db.upsert_local_tracks("/m", &tracks).unwrap();
    if let Some(now) = history {
        for t in db.list_tracks(0, 200).unwrap().iter().filter(|t| t.title.starts_with("Песня")) {
            let i: i64 = t.title.rsplit(' ').next().unwrap().parse().unwrap();
            for d in 1..4 {
                db.append_history_full(t.recording_id, None, now - (d + i % 4) * DAY - (i + 1) * 240_000, 200_000, true).unwrap();
            }
        }
    }
    db.set_setting("metadata.online", "0").unwrap();
    db.set_setting("home.releases", &format!("{{\"at_ms\":{},\"items\":[]}}", now_ms())).unwrap();
}

#[test]
fn any_device_makes_the_same_mixes() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    // Единственный тест файла: переменную больше никто не читает.
    unsafe { std::env::set_var("ZERODB_SUPABASE_URL", format!("http://{}", listener.local_addr().unwrap())) };
    std::thread::spawn(move || listener.incoming().flatten().for_each(|s| drop(std::thread::spawn(|| answer(s)))));
    let now = now_ms();
    // Одна и та же история в двух аккаунтах: в первом «Главную» первым открывает одно устройство, во втором — другое.
    let sets = [true, false].map(|with_history_first| {
        let server = Arc::new(cloud::MemoryServer::default());
        let a = Device::new(&server, "первом", Some(now)).synced();
        let b = Device::new(&server, "втором", None).synced();
        let (first, second) = if with_history_first { (&a, &b) } else { (&b, &a) };
        first.until("набор в аккаунте", |d| {
            d.open();
            d.account_set().is_some()
        });
        let set = first.account_set().unwrap();
        // Второе собирает свой, а после обмена показывает набор аккаунта.
        second.until("набор на другом устройстве", |d| {
            d.open();
            d.account_set().is_some()
        });
        std::thread::sleep(Duration::from_millis(300));
        second.open();
        assert_eq!(second.account_set().unwrap(), set, "второе устройство берёт набор аккаунта");
        assert!(!a.open().is_empty());
        for d in [&a, &b] {
            d.core.send(UiCommand::Shutdown);
        }
        set
    });
    assert!(sets[0].len() >= 4, "{:?}", sets[0]);
    assert!(sets[0].iter().flat_map(|m| &m.1).all(|t| t.contains("Песня")), "файлы одного устройства миксам аккаунта не нужны");
    assert_eq!(sets[0], sets[1], "неважно, кто собрал");
}
