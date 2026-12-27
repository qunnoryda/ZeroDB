//! Тестовый адаптер-заглушка для тестов adapter-host. Только std и serde_json.
//!
//! Читает одну строку JSON-RPC из stdin и отвечает одной строкой.

use std::env;
use std::fs;
use std::io::{self, BufRead};
use std::path::PathBuf;
use std::process;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

/// Результат метода: значение или пара (код, сообщение) для JSON-RPC ошибки.
type RpcResult = Result<Value, (i64, String)>;

/// Файл состояния аккаунта: содержимое "1" означает «подключён».
fn state_path() -> PathBuf {
    env::var_os("ADAPTER_STUB_STATE")
        .map(PathBuf::from)
        .unwrap_or_else(|| env::temp_dir().join("adapter_stub_state.txt"))
}

fn connected() -> bool {
    fs::read_to_string(state_path()).is_ok_and(|s| s.trim() == "1")
}

/// Три фейковых трека; названия «{prefix} 1..3». id — t1..t3 (их принимает `resolve`).
fn stub_tracks(prefix: &str) -> Vec<Value> {
    (1..=3)
        .map(|i| {
            json!({
                "id": format!("t{i}"),
                "title": format!("{prefix} {i}"),
                "artist": "Stub Artist",
                "duration_ms": 180_000,
                "page_url": format!("https://example.invalid/t{i}"),
                "downloadable": i != 3
            })
        })
        .collect()
}

fn handle(method: &str, params: &Value) -> RpcResult {
    match method {
        "adapter.capabilities" => Ok(json!({
            "name": "Заглушка",
            "version": "1",
            "protocol": 1,
            "services": [
                {"id": "youtube", "title": "YouTube", "account": true, "search": true,
                 "collections": true, "playlists": true},
                {"id": "soundcloud", "title": "SoundCloud", "account": true, "search": true,
                 "collections": false, "playlists": true}
            ]
        })),
        "adapter.search" => {
            let service = params.get("service").and_then(Value::as_str).unwrap_or("");
            let query = params.get("query").and_then(Value::as_str).unwrap_or("");
            if service == "soundcloud" && !connected() {
                return Err((-32001, "Нужен вход в аккаунт".to_owned()));
            }
            // «slow <мс> …» — ответ с задержкой; дожившие до ответа запросы пишутся в журнал.
            if let Some(ms) = query.strip_prefix("slow ").and_then(|q| q.split(' ').next()).and_then(|v| v.parse().ok()) {
                thread::sleep(Duration::from_millis(ms));
            }
            if let Some(log) = env::var_os("ADAPTER_STUB_SEARCH_DONE_LOG") {
                use std::io::Write;
                if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(log) {
                    // Одной записью: журнал общий у нескольких процессов, и по частям строки слипались бы.
                    let _ = f.write_all(format!("{query}\n").as_bytes());
                }
            }
            Ok(json!({"tracks": stub_tracks(query)}))
        }
        "adapter.collections" => {
            let service = params.get("service").and_then(Value::as_str).unwrap_or("");
            if service != "youtube" {
                return Err((-32601, "Метод не поддерживается".to_owned()));
            }
            if !connected() {
                return Err((-32001, "Нужен вход в аккаунт".to_owned()));
            }
            Ok(json!({"collections": [
                {"id": "LL", "title": "Понравившиеся", "kind": "likes", "count": null},
                {"id": "PLstub", "title": "Стаб-плейлист", "kind": "playlist", "count": 3}
            ]}))
        }
        "adapter.playlist" => {
            let service = params.get("service").and_then(Value::as_str).unwrap_or("");
            let target = params.get("id_or_url").and_then(Value::as_str).unwrap_or("");
            if !matches!(service, "youtube" | "soundcloud") || target.is_empty() || target == "bad" {
                return Err((-32602, "Ссылка не похожа на плейлист YouTube или SoundCloud".to_owned()));
            }
            Ok(json!({"title": "Стаб-плейлист", "tracks": stub_tracks("Стаб")}))
        }
        "adapter.resolve" => {
            let id = params.get("id").and_then(Value::as_str).unwrap_or("");
            if !matches!(id, "t1" | "t2" | "t3") {
                // `refused` — сервис отказал в треке, остальное — «не найдено»
                let code = if id == "refused" { -32003 } else { -32002 };
                return Err((code, "Не найдено".to_owned()));
            }
            // Журнал запросов (каждый — строка с id) и задержка ответа: тесты повторных запросов.
            if let Some(log) = env::var_os("ADAPTER_STUB_RESOLVE_LOG") {
                use std::io::Write;
                if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(log) {
                    let _ = f.write_all(format!("{id}\n").as_bytes());
                }
            }
            if let Some(ms) = env::var("ADAPTER_STUB_RESOLVE_SLEEP_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
                thread::sleep(Duration::from_millis(ms));
            }
            // Журнал дожитых до ответа запросов: прерванный процесс сюда не напишет.
            if let Some(log) = env::var_os("ADAPTER_STUB_RESOLVE_DONE_LOG") {
                use std::io::Write;
                if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(log) {
                    let _ = f.write_all(format!("{id}\n").as_bytes());
                }
            }
            let template = env::var("ADAPTER_STUB_URL")
                .unwrap_or_else(|_| "http://127.0.0.1:9/{id}.mp3".to_owned());
            Ok(json!({
                "url": template.replace("{id}", id),
                "headers": {"X-Stub": "1"},
                "ext": "mp3"
            }))
        }
        "adapter.account.status" => {
            let on = connected();
            Ok(json!({"connected": on, "display_name": on.then_some("stub_user")}))
        }
        "adapter.account.connect" => {
            let sleep_ms = env::var("ADAPTER_STUB_CONNECT_SLEEP_MS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok());
            if let Some(ms) = sleep_ms {
                thread::sleep(Duration::from_millis(ms));
            }
            fs::write(state_path(), "1")
                .map_err(|e| (-32000, format!("Не удалось сохранить вход: {e}")))?;
            Ok(json!({"connected": true, "display_name": "stub_user"}))
        }
        "adapter.account.disconnect" => {
            let _ = fs::remove_file(state_path());
            Ok(json!({"connected": false}))
        }
        _ => Err((-32601, "Метод не поддерживается".to_owned())),
    }
}

fn main() {
    let mut line = String::new();
    let _ = io::stdin().lock().read_line(&mut line);
    let request: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let params = request.get("params").cloned().unwrap_or(Value::Null);

    if method == "adapter.fail" {
        process::exit(3);
    }

    if env::var("ADAPTER_STUB_NOISE").is_ok_and(|v| v == "1") {
        println!("debug: hello");
        eprintln!("stub log");
    }

    let body = match handle(&method, &params) {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err((code, message)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message}
        }),
    };
    println!("{body}");
}
