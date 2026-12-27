//! Отмена запросов к адаптеру: ненужный процесс завершается, а не дорабатывает в фоне.
//! Отдельный файл — отдельный процесс: переменные заглушки не мешают другим тестам.

mod common;

use std::path::Path;
use std::thread::sleep;
use std::time::{Duration, Instant};

use common::*;
use core_model::*;

fn lines(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log).unwrap_or_default().lines().map(str::to_owned).collect()
}

fn wait_lines(log: &Path, what: &str, ok: impl Fn(&[String]) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ok(&lines(log)) {
        assert!(Instant::now() < deadline, "{what}: {:?}", lines(log));
        sleep(Duration::from_millis(20));
    }
}

#[test]
fn switching_track_and_cancelling_download_all_stop_the_adapter() {
    let stub = stub_path();
    let dir = tempfile::tempdir().unwrap();
    let (started, done) = (dir.path().join("started.log"), dir.path().join("done.log"));
    unsafe {
        std::env::set_var("ADAPTER_STUB_RESOLVE_LOG", &started);
        std::env::set_var("ADAPTER_STUB_RESOLVE_DONE_LOG", &done);
        std::env::set_var("ADAPTER_STUB_RESOLVE_SLEEP_MS", "2000");
    }
    let h = start(&dir.path().join("library.db"), &dir.path().join("covers"), Options::default());
    h.core.send(UiCommand::Adapters(AdapterCommand::Install { path: stub.to_string_lossy().into_owned() }));
    let ready = wait_for(&h.rx, |e| {
        matches!(e, CoreEvent::AdaptersState { adapters: a } if a.len() == 1 && !a[0].checking && a[0].services.len() == 2)
    });
    let CoreEvent::AdaptersState { adapters } = ready else { unreachable!() };
    h.core.send(UiCommand::Adapters(AdapterCommand::ImportPlaylist {
        adapter_id: adapters[0].adapter_id.clone(),
        service: "youtube".into(),
        id_or_url: "https://www.youtube.com/playlist?list=PLstub".into(),
        title: String::new(),
    }));
    let e = wait_for(&h.rx, |e| matches!(e, CoreEvent::AdapterImport { state: AdapterImportState::Done { .. }, .. }));
    let CoreEvent::AdapterImport { state: AdapterImportState::Done { playlist_id, .. }, .. } = e else { unreachable!() };
    h.core.send(UiCommand::Playlist(PlaylistCommand::Open { playlist_id }));
    let e = wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::Detail { .. })));
    let CoreEvent::Playlist(PlaylistEvent::Detail { items, .. }) = e else { unreachable!() };

    // Выбрали первый трек и сразу второй: запрос первого прерван, второй доходит до ответа.
    let play = |i: usize| {
        h.core.send(UiCommand::PlayRecording {
            recording_id: items[i].recording_id,
            candidate_id: None,
            enqueue_mode: EnqueueMode::PlayNow,
        });
    };
    play(0);
    wait_lines(&started, "первый трек не запрошен", |l| l.contains(&"t1".to_owned()));
    play(1);
    wait_lines(&done, "второй трек не получен", |l| l.contains(&"t2".to_owned()));
    assert!(!lines(&done).contains(&"t1".to_owned()), "запрос прежнего трека не прерван");

    // «Скачать всё», отмена и сразу снова: прежние запросы прерваны, новые выполняются.
    h.core.send(UiCommand::Playlist(PlaylistCommand::DownloadAll { playlist_id }));
    let before = lines(&started).len();
    wait_lines(&started, "загрузка не началась", |l| l.len() > before);
    h.core.send(UiCommand::Playlist(PlaylistCommand::DownloadAll { playlist_id }));
    sleep(Duration::from_millis(3000));
    assert!(!lines(&done).contains(&"t1".to_owned()), "отменённая загрузка доработала в фоне");
    h.core.send(UiCommand::Playlist(PlaylistCommand::DownloadAll { playlist_id }));
    wait_lines(&done, "повторная загрузка не выполнилась", |l| l.contains(&"t1".to_owned()));

    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
}

#[test]
fn slow_search_is_awaited_and_new_search_stops_the_old_one() {
    let stub = stub_path();
    let dir = tempfile::tempdir().unwrap();
    let done = dir.path().join("search.log");
    unsafe { std::env::set_var("ADAPTER_STUB_SEARCH_DONE_LOG", &done) };
    let h = start(&dir.path().join("library.db"), &dir.path().join("covers"), Options::default());
    h.core.send(UiCommand::Adapters(AdapterCommand::Install { path: stub.to_string_lossy().into_owned() }));
    let ready = wait_for(&h.rx, |e| {
        matches!(e, CoreEvent::AdaptersState { adapters: a } if a.len() == 1 && !a[0].checking && a[0].services.len() == 2)
    });
    let CoreEvent::AdaptersState { adapters } = ready else { unreachable!() };
    let yt = adapters[0].services.iter().find(|s| s.service == "youtube").unwrap().provider_id.clone();
    let search = |id: u64, query: &str| {
        h.core.send(UiCommand::StartSearch {
            request_id: SearchRequestId(id),
            query: query.into(),
            provider_filter: Some(yt.clone()),
            local_only: false,
        });
    };
    search(1, "slow 9000 old");
    sleep(Duration::from_millis(700));
    // 9 с — дольше общего срока источников (8 с): адаптера ждём.
    search(2, "slow 9000 new");
    wait_lines(&done, "поиск не дошёл до ответа", |l| !l.is_empty());
    let e = wait_for(&h.rx, |e| matches!(e, CoreEvent::SearchBatch { request_id: SearchRequestId(2), provider_id, .. } if *provider_id == yt));
    let CoreEvent::SearchBatch { rows, warning, .. } = e else { unreachable!() };
    assert!(warning.is_none(), "{warning:?}");
    assert!(!rows.is_empty());
    assert_eq!(lines(&done), vec!["slow 9000 new"], "прежний поиск не прерван");

    // Строку поиска очистили: процесс прерван, а не дорабатывает впустую.
    search(3, "slow 2500 gone");
    sleep(Duration::from_millis(700));
    h.core.send(UiCommand::CancelSearch { request_id: SearchRequestId(3) });
    sleep(Duration::from_millis(2600));
    assert_eq!(lines(&done), vec!["slow 9000 new"], "отменённый поиск доработал");

    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
}
