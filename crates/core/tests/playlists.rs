//! Плейлисты и импорт через актор ядра (без сети: `metadata.online = 0`).
//! Фонотека заполняется прямо в БД с несуществующей папкой: сканирование при старте падает на ней
//! и ничего не удаляет.

mod common;

use std::fmt::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

use common::*;
use core_model::*;
use storage::Db;

const LIBRARY: usize = 3000;

fn fill_library(db_path: &Path, root: &Path) {
    let mut db = Db::open(db_path).unwrap();
    let root_s = root.to_string_lossy().into_owned();
    db.add_root(&root_s).unwrap();
    let tracks: Vec<ScannedTrack> = (0..LIBRARY)
        .map(|i| ScannedTrack {
            path: root.join(format!("t{i}.mp3")).to_string_lossy().into_owned(),
            size_bytes: 1000,
            mtime_ms: 1,
            title: format!("Song {i} Word{}", i % 97),
            artist: format!("Artist {}", i % 300),
            album: format!("Album {}", i % 50),
            duration_ms: Some(180_000 + i as u32),
            isrc: (i % 10 == 0).then(|| format!("USXX1{i:06}")),
            ..Default::default()
        })
        .collect();
    db.upsert_local_tracks(&root_s, &tracks).unwrap();
    db.set_setting("metadata.online", "0").unwrap();
}

/// 500 строк: 0..300 — точные копии треков фонотеки, 300..400 — названия с опечаткой, 400..500 — чужие.
fn titled(db_path: &Path, title: &str) -> RecordingId {
    let db = Db::open(db_path).unwrap();
    db.list_tracks(0, LIBRARY as u32).unwrap().into_iter().find(|r| r.title == title).unwrap().recording_id
}

fn write_csv(path: &Path) {
    let mut csv = String::from("Track Name,Artist Name(s),Album Name,Duration (ms),ISRC\n");
    for i in 0..500usize {
        let (title, artist, isrc) = match i {
            0..300 => (format!("Song {i} Word{}", i % 97), format!("Artist {}", i % 300), if i % 10 == 0 { format!("USXX1{i:06}") } else { String::new() }),
            300..400 => (format!("Sonng {i} Wurd{}", i % 97), format!("Artist {}", i % 300), String::new()),
            _ => (format!("Zzyzx Qwerty {i}"), format!("Nobody {i}"), String::new()),
        };
        writeln!(csv, "\"{title}\",\"{artist}\",Album,{},{isrc}", 180_000 + i).unwrap();
    }
    std::fs::write(path, csv).unwrap();
}

fn wait_long(rx: &std::sync::mpsc::Receiver<CoreEvent>, mut pred: impl FnMut(&CoreEvent) -> bool) -> CoreEvent {
    let start = Instant::now();
    loop {
        let left = Duration::from_secs(120).saturating_sub(start.elapsed());
        let e = rx.recv_timeout(left).expect("событие не пришло");
        if pred(&e) {
            return e;
        }
    }
}

fn import(h: &Harness, csv: &Path) -> ImportReport {
    h.core.send(UiCommand::Playlist(PlaylistCommand::ImportFile { path: csv.to_string_lossy().into_owned(), name: None }));
    let mut progress_events = 0;
    let t0 = Instant::now();
    let e = wait_long(&h.rx, |e| match e {
        CoreEvent::Playlist(PlaylistEvent::ImportStarted { .. }) => {
            println!("  ImportStarted через {:?}", t0.elapsed());
            false
        }
        CoreEvent::Playlist(PlaylistEvent::ImportProgress { processed, .. }) => {
            println!("  прогресс {processed} через {:?}", t0.elapsed());
            progress_events += 1;
            false
        }
        CoreEvent::Playlist(PlaylistEvent::ImportFinished { .. } | PlaylistEvent::ImportFailed { .. }) => {
            println!("  готово через {:?}", t0.elapsed());
            true
        }
        _ => false,
    });
    assert!(progress_events >= 1, "нет прогресса");
    match e {
        CoreEvent::Playlist(PlaylistEvent::ImportFinished { report, .. }) => report,
        other => panic!("импорт не удался: {other:?}"),
    }
}

fn row_update(h: &Harness) -> ImportReportRow {
    match wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::ReportRowUpdated { .. }))) {
        CoreEvent::Playlist(PlaylistEvent::ReportRowUpdated { row, .. }) => *row,
        _ => unreachable!(),
    }
}

#[test]
fn import_500_lines_with_report_and_user_decisions() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("library.db");
    fill_library(&db_path, &dir.path().join("missing-root"));
    let csv = dir.path().join("Мой плейлист.csv");
    write_csv(&csv);
    let h = start(&db_path, &dir.path().join("covers"), Options::default());

    let started = Instant::now();
    let report = import(&h, &csv);
    let elapsed = started.elapsed();
    println!(
        "импорт 500 строк: {elapsed:?}; найдено {}, проверить {}, не найдено {}",
        report.found, report.doubtful, report.not_found
    );
    assert_eq!(report.total, 500);
    assert_eq!(report.rows.len(), 500);
    assert_eq!(report.playlist_name, "Мой плейлист");
    assert_eq!(report.format, PlaylistImportFormat::Csv);
    assert_eq!(report.found + report.doubtful + report.not_found, 500);
    assert!(report.found >= 300, "точные копии должны найтись: {}", report.found);
    assert!(report.not_found >= 100, "чужие треки не должны найтись: {}", report.not_found);
    // Строки идут в порядке файла; ISRC узнан.
    assert_eq!(report.rows[0].line.line_no, 1);
    assert_eq!(report.rows[0].method, MatchMethod::Isrc);
    assert!(report.rows[0].matched.as_ref().is_some_and(|m| m.title == "Song 0 Word0"));
    let unknown = &report.rows[450];
    assert_eq!(unknown.status, MatchStatus::NotFound);
    assert!(unknown.matched.is_none());

    // Плейлист в списке; строки «только метаданные» не играются.
    h.core.send(UiCommand::Playlist(PlaylistCommand::Open { playlist_id: report.playlist_id }));
    let detail = wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::Detail { .. })));
    let CoreEvent::Playlist(PlaylistEvent::Detail { playlist, items }) = detail else { unreachable!() };
    assert_eq!(playlist.track_count, 500);
    assert_eq!(playlist.kind, PlaylistKind::Imported);
    assert_eq!(playlist.not_found_count, report.not_found);
    assert_eq!(items[450].badge, AvailabilityBadge::MetadataOnly);
    // Импорт открывается просмотром: в фонотеку — только по «Добавить в фонотеку».
    assert!(playlist.preview, "после импорта файла — просмотр");
    h.core.send(UiCommand::Playlist(PlaylistCommand::KeepPreview { playlist_id: report.playlist_id }));
    let kept = wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::Created { .. })));
    let CoreEvent::Playlist(PlaylistEvent::Created { playlist_id: kept }) = kept else { unreachable!() };
    assert_eq!(kept, report.playlist_id);

    // Отклонить найденное, подтвердить сомнительное (если есть).
    let rejected = report.rows[5].item_id;
    h.core.send(UiCommand::Playlist(PlaylistCommand::RejectMatch { item_id: rejected }));
    let row = row_update(&h);
    assert_eq!(row.status, MatchStatus::NotFound);
    let doubtful = report.rows.iter().find(|r| r.status == MatchStatus::Doubtful).map(|r| r.item_id);
    if let Some(item_id) = doubtful {
        h.core.send(UiCommand::Playlist(PlaylistCommand::ConfirmMatch { item_id }));
        assert_eq!(row_update(&h).status, MatchStatus::Confirmed);
    }
    // Выбрать вручную запись для чужой строки.
    let chosen = titled(&db_path, "Song 7 Word7");
    h.core.send(UiCommand::Playlist(PlaylistCommand::ChooseMatch {
        item_id: report.rows[450].item_id,
        recording_id: chosen,
        candidate_id: None,
    }));
    let row = row_update(&h);
    assert_eq!(row.status, MatchStatus::Confirmed);
    assert_eq!(row.method, MatchMethod::Manual);

    // Повторный импорт того же файла: решения пользователя не пересчитываются.
    let again = import(&h, &csv);
    assert_ne!(again.playlist_id, report.playlist_id);
    assert_eq!(again.rows[5].status, MatchStatus::NotFound);
    assert_eq!(again.rows[450].status, MatchStatus::Confirmed);
    assert!(again.rows[450].matched.as_ref().is_some_and(|m| m.recording_id == chosen));
    if let Some(item_id) = doubtful {
        let index = report.rows.iter().position(|r| r.item_id == item_id).unwrap();
        assert_eq!(again.rows[index].status, MatchStatus::Confirmed);
    }

    // Сохранённый отчёт открывается снова.
    h.core.send(UiCommand::Playlist(PlaylistCommand::GetImportReport { playlist_id: report.playlist_id }));
    let saved = wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::Report { .. })));
    let CoreEvent::Playlist(PlaylistEvent::Report { report: saved }) = saved else { unreachable!() };
    assert_eq!(saved.total, 500);
    assert_eq!(saved.rows[5].status, MatchStatus::NotFound);

    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
}

#[test]
fn manual_playlist_crud_and_play() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("library.db");
    fill_library(&db_path, &dir.path().join("missing-root"));
    let h = start(&db_path, &dir.path().join("covers"), Options::default());
    let a = titled(&db_path, "Song 1 Word1");
    let b = titled(&db_path, "Song 2 Word2");

    h.core.send(UiCommand::Playlist(PlaylistCommand::Create { name: "  ".into(), recordings: vec![(a, None), (b, None)] }));
    let created = wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::Created { .. })));
    let CoreEvent::Playlist(PlaylistEvent::Created { playlist_id }) = created else { unreachable!() };
    let list = wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::List { .. })));
    let CoreEvent::Playlist(PlaylistEvent::List { rows }) = list else { unreachable!() };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name, "Новый плейлист");
    assert_eq!(rows[0].track_count, 2);

    h.core.send(UiCommand::Playlist(PlaylistCommand::Open { playlist_id }));
    let CoreEvent::Playlist(PlaylistEvent::Detail { items, .. }) =
        wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::Detail { .. })))
    else {
        unreachable!()
    };
    h.core.send(UiCommand::Playlist(PlaylistCommand::MoveItem { playlist_id, item_id: items[1].item_id, new_index: 0 }));
    let CoreEvent::Playlist(PlaylistEvent::Detail { items, .. }) =
        wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::Detail { .. })))
    else {
        unreachable!()
    };
    assert_eq!(items[0].recording_id, b);

    h.core.send(UiCommand::Playlist(PlaylistCommand::Rename { playlist_id, name: "Вечер".into() }));
    let CoreEvent::Playlist(PlaylistEvent::List { rows }) =
        wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::List { .. })))
    else {
        unreachable!()
    };
    assert_eq!(rows[0].name, "Вечер");

    let m3u = dir.path().join("Вечер.m3u8");
    h.core.send(UiCommand::Playlist(PlaylistCommand::ExportM3u { playlist_id, path: m3u.to_string_lossy().into_owned() }));
    let CoreEvent::Playlist(PlaylistEvent::Exported { written, skipped, .. }) =
        wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::Exported { .. })))
    else {
        unreachable!()
    };
    assert_eq!((written, skipped), (2, 0));
    let text = std::fs::read_to_string(&m3u).unwrap();
    assert!(text.starts_with("#EXTM3U\n#PLAYLIST:Вечер\n"), "{text}");
    let (p2, p1) = (text.find("t2.mp3").unwrap(), text.find("t1.mp3").unwrap());
    assert!(p2 < p1, "порядок плейлиста сохраняется: {text}");
    assert!(text.contains("#EXTINF:181,Artist 2 - Song 2 Word2\n"), "{text}");

    h.core.send(UiCommand::Playlist(PlaylistCommand::Play { playlist_id, start_item: None, shuffle: false }));
    let queue = wait_for(&h.rx, |e| {
        matches!(e, CoreEvent::QueueDelta { ops, .. } if ops.iter().any(|op| matches!(op, QueueDeltaOp::Reset(r) if r.len() == 2)))
    });
    let CoreEvent::QueueDelta { ops, .. } = queue else { unreachable!() };
    let QueueDeltaOp::Reset(rows) = ops.into_iter().find(|op| matches!(op, QueueDeltaOp::Reset(_))).unwrap() else {
        unreachable!()
    };
    assert_eq!(rows[0].recording_id, b);

    h.core.send(UiCommand::Playlist(PlaylistCommand::Delete { playlist_id }));
    wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::Deleted { .. })));
    let CoreEvent::Playlist(PlaylistEvent::List { rows }) =
        wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::List { .. })))
    else {
        unreachable!()
    };
    assert!(rows.is_empty());

    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
}

/// «Играть» продолжает с трека, на котором плейлист остановился; без явного элемента и без перемешивания.
#[test]
fn play_resumes_from_last_track_of_playlist() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("library.db");
    fill_library(&db_path, &dir.path().join("missing-root"));
    let h = start(&db_path, &dir.path().join("covers"), Options::default());
    let recs = [titled(&db_path, "Song 0 Word0"), titled(&db_path, "Song 1 Word1"), titled(&db_path, "Song 2 Word2")];

    h.core.send(UiCommand::Playlist(PlaylistCommand::Create {
        name: "Резюме".into(),
        recordings: recs.iter().map(|r| (*r, None)).collect(),
    }));
    let CoreEvent::Playlist(PlaylistEvent::Created { playlist_id }) =
        wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::Created { .. })))
    else {
        unreachable!()
    };
    wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::List { .. })));

    h.core.send(UiCommand::Playlist(PlaylistCommand::Open { playlist_id }));
    let CoreEvent::Playlist(PlaylistEvent::Detail { items, .. }) =
        wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::Detail { .. })))
    else {
        unreachable!()
    };
    let second = items[1].item_id;
    let key = format!("playlist.resume.{}", playlist_id.0);
    let saved = || Db::open(&db_path).unwrap().get_setting(&key).unwrap();

    // Играем со второго трека: очередь собрана из плейлиста, ключ запоминает второй элемент.
    h.core.send(UiCommand::Playlist(PlaylistCommand::Play { playlist_id, start_item: Some(second), shuffle: false }));
    wait_for(&h.rx, |e| matches!(e, CoreEvent::QueueDelta { ops, .. } if ops.iter().any(|op| matches!(op, QueueDeltaOp::Reset(r) if r.len() == 3))));
    // Barrier: Open обрабатывается после Play, значит к его ответу все события Play уже пришли.
    h.core.send(UiCommand::Playlist(PlaylistCommand::Open { playlist_id }));
    wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::Detail { .. })));
    assert_eq!(saved().as_deref(), Some(second.0.to_string().as_str()));

    // Play без элемента: должен начаться со второго трека, а не с первого.
    h.core.send(UiCommand::Playlist(PlaylistCommand::Play { playlist_id, start_item: None, shuffle: false }));
    wait_for(&h.rx, |e| matches!(e, CoreEvent::QueueDelta { ops, .. } if ops.iter().any(|op| matches!(op, QueueDeltaOp::Reset(r) if r.len() == 3))));
    h.core.send(UiCommand::Playlist(PlaylistCommand::Open { playlist_id }));
    wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::Detail { .. })));
    assert_eq!(saved().as_deref(), Some(second.0.to_string().as_str()));

    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
}

#[test]
fn download_all_counts_local_rows_as_already() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("library.db");
    fill_library(&db_path, &dir.path().join("missing-root"));
    let h = start(&db_path, &dir.path().join("covers"), Options::default());
    let a = titled(&db_path, "Song 1 Word1");
    let b = titled(&db_path, "Song 2 Word2");

    h.core.send(UiCommand::Playlist(PlaylistCommand::Create { name: "Офлайн".into(), recordings: vec![(a, None), (b, None)] }));
    let CoreEvent::Playlist(PlaylistEvent::Created { playlist_id }) =
        wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::Created { .. })))
    else {
        unreachable!()
    };
    wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::List { .. })));

    h.core.send(UiCommand::Playlist(PlaylistCommand::DownloadAll { playlist_id }));
    let CoreEvent::Playlist(PlaylistEvent::DownloadAllQueued { queued, already, .. }) =
        wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::DownloadAllQueued { .. })))
    else {
        unreachable!()
    };
    assert_eq!((queued, already), (0, 2));

    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
}

/// Строка без копии и не из файла (пришла с телефона): «Найти» показывает варианты, выбор даёт ей копию.
#[test]
fn item_without_copy_and_import_line_can_be_matched() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("library.db");
    fill_library(&db_path, &dir.path().join("missing-root"));
    let lonely = Db::open(&db_path)
        .unwrap()
        .insert_placeholder_recording("Song 2 Word2", "Artist 2", "", Some(181_000), None, PlaylistImportFormat::Json)
        .unwrap();
    let h = start(&db_path, &dir.path().join("covers"), Options::default());
    let local = titled(&db_path, "Song 1 Word1");
    h.core.send(UiCommand::Playlist(PlaylistCommand::Create { name: "P".into(), recordings: vec![(local, None), (lonely, None)] }));
    let created = wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::Created { .. })));
    let CoreEvent::Playlist(PlaylistEvent::Created { playlist_id }) = created else { unreachable!() };

    h.core.send(UiCommand::Playlist(PlaylistCommand::GetImportReport { playlist_id }));
    let CoreEvent::Playlist(PlaylistEvent::Report { report }) =
        wait_for(&h.rx, |e| matches!(e, CoreEvent::Playlist(PlaylistEvent::Report { .. })))
    else {
        unreachable!()
    };
    assert_eq!((report.total, report.found, report.not_found), (2, 1, 1));
    let row = report.rows.iter().find(|r| r.status == MatchStatus::NotFound).unwrap();
    assert_eq!((row.line.title.as_str(), row.line.artist.as_str()), ("Song 2 Word2", "Artist 2"));

    h.core.send(UiCommand::Playlist(PlaylistCommand::FindMatches { item_id: row.item_id }));
    let CoreEvent::Playlist(PlaylistEvent::MatchOptions { rows, .. }) = wait_for(&h.rx, |e| {
        matches!(e, CoreEvent::Playlist(PlaylistEvent::MatchOptions { rows, .. }) if rows.iter().any(|r| r.preferred_candidate_id.is_some()))
    }) else {
        unreachable!()
    };
    let option = rows.iter().find(|r| r.preferred_candidate_id.is_some()).unwrap();
    h.core.send(UiCommand::Playlist(PlaylistCommand::ChooseMatch {
        item_id: row.item_id,
        recording_id: option.recording_id,
        candidate_id: option.preferred_candidate_id,
    }));
    let updated = row_update(&h);
    assert_eq!(updated.status, MatchStatus::Confirmed);
    assert!(updated.matched.unwrap().candidate_id.is_some());

    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
}
