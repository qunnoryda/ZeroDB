use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

fn dz(id: u64, title: &str) -> DzTrack {
    DzTrack {
        id,
        title: title.into(),
        artist: "Сеть".into(),
        album_title: Some("Альбом".into()),
        duration_s: 180,
        isrc: None,
        cover_small: None,
        cover_medium: Some("https://example.test/c.jpg".into()),
        cover_big: None,
        cover_xl: None,
    }
}

fn yt(id: usize, title: &str) -> YtTrack {
    YtTrack { video_id: format!("{id:011}"), title: title.into(), artist: "Сеть".into(), album: None, duration_s: 180, cover: None }
}

fn mix(id: &str, kind: StoredKind, items: Vec<StoredItem>) -> StoredMix {
    let lead = (0..items.len()).collect();
    StoredMix { id: id.into(), kind, items, lead }
}

#[test]
fn cache_round_trip_keeps_network_tracks() {
    let kinds = [
        MixKind::Daily,
        MixKind::Artist { name: "Кино".into() },
        MixKind::Track { title: "Песня".into(), artist: "Кино".into() },
        MixKind::Genre { name: "Rock".into() },
        MixKind::PartOfDay { part: DayPart::Morning },
        MixKind::PartOfDay { part: DayPart::Day },
        MixKind::PartOfDay { part: DayPart::Evening },
        MixKind::PartOfDay { part: DayPart::Night },
        MixKind::Discover,
        MixKind::Rewind,
    ];
    let items = vec![
        StoredItem::Record(7),
        StoredItem::Remote { track: dz(5, "Новая").into(), cover: Some("ключ".into()) },
        StoredItem::Remote { track: yt(5, "Похожая").into(), cover: None },
    ];
    let mixes: Vec<StoredMix> = kinds.iter().map(|k| mix("id", k.into(), items.clone())).collect();
    let set = MixSet { rules: RULES, day: 20_000, part: 2, at_ms: 5, tz: 180, net: true, mixes, basis: 9, shared: 7, part_shared: 0, part_at: 5 };
    let back: MixSet = serde_json::from_str(&serde_json::to_string(&set).unwrap()).unwrap();
    assert_eq!(back, set);
    assert_eq!(back.rules, RULES);
    assert_eq!(back.mixes.iter().map(|m| m.kind.kind()).collect::<Vec<_>>(), kinds);
}

#[test]
fn network_set_keeps_part_of_day_and_opened_mixes() {
    let rec = |i| vec![StoredItem::Record(i)];
    let old = [
        mix("daily", StoredKind::Daily, rec(1)),
        mix("evening", StoredKind::Evening, rec(2)),
        mix("a", StoredKind::Artist { name: "А".into() }, rec(3)),
        mix("gone", StoredKind::Rewind, rec(4)),
    ];
    let new = vec![
        mix("daily", StoredKind::Daily, rec(10)),
        mix("morning", StoredKind::Morning, rec(20)),
        mix("a", StoredKind::Artist { name: "А".into() }, rec(30)),
        mix("discover", StoredKind::Discover, rec(40)),
    ];
    let opened = "daily".to_owned();
    let out = merge(&old, new, &HashSet::from([&opened]));
    let got: Vec<(&str, i64)> = out
        .iter()
        .map(|m| (m.id.as_str(), if let StoredItem::Record(r) = m.items[0] { r } else { 0 }))
        .collect();
    assert_eq!(got, [("daily", 1), ("evening", 2), ("a", 30), ("discover", 40)]);
}

/// Каталог, где отвечают только исполнители из списка.
struct Catalog {
    fail: bool,
    /// YouTube Music отвечает.
    radio: bool,
    calls: AtomicUsize,
}

impl MixCatalog for Catalog {
    fn search_artist(&self, name: &str) -> Result<Vec<DzArtist>, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail || name == "Сбой" {
            return Err("нет сети".into());
        }
        let name = if name == "Опечатка" { "Опечатка Tribute" } else { name };
        Ok(vec![DzArtist { id: 1, name: name.into(), picture_big: None, picture_xl: None, nb_fan: None, nb_album: None }])
    }
    fn artist_top(&self, id: u64, limit: u32) -> Result<Vec<DzTrack>, String> {
        Ok((0..u64::from(limit)).map(|i| dz(id * 100 + i, &format!("{id}-{i}"))).collect())
    }
    fn artist_related(&self, _: u64, limit: u32) -> Result<Vec<DzArtist>, String> {
        let artist = |id| DzArtist { id, name: format!("А{id}"), picture_big: None, picture_xl: None, nb_fan: None, nb_album: None };
        Ok((2..2 + u64::from(limit)).map(artist).collect())
    }
    fn find_song(&self, query: &str) -> Result<Vec<YtTrack>, String> {
        if self.radio { Ok(vec![yt(1, query)]) } else { Err("не ответил".into()) }
    }
    fn song_radio(&self, _: &str) -> Result<Vec<YtTrack>, String> {
        Ok((2..30).map(|i| yt(i, &format!("Похожая {i}"))).collect())
    }
}

fn seeds(names: &[&str]) -> Vec<(String, String)> {
    names.iter().map(|n| (normalize(n), (*n).to_owned())).collect()
}

#[test]
fn catalog_answers_become_tracks() {
    let cat = Catalog { fail: false, radio: true, calls: AtomicUsize::new(0) };
    let net = fetch_artists(&cat, &seeds(&["Кино", "Опечатка", "Сбой"]), 1).unwrap();
    assert_eq!(net.len(), 1, "похожее имя — не тот исполнитель, сбой одного из трёх не мешает");
    let kino = &net["кино"];
    assert_eq!(kino.own.len(), OWN_TOP as usize);
    assert_eq!(kino.related.len(), RELATED_TAKE * RELATED_TOP as usize);
}

#[test]
fn dead_network_is_noticed_quickly() {
    let cat = Catalog { fail: true, radio: true, calls: AtomicUsize::new(0) };
    assert!(fetch_artists(&cat, &seeds(&["А", "Б", "В", "Г", "Д"]), 1).is_err());
    assert_eq!(cat.calls.load(Ordering::SeqCst), 2);
}

/// Хватает одного каталога: без YouTube Music — Deezer, без Deezer — радио песен.
#[test]
fn one_catalog_is_enough() {
    let song = |title: &str| Landmark {
        key: (title.to_lowercase(), "сеть".into()),
        title: title.into(),
        artist: "Сеть".into(),
        duration_ms: None,
        video: None,
    };
    let songs = [song("Раз"), song("Два")];
    let ask = |fail, radio| {
        let cat = Catalog { fail, radio, calls: AtomicUsize::new(0) };
        fetch_net(&cat, &SongRadios::default(), &seeds(&["А", "Б", "В"]), &songs, 1)
    };
    let both = ask(false, true).unwrap();
    assert_eq!((both.artists.len(), both.radios.len()), (3, 2));
    assert_eq!(both.radios[&songs[0].key].len(), 28);
    let deezer = ask(false, false).unwrap();
    assert_eq!((deezer.artists.len(), deezer.radios.len()), (3, 0));
    let radio = ask(true, true).unwrap();
    assert_eq!((radio.artists.len(), radio.radios.len()), (0, 2));
    assert!(ask(true, false).is_err());
}

/// Этот же набор разбирает телефон: `SharedStateTest.kt`.
#[test]
fn shared_set_is_the_same_as_on_the_phone() {
    let json = r#"{"day":20812,"mixes":[{"id":"song:кино:группа крови@20812","kind":["song","Группа крови","Кино"],"tracks":[{"provider":"adapter:zerodb-ytdlp/deezer","external_id":"12","title":"Группа крови","artist":"Кино","duration_ms":285000}],"lead":[0]}]}"#;
    let set: SharedSet = serde_json::from_str(json).unwrap();
    assert_eq!(serde_json::to_string(&set).unwrap(), json);
    let kind = StoredKind::decode(&set.mixes[0].kind).unwrap();
    assert_eq!(kind, StoredKind::Track { title: "Группа крови".into(), artist: "Кино".into() });
    let kinds = [StoredKind::Daily, StoredKind::Evening, StoredKind::Discover, StoredKind::Rewind, StoredKind::Genre { name: "Rock".into() }, kind];
    for k in kinds {
        assert_eq!(StoredKind::decode(&k.encode()), Some(k));
    }
    assert_eq!(StoredKind::Evening.encode(), ["part", "Evening"]);
    assert_eq!(StoredKind::decode(&["новое".into()]), None);
}

#[test]
fn unknown_tracks_leave_the_lead() {
    let items = [Some('а'), None, Some('в'), Some('г')];
    assert_eq!(keep_known(items.into_iter(), &[3, 1, 0]), (vec!['а', 'в', 'г'], vec![2, 0]));
}

#[test]
fn only_a_much_fuller_history_makes_the_set_again() {
    assert!(!fuller(0, None) && fuller(40, None), "набор прежней версии");
    assert!(!fuller(1_010, Some(1_000)) && fuller(1_020, Some(1_000)));
    assert!(!fuller(12, Some(10)) && fuller(15, Some(10)) && !fuller(10, Some(500)));
}
