//! Внешний адаптер через актор ядра — заглушка `adapter-stub` из крейта `adapter-host`.

mod common;

use std::path::PathBuf;
use std::process::Command;

use common::*;
use core_model::*;

/// Собирает и возвращает путь к заглушке (бинарники зависимостей cargo test сам не собирает).
fn stub_path() -> PathBuf {
    let status = Command::new(env!("CARGO"))
        .args(["build", "-q", "-p", "adapter-host", "--bin", "adapter-stub"])
        .status()
        .expect("cargo не запустился");
    assert!(status.success(), "заглушка не собралась");
    // tests: target/debug/deps/<тест>.exe → target/debug/adapter-stub.exe
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap().parent().unwrap();
    dir.join(if cfg!(windows) { "adapter-stub.exe" } else { "adapter-stub" })
}

fn adapters(e: &CoreEvent) -> Option<&Vec<AdapterRow>> {
    match e {
        CoreEvent::AdaptersState { adapters } => Some(adapters),
        _ => None,
    }
}

#[test]
fn install_search_by_chip_and_connect() {
    let stub = stub_path();
    // Заглушка без ADAPTER_STUB_STATE хранит вход во временной папке: начинаем с чистого состояния.
    let _ = std::fs::remove_file(std::env::temp_dir().join("adapter_stub_state.txt"));

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("library.db");
    let h = start(&db_path, &dir.path().join("covers"), Options::default());

    h.core.send(UiCommand::Adapters(AdapterCommand::Install { path: stub.to_string_lossy().into_owned() }));
    let ready = wait_for(&h.rx, |e| adapters(e).is_some_and(|a| a.len() == 1 && !a[0].checking && a[0].services.len() == 2));
    let row = adapters(&ready).unwrap()[0].clone();
    assert_eq!(row.name, "Заглушка");
    assert!(row.error.is_none());
    let yt = row.services.iter().find(|s| s.service == "youtube").unwrap().provider_id.clone();
    let sc = row.services.iter().find(|s| s.service == "soundcloud").unwrap().provider_id.clone();
    // Статус аккаунтов подтягивается сам.
    wait_for(&h.rx, |e| {
        adapters(e).is_some_and(|a| a[0].services.iter().all(|s| s.account == AccountState::NotConnected))
    });

    // «Все» — сервисы адаптера опрашиваются вместе с остальными.
    h.core.send(UiCommand::StartSearch {
        request_id: SearchRequestId(1),
        query: "hello".into(),
        provider_filter: None,
        local_only: false,
    });
    let mut adapter_rows = 0;
    loop {
        let e = wait_for(&h.rx, |e| matches!(e, CoreEvent::SearchBatch { request_id: SearchRequestId(1), .. }));
        let CoreEvent::SearchBatch { provider_id, all_providers_done, .. } = e else { unreachable!() };
        if matches!(provider_id, ProviderId::ExternalAdapter { .. }) {
            adapter_rows += 1;
        }
        if all_providers_done {
            break;
        }
    }
    assert_eq!(adapter_rows, 2, "в «Все» участвуют оба сервиса адаптера");

    // Чип YouTube — 3 трека заглушки.
    h.core.send(UiCommand::StartSearch {
        request_id: SearchRequestId(2),
        query: "hello".into(),
        provider_filter: Some(yt.clone()),
        local_only: false,
    });
    let e = wait_for(&h.rx, |e| matches!(e, CoreEvent::SearchBatch { request_id: SearchRequestId(2), provider_id, .. } if *provider_id == yt));
    let CoreEvent::SearchBatch { rows, warning, .. } = e else { unreachable!() };
    assert!(warning.is_none(), "{warning:?}");
    // Треки заглушки похожи (один исполнитель и длительность) — выдача может склеить их в копии.
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|r| r.title.starts_with("hello")));

    // SoundCloud без входа — предупреждение «нужен вход».
    h.core.send(UiCommand::StartSearch {
        request_id: SearchRequestId(3),
        query: "hello".into(),
        provider_filter: Some(sc.clone()),
        local_only: false,
    });
    let e = wait_for(&h.rx, |e| matches!(e, CoreEvent::SearchBatch { request_id: SearchRequestId(3), provider_id, .. } if *provider_id == sc));
    let CoreEvent::SearchBatch { warning, .. } = e else { unreachable!() };
    assert_eq!(warning.map(|w| w.reason_code), Some(ReasonCode::AuthRequired));

    // Вход → «Подключён» с именем.
    h.core.send(UiCommand::Adapters(AdapterCommand::Connect { adapter_id: row.adapter_id.clone(), service: "soundcloud".into(), profile: Some("stub_user".into()) }));
    wait_for(&h.rx, |e| {
        adapters(e).is_some_and(|a| {
            a[0].services
                .iter()
                .any(|s| s.service == "soundcloud" && s.account == AccountState::Connected && s.display_name.as_deref() == Some("stub_user"))
        })
    });
    h.core.send(UiCommand::Adapters(AdapterCommand::Disconnect { adapter_id: row.adapter_id.clone(), service: "soundcloud".into() }));
    wait_for(&h.rx, |e| {
        adapters(e).is_some_and(|a| a[0].services.iter().any(|s| s.service == "soundcloud" && s.account == AccountState::NotConnected))
    });

    // Удаление адаптера.
    h.core.send(UiCommand::Adapters(AdapterCommand::Remove { adapter_id: row.adapter_id.clone() }));
    wait_for(&h.rx, |e| adapters(e).is_some_and(|a| a.is_empty()));

    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
}

#[test]
fn import_playlist_from_service() {
    let stub = stub_path();
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("library.db");
    let h = start(&db_path, &dir.path().join("covers"), Options::default());

    h.core.send(UiCommand::Adapters(AdapterCommand::Install { path: stub.to_string_lossy().into_owned() }));
    let ready = wait_for(&h.rx, |e| adapters(e).is_some_and(|a| a.len() == 1 && !a[0].checking && a[0].services.len() == 2));
    let row = adapters(&ready).unwrap()[0].clone();
    assert!(row.services.iter().all(|s| s.playlists), "флаг плейлистов из capabilities");

    // Плохая ссылка — понятная ошибка.
    let import = |id_or_url: &str| {
        h.core.send(UiCommand::Adapters(AdapterCommand::ImportPlaylist {
            adapter_id: row.adapter_id.clone(),
            service: "youtube".into(),
            id_or_url: id_or_url.into(),
        }));
    };
    import("bad");
    let e = wait_for(&h.rx, |e| matches!(e, CoreEvent::AdapterImport { state: AdapterImportState::Failed { .. }, .. }));
    let CoreEvent::AdapterImport { state: AdapterImportState::Failed { message }, .. } = e else { unreachable!() };
    assert!(message.contains("плейлист"), "{message}");

    // Хорошая — плейлист ZeroDB с треками сервиса.
    import("https://www.youtube.com/playlist?list=PLstub");
    let e = wait_for(&h.rx, |e| matches!(e, CoreEvent::AdapterImport { state: AdapterImportState::Done { .. }, .. }));
    let CoreEvent::AdapterImport { state: AdapterImportState::Done { playlist_id, title, count }, .. } = e else { unreachable!() };
    assert_eq!(title, "Стаб-плейлист");
    assert!(count > 0);
    h.core.send(UiCommand::Playlist(PlaylistCommand::Open { playlist_id }));
    let e = wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::Detail { .. })));
    let CoreEvent::Playlist(PlaylistEvent::Detail { items, .. }) = e else { unreachable!() };
    assert_eq!(items.len() as u32, count);

    // Повторный импорт не плодит записи: те же кандидаты (provider + external_id).
    import("https://www.youtube.com/playlist?list=PLstub");
    let e = wait_for(&h.rx, |e| matches!(e, CoreEvent::AdapterImport { state: AdapterImportState::Done { .. }, .. }));
    let CoreEvent::AdapterImport { state: AdapterImportState::Done { playlist_id: second, .. }, .. } = e else { unreachable!() };
    assert_ne!(second, playlist_id);

    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
}
