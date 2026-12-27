//! Интеграционные тесты протокола адаптеров на заглушке `adapter-stub`.

use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use adapter_host::{Adapter, AdapterError, CollectionKind, call_with_env, command_for};
use serde_json::json;

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// Временная папка для файла состояния заглушки; удаляется при выходе из теста.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("adapter_host_test_{}_{}", std::process::id(), n));
        std::fs::create_dir_all(&dir).expect("создание временной папки");
        Self(dir)
    }

    fn state(&self) -> String {
        self.0.join("state.txt").to_string_lossy().into_owned()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn stub_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_adapter-stub"))
}

/// Адаптер-заглушка с отдельным файлом состояния и дополнительными переменными.
fn adapter(dir: &TempDir, extra: &[(&str, &str)]) -> Adapter {
    let mut envs = vec![("ADAPTER_STUB_STATE".to_owned(), dir.state())];
    envs.extend(
        extra
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
    );
    Adapter::with_env(stub_path(), envs)
}

fn args_of(cmd: &StdCommand) -> Vec<String> {
    cmd.get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

#[test]
fn capabilities_lists_two_services() {
    let dir = TempDir::new();
    let caps = adapter(&dir, &[]).capabilities().unwrap();
    assert_eq!(caps.name, "Заглушка");
    let ids: Vec<&str> = caps.services.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["youtube", "soundcloud"]);
}

#[test]
fn search_youtube_returns_three_tracks() {
    let dir = TempDir::new();
    let tracks = adapter(&dir, &[])
        .search("youtube", "daft punk", 25, None)
        .unwrap();
    assert_eq!(tracks.len(), 3);
    assert_eq!(tracks[0].title, "daft punk 1");
    assert!(tracks[0].downloadable);
    assert!(!tracks[2].downloadable);
}

#[test]
fn search_soundcloud_without_login_needs_login() {
    let dir = TempDir::new();
    let err = adapter(&dir, &[])
        .search("soundcloud", "x", 10, None)
        .unwrap_err();
    assert!(err.needs_login(), "ожидался needs_login, получено {err:?}");
}

#[test]
fn connect_then_search_then_disconnect() {
    let dir = TempDir::new();
    let a = adapter(&dir, &[]);

    assert!(!a.account_status("soundcloud").unwrap().connected);

    let st = a.account_connect("soundcloud", Some("stub_user"), None).unwrap();
    assert!(st.connected);
    assert_eq!(st.display_name.as_deref(), Some("stub_user"));

    assert!(a.search("soundcloud", "x", 10, None).is_ok());

    a.account_disconnect("soundcloud").unwrap();
    assert!(!a.account_status("soundcloud").unwrap().connected);
}

#[test]
fn resolve_track_and_unknown_id() {
    let dir = TempDir::new();
    let a = adapter(&dir, &[]);

    let r = a.resolve("youtube", "t1", false, None).unwrap();
    assert!(r.url.starts_with("http://127.0.0.1:9/t1"), "url: {}", r.url);
    assert_eq!(r.ext, "mp3");
    assert_eq!(r.headers.get("X-Stub").map(String::as_str), Some("1"));

    let err = a.resolve("youtube", "zzz", false, None).unwrap_err();
    assert!(
        matches!(err, AdapterError::Rpc { code: -32002, .. }),
        "получено {err:?}"
    );
}

#[test]
fn noise_on_stdout_is_ignored() {
    let dir = TempDir::new();
    let a = adapter(&dir, &[("ADAPTER_STUB_NOISE", "1")]);
    assert_eq!(a.capabilities().unwrap().services.len(), 2);
}

#[test]
fn call_times_out_quickly() {
    let dir = TempDir::new();
    let state = dir.state();
    let envs = [
        ("ADAPTER_STUB_STATE", state.as_str()),
        ("ADAPTER_STUB_CONNECT_SLEEP_MS", "3000"),
    ];
    let start = Instant::now();
    let err = call_with_env(
        &stub_path(),
        "adapter.account.connect",
        json!({"service": "soundcloud"}),
        Duration::from_millis(300),
        None,
        &envs,
    )
    .unwrap_err();
    assert_eq!(err, AdapterError::Timeout);
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn call_is_cancelled_from_another_thread() {
    let dir = TempDir::new();
    let state = dir.state();
    let envs = [
        ("ADAPTER_STUB_STATE", state.as_str()),
        ("ADAPTER_STUB_CONNECT_SLEEP_MS", "3000"),
    ];
    let flag = AtomicBool::new(false);
    let start = Instant::now();
    let result = thread::scope(|s| {
        s.spawn(|| {
            thread::sleep(Duration::from_millis(200));
            flag.store(true, Ordering::SeqCst);
        });
        call_with_env(
            &stub_path(),
            "adapter.account.connect",
            json!({"service": "soundcloud"}),
            Duration::from_secs(30),
            Some(&flag),
            &envs,
        )
    });
    assert_eq!(result.unwrap_err(), AdapterError::Cancelled);
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn failing_process_is_reported_as_exited() {
    let dir = TempDir::new();
    let err = adapter(&dir, &[])
        .call_raw("adapter.fail", json!({}))
        .unwrap_err();
    assert!(
        matches!(err, AdapterError::Exited { code: Some(3), .. }),
        "получено {err:?}"
    );
}

#[test]
fn breaker_opens_after_two_failures() {
    let a = Adapter::with_breaker(stub_path(), 2, Duration::from_secs(60));
    for _ in 0..2 {
        let err = a.call_raw("adapter.fail", json!({})).unwrap_err();
        assert!(
            matches!(err, AdapterError::Exited { .. }),
            "получено {err:?}"
        );
    }
    let start = Instant::now();
    let err = a.capabilities().unwrap_err();
    assert_eq!(err, AdapterError::CircuitOpen);
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn command_for_python_script() {
    let path = Path::new("C:/tools/a.py");
    let cmd = command_for(path);
    assert_eq!(cmd.get_program(), "python");
    let args = args_of(&cmd);
    assert_eq!(args.len(), 1);
    assert_eq!(Path::new(&args[0]), path);
}

#[test]
fn command_for_relative_path_becomes_absolute() {
    let path = Path::new("adapters/demo.py");
    let cmd = command_for(path);
    assert_eq!(cmd.get_program(), "python");
    let args = args_of(&cmd);
    assert_eq!(args.len(), 1);
    let arg = PathBuf::from(&args[0]);
    assert!(arg.is_absolute(), "путь должен быть абсолютным: {arg:?}");
    assert_eq!(arg, std::path::absolute(path).unwrap());
    assert_eq!(cmd.get_current_dir(), arg.parent());
}

#[test]
fn command_for_cmd_file_is_case_insensitive() {
    let path = Path::new("C:/tools/A.CMD");
    let cmd = command_for(path);
    assert_eq!(Path::new(cmd.get_program()), path);
    assert!(args_of(&cmd).is_empty());
}

#[test]
fn command_for_cmd_with_special_chars_runs_directly() {
    let path = Path::new("C:/tools/a&b^c.cmd");
    let cmd = command_for(path);
    assert_eq!(Path::new(cmd.get_program()), path);
    assert!(args_of(&cmd).is_empty());
}

#[test]
fn command_for_powershell_script() {
    let path = Path::new("C:/tools/a.ps1");
    let cmd = command_for(path);
    assert_eq!(cmd.get_program(), "powershell");
    let args = args_of(&cmd);
    assert_eq!(
        &args[..4],
        ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"]
    );
    assert_eq!(args.len(), 5);
    assert_eq!(Path::new(&args[4]), path);
}

#[test]
fn command_for_exe_runs_directly() {
    let path = Path::new("C:/tools/a.exe");
    let cmd = command_for(path);
    assert_eq!(Path::new(cmd.get_program()), path);
    assert!(args_of(&cmd).is_empty());
}

#[test]
fn capabilities_report_collections_and_playlists() {
    let dir = TempDir::new();
    let caps = adapter(&dir, &[]).capabilities().unwrap();
    let (yt, sc) = (&caps.services[0], &caps.services[1]);
    assert!(yt.collections && yt.playlists);
    assert!(!sc.collections && sc.playlists);
}

#[test]
fn collections_need_login_then_list_likes_first() {
    let dir = TempDir::new();
    let a = adapter(&dir, &[]);
    assert!(a.collections("youtube").unwrap_err().needs_login());
    a.account_connect("youtube", None, None).unwrap();
    let cols = a.collections("youtube").unwrap();
    assert_eq!(cols[0].id, "LL");
    assert_eq!(cols[0].kind, CollectionKind::Likes);
    assert_eq!(cols[0].count, None);
    assert_eq!(cols[1].kind, CollectionKind::Playlist);
    assert_eq!(cols[1].count, Some(3));
}

#[test]
fn collections_unsupported_for_soundcloud() {
    let dir = TempDir::new();
    let err = adapter(&dir, &[]).collections("soundcloud").unwrap_err();
    assert!(
        matches!(err, AdapterError::Rpc { code: -32601, .. }),
        "получено {err:?}"
    );
}

#[test]
fn unsupported_method_does_not_open_breaker() {
    // Заглушка отвечает -32601 до чтения файла состояния аккаунта.
    let a = Adapter::with_breaker(stub_path(), 2, Duration::from_secs(60));
    for _ in 0..3 {
        let err = a.collections("soundcloud").unwrap_err();
        assert!(matches!(err, AdapterError::Rpc { code: -32601, .. }));
    }
    assert!(a.capabilities().is_ok(), "предохранитель не должен открыться");
}

#[test]
fn missing_tracks_do_not_open_breaker() {
    let a = Adapter::with_breaker(stub_path(), 2, Duration::from_secs(60));
    for _ in 0..3 {
        let err = a.resolve("youtube", "zzz", false, None).unwrap_err();
        assert!(err.is_not_found(), "получено {err:?}");
    }
    assert!(a.capabilities().is_ok(), "предохранитель не должен открыться");
}

#[test]
fn playlist_by_collection_id_and_by_url() {
    let dir = TempDir::new();
    let a = adapter(&dir, &[]);
    let p = a.playlist("youtube", "LL", None).unwrap();
    assert_eq!(p.tracks.len(), 3);
    assert_eq!(p.tracks[0].id, "t1");
    assert!(!p.title.is_empty());
    let p = a
        .playlist("soundcloud", "https://soundcloud.com/someone/sets/mix", None)
        .unwrap();
    assert_eq!(p.tracks.len(), 3);
}

#[test]
fn playlist_bad_reference_is_invalid_params() {
    let dir = TempDir::new();
    let err = adapter(&dir, &[]).playlist("youtube", "bad", None).unwrap_err();
    assert!(
        matches!(err, AdapterError::Rpc { code: -32602, .. }),
        "получено {err:?}"
    );
}

#[test]
fn refused_requests_do_not_open_breaker() {
    let a = Adapter::with_breaker(stub_path(), 2, Duration::from_secs(60));
    for _ in 0..3 {
        let err = a.resolve("youtube", "refused", false, None).unwrap_err();
        assert!(matches!(err, AdapterError::Rpc { code: -32003, .. }), "получено {err:?}");
        let err = a.playlist("youtube", "bad", None).unwrap_err();
        assert!(matches!(err, AdapterError::Rpc { code: -32602, .. }), "получено {err:?}");
    }
    assert!(a.capabilities().is_ok(), "предохранитель не должен открыться");
}

#[test]
fn resolve_is_cancelled_by_flag_and_by_close() {
    let envs = vec![("ADAPTER_STUB_RESOLVE_SLEEP_MS".to_owned(), "20000".to_owned())];
    let a = Adapter::with_env(stub_path(), envs);
    for by_close in [false, true] {
        let cancel = AtomicBool::new(false);
        let start = Instant::now();
        let err = thread::scope(|s| {
            s.spawn(|| {
                thread::sleep(Duration::from_millis(300));
                if by_close { a.close() } else { cancel.store(true, Ordering::SeqCst) }
            });
            a.resolve("youtube", "t1", false, Some(&cancel)).unwrap_err()
        });
        assert_eq!(err, AdapterError::Cancelled);
        assert!(start.elapsed() < Duration::from_secs(10));
    }
    assert_eq!(a.capabilities().unwrap_err(), AdapterError::Cancelled, "закрытый адаптер не запускается");
}
