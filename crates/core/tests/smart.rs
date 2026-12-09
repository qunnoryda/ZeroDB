//! Умные плейлисты: встроенные пресеты при первом открытии, сохранение, открытие и удаление (без аудио).

mod common;

use common::*;
use core_model::*;

fn list_rows(h: &Harness) -> Vec<SmartRow> {
    let e = wait_for(&h.rx, |e| matches!(e, CoreEvent::Smart(SmartEvent::List { .. })));
    let CoreEvent::Smart(SmartEvent::List { rows }) = e else { panic!("ожидали список") };
    rows
}

#[test]
fn presets_are_seeded_once_and_custom_playlist_roundtrips() {
    let tmp = tempfile::tempdir().unwrap();
    let h = start(&tmp.path().join("library.db"), &tmp.path().join("covers"), Options::default());

    h.core.send(UiCommand::Smart(SmartCommand::List));
    let rows = list_rows(&h);
    let names: Vec<&str> = rows.iter().map(|r| r.playlist.name.as_str()).collect();
    assert_eq!(names, ["Любимые (4★ и выше)", "Часто слушаю", "Давно не слушал", "Недавно добавленные"]);
    assert!(rows.iter().all(|r| r.track_count == 0), "в пустой фонотеке треков нет");

    // Новый плейлист: имя обрезается, uid назначает ядро.
    let draft = SmartPlaylist {
        uid: String::new(),
        name: "  Тест  ".into(),
        rules: vec![SmartRule::MinRating(3), SmartRule::YearRange { from: Some(2000), to: None }],
        match_all: false,
        sort: SmartSort::Year,
        limit: Some(20),
    };
    h.core.send(UiCommand::Smart(SmartCommand::Save { playlist: draft }));
    let CoreEvent::Smart(SmartEvent::Saved { uid }) =
        wait_for(&h.rx, |e| matches!(e, CoreEvent::Smart(SmartEvent::Saved { .. })))
    else {
        panic!("ожидали сохранение")
    };
    assert_eq!(uid.len(), 16);
    let rows = list_rows(&h);
    assert_eq!(rows.len(), 5);
    let saved = rows.iter().find(|r| r.playlist.uid == uid).expect("новый плейлист в списке");
    assert_eq!(saved.playlist.name, "Тест");
    assert!(!saved.playlist.match_all);
    assert_eq!(saved.playlist.limit, Some(20));

    // Открытие: определение возвращается как сохранено, треков нет.
    h.core.send(UiCommand::Smart(SmartCommand::Open { uid: uid.clone() }));
    let e = wait_for(&h.rx, |e| matches!(e, CoreEvent::Smart(SmartEvent::Detail { .. })));
    let CoreEvent::Smart(SmartEvent::Detail { playlist, tracks }) = e else { panic!() };
    assert_eq!(playlist.rules.len(), 2);
    assert!(tracks.is_empty());

    // Пустое название отклоняется с ошибкой.
    h.core.send(UiCommand::Smart(SmartCommand::Save {
        playlist: SmartPlaylist { uid: uid.clone(), name: "   ".into(), ..playlist.clone() },
    }));
    wait_for(&h.rx, |e| matches!(e, CoreEvent::Error { message } if message.contains("название")));

    // Удаление убирает строку из списка.
    h.core.send(UiCommand::Smart(SmartCommand::Delete { uid: uid.clone() }));
    wait_for(&h.rx, |e| matches!(e, CoreEvent::Smart(SmartEvent::Deleted { uid: u }) if *u == uid));
    assert_eq!(list_rows(&h).len(), 4);

    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
}

#[test]
fn presets_are_not_recreated_when_key_exists() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("library.db");
    // Пользователь удалил все встроенные плейлисты: ключ есть, значит пресеты не возвращаем.
    let h = start(&db, &tmp.path().join("covers"), Options::default());
    h.core.send(UiCommand::Smart(SmartCommand::List));
    for row in list_rows(&h) {
        h.core.send(UiCommand::Smart(SmartCommand::Delete { uid: row.playlist.uid }));
    }
    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();

    let h = start(&db, &tmp.path().join("covers"), Options::default());
    h.core.send(UiCommand::Smart(SmartCommand::List));
    assert!(list_rows(&h).is_empty());
    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
}
