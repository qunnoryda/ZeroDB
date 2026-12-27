use super::*;
use metadata::{DzTrack, YtTrack};

const NOW: i64 = 1_790_000_000_000;
const TZ: i32 = 180;

/// Слушатель для тестов: записи и прослушивания по одной строке.
#[derive(Default)]
struct World {
    rows: Vec<MixTrackRow>,
    listens: Vec<MixListen>,
}

impl World {
    fn song(&mut self, title: &str, artist: &str, genre: &str) -> RecordingId {
        let id = RecordingId(self.rows.len() as i64 + 1);
        self.rows.push(MixTrackRow {
            recording_id: id,
            title: title.into(),
            artist: artist.into(),
            album: String::new(),
            genre: genre.into(),
            duration_ms: Some(200_000),
            cover_key: None,
            favorite_at_ms: None,
            candidate_id: Some(CandidateId(id.0)),
            source: None,
        });
        id
    }

    fn heard_at(&mut self, id: RecordingId, at: i64, listened_ms: i64, completed: bool) {
        self.listens.push(MixListen { recording_id: id, played_at_ms: at, listened_ms, completed });
    }

    /// `n` дослушанных раз, начиная `days` дней назад, раз в сутки.
    fn heard(&mut self, id: RecordingId, n: usize, days: i64) {
        for i in 0..n as i64 {
            self.heard_at(id, NOW - (days + i) * DAY_MS - id.0 * 1000, 200_000, true);
        }
    }

    fn taste(&self) -> Taste {
        let mut listens = self.listens.clone();
        listens.sort_by_key(|l| -l.played_at_ms);
        Taste::new(NOW, TZ, &listens, self.rows.clone())
    }

    fn mixes(&self, net: Option<&Net>) -> Vec<Draft> {
        let t = self.taste();
        assemble(&t, &t.plan(), net, part_at(NOW, TZ))
    }

    /// `artists` исполнителей по `each` песен, каждая прослушана `n` раз.
    fn crowd(artists: usize, each: usize, n: usize) -> Self {
        let mut w = Self::default();
        for a in 0..artists {
            for s in 0..each {
                let id = w.song(&format!("Песня {a}-{s}"), &format!("Группа {a}"), if a % 2 == 0 { "Rock" } else { "Jazz" });
                w.heard(id, n, (a % 5) as i64);
            }
        }
        w
    }
}

fn dz(id: u64, title: &str, artist: &str) -> NetTrack {
    NetTrack::Deezer(DzTrack {
        id,
        title: title.into(),
        artist: artist.into(),
        album_title: None,
        duration_s: 200,
        isrc: None,
        cover_small: None,
        cover_medium: None,
        cover_big: None,
        cover_xl: None,
    })
}

fn yt(id: usize, title: &str, artist: &str, duration_s: u32) -> NetTrack {
    let (title, artist) = (title.into(), artist.into());
    NetTrack::YtMusic(YtTrack { video_id: format!("{id:011}"), title, artist, album: None, duration_s, cover: None })
}

/// Сеть, где у каждого исполнителя плана восемь похожих по пять треков.
fn network(t: &Taste) -> Net {
    let mut net = Net::default();
    for (n, (key, name)) in t.plan().seeds().into_iter().enumerate() {
        let base = n as u64 * 1000;
        let related = (0..40).map(|i| (dz(base + i, &format!("Новая {n}-{i}"), &format!("Похожая {n}-{}", i / 5)), 1.0));
        let own = (0..12).map(|i| (dz(base + 500 + i, &format!("Хит {n}-{i}"), &name), 1.0));
        net.artists.insert(key, SeedNet { own: own.collect(), related: related.collect() });
    }
    net
}

fn find<'a>(mixes: &'a [Draft], kind: fn(&MixKind) -> bool) -> Option<&'a Draft> {
    mixes.iter().find(|m| kind(&m.kind))
}

fn is_remote(p: &Pick) -> bool {
    matches!(p.item, Item::Remote(_))
}

fn per_artist(d: &Draft) -> usize {
    let mut n: HashMap<&str, usize> = HashMap::new();
    d.picks.iter().for_each(|p| *n.entry(&p.key.1).or_default() += 1);
    n.into_values().max().unwrap_or(0)
}

#[test]
fn main_artist_of_combined_names() {
    for (name, want) in [
        ("Кино, Алиса", "Кино"),
        ("Drake feat. Rihanna", "Drake"),
        ("Drake ft. Rihanna, Future", "Drake"),
        ("A (feat. B)", "A"),
        ("Tyler, The Creator", "Tyler, The Creator"),
        ("Tyler, The Creator feat. X", "Tyler, The Creator"),
        ("Earth, Wind & Fire", "Earth, Wind & Fire"),
        ("Simon & Garfunkel", "Simon & Garfunkel"),
        ("Кино - Topic", "Кино"),
        ("Daft Punk", "Daft Punk"),
        ("", ""),
    ] {
        assert_eq!(main_artist(name), want, "{name}");
    }
    assert_eq!(song_key("One (feat. X) [Live]", "A feat. X"), song_key("one [live]", "a"));
}

#[test]
fn too_little_history_gives_nothing() {
    let mut w = World::crowd(3, 3, 1);
    assert!(w.mixes(None).is_empty(), "девяти прослушиваний мало");
    // Короткие включения не в счёт.
    for i in 0..30 {
        w.heard_at(RecordingId(1), NOW - i * 1000, 5_000, false);
    }
    assert!(w.mixes(None).is_empty());
    assert!(World::default().mixes(None).is_empty());
}

#[test]
fn same_day_gives_the_same_mixes() {
    let w = World::crowd(12, 5, 3);
    let ids = |m: Vec<Draft>| -> Vec<(String, Vec<TrackKey>)> {
        m.into_iter().map(|d| (d.id, d.picks.into_iter().map(|p| p.key).collect())).collect()
    };
    let first = ids(w.mixes(None));
    assert!(!first.is_empty());
    assert_eq!(first, ids(w.mixes(None)));
}

#[test]
fn every_mix_keeps_the_rules() {
    let w = World::crowd(14, 6, 3);
    let t = w.taste();
    let net = network(&t);
    for net in [None, Some(&net)] {
        let mixes = w.mixes(net);
        assert!(mixes.len() >= 5, "{:?}", mixes.iter().map(|m| &m.id).collect::<Vec<_>>());
        for m in &mixes {
            assert!((MIN_LOCAL..=SIZE).contains(&m.picks.len()), "{}: {}", m.id, m.picks.len());
            if m.picks.iter().any(is_remote) {
                assert!(m.picks.len() >= MIN_NET, "{}", m.id);
            }
            let keys: HashSet<&TrackKey> = m.picks.iter().map(|p| &p.key).collect();
            assert_eq!(keys.len(), m.picks.len(), "повторы в {}", m.id);
            if !matches!(m.kind, MixKind::Artist { .. }) {
                assert!(per_artist(m) <= CAP, "{}", m.id);
                assert!(m.picks.windows(2).all(|p| p[0].key.1 != p[1].key.1), "подряд в {}", m.id);
            }
            let mut lead = m.lead();
            lead.sort_unstable();
            assert_eq!(lead, (0..m.picks.len()).collect::<Vec<_>>());
        }
        let ids: HashSet<&str> = mixes.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids.len(), mixes.len());
        for (i, a) in mixes.iter().enumerate() {
            for b in &mixes[i + 1..] {
                let common = a.picks.iter().filter(|p| b.picks.iter().any(|q| q.key == p.key)).count();
                assert!((common as f64) < SAME_SHARE * a.picks.len().min(b.picks.len()) as f64, "{} ≈ {}", a.id, b.id);
            }
        }
    }
}

#[test]
fn daily_is_mostly_familiar() {
    let w = World::crowd(12, 5, 3);
    let t = w.taste();
    let net = network(&t);
    let mixes = w.mixes(Some(&net));
    let daily = find(&mixes, |k| *k == MixKind::Daily).unwrap();
    assert_eq!(daily.picks.len(), SIZE);
    let new = daily.picks.iter().filter(|p| is_remote(p)).count();
    assert_eq!(new, 9, "30 % нового");
    // Без сети и без неигранного в фонотеке — только знакомое.
    let local = w.mixes(None);
    assert_eq!(find(&local, |k| *k == MixKind::Daily).unwrap().picks.len(), SIZE);
}

#[test]
fn recent_and_completed_listens_weigh_more() {
    let mut w = World::crowd(8, 3, 1);
    let recent = w.song("Недавняя", "X", "");
    let old = w.song("Давняя", "Y", "");
    let partial = w.song("Недослушанная", "Z", "");
    w.heard(recent, 3, 0);
    w.heard(old, 3, 45);
    for i in 0..3 {
        w.heard_at(partial, NOW - i * DAY_MS, 60_000, false);
    }
    let t = w.taste();
    let love = |id: RecordingId| t.love(t.songs.iter().find(|s| s.id == id).unwrap());
    assert!(love(recent) > love(partial) && love(partial) > love(old));
}

#[test]
fn skipped_and_silent_tracks_are_left_out() {
    let mut w = World::crowd(10, 3, 3);
    let bad = w.song("Пропуск", "Группа 0", "Rock");
    for i in 0..6 {
        w.heard_at(bad, NOW - i * DAY_MS, 12_000, false);
    }
    let silent = w.song("Без копии", "Группа 1", "Rock");
    w.rows.last_mut().unwrap().candidate_id = None;
    w.heard(silent, 9, 0);
    let mixes = w.mixes(None);
    assert!(!mixes.is_empty());
    for p in mixes.iter().flat_map(|m| &m.picks) {
        assert!(!matches!(p.item, Item::Record(id) if id == bad || id == silent), "{:?}", p.key);
    }
}

#[test]
fn copies_of_one_song_are_one_song() {
    let mut w = World::crowd(10, 3, 2);
    let net = w.song("Общая", "Дуэт, Гость", "");
    w.rows.last_mut().unwrap().source = Some("YouTube".into());
    let file = w.song("общая", "Дуэт", "");
    w.heard(net, 5, 0);
    let t = w.taste();
    let s = t.songs.iter().find(|s| s.key.0 == "общая").unwrap();
    assert_eq!((s.id, s.plays), (file, 5), "играет файл, прослушивания общие");
}

#[test]
fn artist_mixes_are_different_and_start_from_the_top() {
    let mut w = World::crowd(12, 5, 2);
    let mut star = Vec::new();
    for i in 0..10 {
        star.push(w.song(&format!("Звезда {i}"), "Звезда feat. Гость", "Pop"));
        w.heard(star[i], 5, 0);
    }
    let t = w.taste();
    let mixes = w.mixes(Some(&network(&t)));
    let names: Vec<&str> =
        mixes.iter().filter_map(|m| if let MixKind::Artist { name } = &m.kind { Some(name.as_str()) } else { None }).collect();
    assert_eq!(names[0], "Звезда");
    assert_eq!(names.len(), 3);
    assert_eq!(names.iter().collect::<HashSet<_>>().len(), 3);
    let m = find(&mixes, |k| matches!(k, MixKind::Artist { .. })).unwrap();
    let own = m.picks.iter().filter(|p| p.key.1 == "звезда").count();
    assert!((3..=OWN).contains(&own) && m.picks.len() > own, "{own}");
    assert!(m.picks.windows(2).all(|p| p[0].key.1 != p[1].key.1));
}

#[test]
fn track_mix_starts_with_the_seed_of_another_artist() {
    let mut w = World::crowd(12, 5, 4);
    let seed = w.song("Затравка", "Новичок", "Rock");
    w.rows.last_mut().unwrap().favorite_at_ms = Some(NOW - DAY_MS);
    for i in 0..6 {
        w.heard_at(seed, NOW - i * 3_600_000, 200_000, true);
    }
    let mixes = w.mixes(None);
    let m = find(&mixes, |k| matches!(k, MixKind::Track { .. })).unwrap();
    assert_eq!(m.kind, MixKind::Track { title: "Затравка".into(), artist: "Новичок".into() });
    assert!(matches!(m.picks[0].item, Item::Record(id) if id == seed));
    assert_eq!(m.lead()[0], 0);
    let by_artist: Vec<&str> =
        mixes.iter().filter_map(|m| if let MixKind::Artist { name } = &m.kind { Some(name.as_str()) } else { None }).collect();
    let by_track: Vec<&str> =
        mixes.iter().filter_map(|m| if let MixKind::Track { artist, .. } = &m.kind { Some(artist.as_str()) } else { None }).collect();
    assert!(by_track.iter().all(|a| !by_artist.contains(a)), "{by_track:?} {by_artist:?}");
}

#[test]
fn discover_has_only_unknown_tracks() {
    let mut w = World::crowd(12, 5, 3);
    // Эту «новинку» уже слушали, а эта просто лежит в фонотеке.
    let known = w.song("Новая 0-0", "Похожая 0-0", "");
    w.heard(known, 1, 3);
    w.song("Новая 0-5", "Похожая 0-1", "");
    let t = w.taste();
    let net = network(&t);
    let mixes = w.mixes(Some(&net));
    let m = find(&mixes, |k| *k == MixKind::Discover).unwrap();
    assert!(m.picks.iter().all(is_remote));
    assert!(m.picks.iter().all(|p| p.key.0 != "новая 0-0" && p.key.0 != "новая 0-5"));
    assert!(find(&w.mixes(None), |k| *k == MixKind::Discover).is_none(), "без сети открытий нет");
}

#[test]
fn short_network_answer_leaves_a_local_mix() {
    let w = World::crowd(4, 3, 3);
    let t = w.taste();
    let (key, _) = t.plan().seeds()[0].clone();
    let related = vec![(dz(1, "Новая", "Похожая"), 1.0), (dz(2, "Новая 2", "Похожая 2"), 1.0)];
    let net = Net { artists: HashMap::from([(key, SeedNet { own: Vec::new(), related })]), ..Default::default() };
    let mixes = w.mixes(Some(&net));
    assert!(!mixes.is_empty());
    assert!(mixes.iter().all(|m| !m.picks.iter().any(is_remote)), "меньше двадцати треков с сетью не бывает");
}

#[test]
fn genre_needs_enough_material() {
    let w = World::crowd(12, 5, 2);
    let genre = w.taste().plan().genre.unwrap();
    let mut t = w.taste();
    // Свежий материал того же жанра в фонотеке: микс не повторяет остальные.
    let mut lib = World::default();
    for i in 0..60 {
        lib.song(&format!("Запас {i}"), &format!("Другая {}", i / 3), &format!("{genre}; Прочее"));
    }
    for mut r in lib.rows {
        r.recording_id.0 += 1000;
        t.add(r);
    }
    let mixes = assemble(&t, &t.plan(), None, DayPart::Day);
    let m = find(&mixes, |k| matches!(k, MixKind::Genre { .. })).unwrap();
    assert!(m.picks.len() >= SIZE / 2);
    assert!(m.picks.iter().all(|p| t.songs[t.index[&p.key]].genre == genre));

    let mut few = World::crowd(12, 5, 2);
    few.rows.iter_mut().enumerate().for_each(|(i, r)| r.genre = if i < 5 { "Ska".into() } else { "Other".into() });
    assert!(find(&few.mixes(None), |k| matches!(k, MixKind::Genre { .. })).is_none());
    assert_eq!(first_genre("Other"), "");
}

#[test]
fn part_of_day_only_when_it_differs() {
    // Полночь по местному времени: от неё удобно отсчитывать часы.
    let midnight = local_day_start_ms(local_day(NOW, TZ), TZ);
    let build = |separate: bool| {
        let mut w = World::default();
        for a in 0..10 {
            for s in 0..4 {
                let id = w.song(&format!("П {a}-{s}"), &format!("И {a}"), "");
                for d in 1..6i64 {
                    // Утром — первые пять исполнителей, вечером — остальные; либо всё вперемешку.
                    let morning = if separate { a < 5 } else { (a + s + d) % 2 == 0 };
                    let hour = if morning { 8 } else { 20 };
                    w.heard_at(id, midnight - d * DAY_MS + hour * 3_600_000 + id.0 * 60_000, 200_000, true);
                }
            }
        }
        w
    };
    let get = |w: &World, part| {
        let t = w.taste();
        let mut b = Builder { t: &t, net: None, versions: HashSet::new(), used: HashMap::new(), out: Vec::new() };
        b.part(part);
        b.out.pop()
    };
    let w = build(true);
    let morning = get(&w, DayPart::Morning).expect("утро отличается");
    assert_eq!(morning.kind, MixKind::PartOfDay { part: DayPart::Morning });
    assert!(morning.picks.iter().all(|p| p.key.1.as_str() < "и 5"));
    assert!(get(&w, DayPart::Evening).unwrap().picks.iter().all(|p| p.key.1.as_str() >= "и 5"));
    assert!(get(&w, DayPart::Night).is_none(), "ночью не слушают");
    assert!(get(&build(false), DayPart::Morning).is_none(), "утро как весь день");
}

#[test]
fn rewind_is_old_and_frequent() {
    let mut w = World::crowd(10, 3, 3);
    let mut old = Vec::new();
    for i in 0..9 {
        let id = w.song(&format!("Старая {i}"), &format!("Прошлое {}", i / 3), "");
        w.heard(id, 4, 90);
        old.push(id);
    }
    let rare = w.song("Старая редкая", "Прошлое 9", "");
    w.heard(rare, 1, 90);
    let mixes = w.mixes(None);
    let m = find(&mixes, |k| *k == MixKind::Rewind).unwrap();
    assert_eq!(m.picks.len(), 9);
    assert!(m.picks.iter().all(|p| matches!(p.item, Item::Record(id) if old.contains(&id))));
    assert_eq!(mixes.last().unwrap().kind, MixKind::Rewind, "в конце списка");
}

#[test]
fn spread_uses_others_before_repeating() {
    let pick = |a: &str, i: usize| Pick { item: Item::Record(RecordingId(1)), key: (i.to_string(), a.into()), forms: Vec::new(), weight: 1.0 };
    for seed in 1..60 {
        // Ровно половина + 1 — одного исполнителя: порядок без повторов ещё возможен.
        let mut list: Vec<Pick> = (0..6).map(|i| pick("a", i)).collect();
        list.extend((0..3).map(|i| pick("b", i)));
        list.extend((0..2).map(|i| pick("c", i)));
        let out = spread(list, None, &Chance(seed.to_string()));
        assert_eq!(out.len(), 11);
        assert!(out.windows(2).all(|p| p[0].key.1 != p[1].key.1), "зерно {seed}");
    }
    let out = spread(vec![pick("a", 1), pick("b", 2)], Some("a".into()), &Chance("3".into()));
    assert_eq!(out[0].key.1, "b", "после затравки — другой исполнитель");
}

/// Микс исполнителя — он сам и похожие из каталога, а не всё, что играло рядом; первым идёт он. Песни,
/// которые каталог отдаёт под другим его именем, считаются его песнями.
#[test]
fn artist_mix_is_about_the_artist() {
    let w = World::crowd(8, 3, 4);
    let t = w.taste();
    let mut net = network(&t);
    for (key, _) in t.plan().artists {
        let n = net.artists.get_mut(&key).unwrap();
        n.own = (0..8).map(|i| (dz(9000 + i, &format!("Как другая {i}"), "Псевдоним"), 1.0)).collect();
    }
    let mixes = w.mixes(Some(&net));
    let mut seen = 0;
    for m in &mixes {
        let MixKind::Artist { name } = &m.kind else { continue };
        seen += 1;
        let key = normalize(name);
        assert_eq!(m.picks[0].key.1, key);
        let alias = normalize("Псевдоним");
        let own = m.picks.iter().filter(|p| p.key.1 == key || p.key.1 == alias).count();
        let near = m.picks.iter().filter(|p| !is_remote(p) && p.key.1 != key).count();
        assert!(own >= 5 && near <= NEIGHBOURS, "свои {own}, соседи {near}");
        assert_eq!(m.picks.len(), SIZE);
        let lead = m.lead();
        assert_eq!(lead[0], 0);
        assert!(is_remote(&m.picks[lead[1]]), "в подписи — похожие из каталога");
    }
    assert!(seen >= 1);
}

/// Ответ сети, где радио каждой песни плана — `list(номер песни)`.
fn radios(t: &Taste, list: impl Fn(usize) -> Vec<NetTrack>) -> Net {
    let songs = t.landmarks(&t.plan());
    Net { radios: songs.into_iter().enumerate().map(|(n, (_, l))| (l.key, list(n))).collect(), ..Default::default() }
}

fn title(p: &Pick) -> &str {
    if let Item::Remote(t) = &p.item { t.title() } else { "" }
}

#[test]
fn plan_asks_about_dear_songs_of_different_artists() {
    let w = World::crowd(14, 6, 3);
    let t = w.taste();
    let plan = t.plan();
    assert_eq!(plan.landmarks.len(), LANDMARKS);
    let artists: HashSet<&str> = plan.landmarks.iter().map(|i| t.songs[*i].key.1.as_str()).collect();
    assert_eq!(artists.len(), LANDMARKS);
    assert_eq!(plan.artist_songs.len(), plan.artists.len());
    for ((key, _), (of, songs)) in plan.artists.iter().zip(&plan.artist_songs) {
        assert!(key == of && songs.len() == ARTIST_RADIOS && songs.iter().all(|i| t.songs[*i].key.1 == *key));
    }
    let all = plan.radios();
    assert_eq!(all.iter().collect::<HashSet<_>>().len(), all.len());
}

/// Сумма советов: 41 / (41 + место), исполнители Deezer — с весом 0,3, итог в кубе.
#[test]
fn advice_adds_up() {
    let w = World::crowd(12, 5, 3);
    let t = w.taste();
    let plan = t.plan();
    let songs = plan.radios();
    let mut net = radios(&t, |n| match n {
        // Вторая версия той же песни в одном списке второго голоса не даёт.
        0 => vec![yt(1, "Общая", "А", 200), yt(2, "Одна", "Б", 200), yt(3, "Общая (Remastered)", "А", 200)],
        1 => vec![yt(4, "Другая", "В", 200), yt(5, "Общая - Remastered 2011", "А", 200)],
        _ => Vec::new(),
    });
    let artist = plan.seeds()[0].0.clone();
    net.artists.insert(artist.clone(), SeedNet { own: Vec::new(), related: vec![(dz(1, "Общая", "А"), 0.5)] });
    let b = Builder { t: &t, net: Some(&net), versions: HashSet::new(), used: HashMap::new(), out: Vec::new() };
    let sums: HashMap<String, f64> =
        b.advised(&songs, [artist.as_str()]).into_iter().map(|(t, w)| (t.title().to_owned(), w)).collect();
    assert_eq!(sums.len(), 3);
    let near = |a: f64, b: f64| (a - b).abs() < 1e-9;
    assert!(near(sums["Общая"], (1.0 + 41.0 / 42.0 + 0.15f64).powi(3)));
    assert!(near(sums["Одна"], (41.0f64 / 42.0).powi(3)) && near(sums["Другая"], 1.0));
}

#[test]
fn new_music_is_what_several_songs_lead_to() {
    let t = World::crowd(12, 5, 3).taste();
    let net = radios(&t, |n| {
        let own = (0..20).map(|i| yt(1000 * (n + 1) + i, &format!("Одиночка {n}-{i}"), &format!("Редкий {n}-{i}"), 200));
        own.chain((0..30).map(|i| yt(i, &format!("Общая {i}"), &format!("Общий {}", i / 2), 200))).collect()
    });
    let mixes = assemble(&t, &t.plan(), Some(&net), DayPart::Night);
    let m = find(&mixes, |k| *k == MixKind::Discover).unwrap();
    assert!(m.picks.iter().filter(|p| title(p).starts_with("Общая")).count() >= 15);
}

#[test]
fn song_mix_follows_the_radio_of_the_song() {
    let mut w = World::crowd(12, 5, 2);
    w.song("Новый лайк", "Новичок", "Rock");
    w.rows.last_mut().unwrap().favorite_at_ms = Some(NOW - DAY_MS);
    let t = w.taste();
    let mut net = network(&t);
    let list = (0..40).map(|i| yt(i, &format!("Похожая песня {i}"), &format!("Артист {}", i / 2), 200)).collect();
    net.radios.insert(song_key("Новый лайк", "Новичок"), list);
    let mixes = w.mixes(Some(&net));
    let m = find(&mixes, |k| matches!(k, MixKind::Track { title, .. } if title == "Новый лайк")).unwrap();
    assert_eq!(m.picks.len(), SIZE);
    assert!(m.picks.iter().filter(|p| title(p).starts_with("Похожая песня")).count() >= 15);
}

#[test]
fn unwanted_versions_and_known_songs_are_not_new() {
    let mut w = World::crowd(12, 5, 3);
    let known = w.song("Cubibibism", "Angel", "");
    w.heard(known, 1, 3);
    let bad = [
        ("Hit (カラオケ)", "X", 200),
        ("Song (Sped Up)", "Y", 200),
        ("Tune (Live at Home)", "Z", 200),
        ("きゅびずむ - Cubibibism", "Angel", 200),
        ("Cubibibism (Remastered)", "Angel", 200),
        ("Intro", "W", 20),
        ("Hour", "V", 3600),
        ("Надоела", "U", 200),
    ];
    let list = |_| -> Vec<NetTrack> {
        let good = (0..150).map(|i| yt(100 + i, &format!("Хорошая {i}"), &format!("Новый {}", i / 2), 200));
        bad.iter().enumerate().map(|(i, (t, a, s))| yt(i, t, a, *s)).chain(good).collect()
    };
    let shown = |w: &World| -> Vec<String> {
        let mut t = w.taste();
        t.unwanted = HashSet::from([song_key("Надоела", "U")]);
        let mixes = assemble(&t, &t.plan(), Some(&radios(&t, list)), DayPart::Night);
        assert!(find(&mixes, |k| *k == MixKind::Discover).is_some());
        mixes.iter().flat_map(|m| &m.picks).filter(|p| is_remote(p)).map(|p| title(p).to_owned()).collect()
    };
    let got = shown(&w);
    assert!(bad.iter().all(|b| !got.contains(&b.0.to_owned())), "{got:?}");
    // Слушает ускоренные сам — будут и такие, но не остальные.
    for i in 0..2 {
        let id = w.song(&format!("Своя {i} (sped up)"), "Быстрый", "");
        w.heard(id, 1, 1);
    }
    let got = shown(&w);
    assert!(got.contains(&"Song (Sped Up)".to_owned()) && !got.contains(&"Tune (Live at Home)".to_owned()));
}

#[test]
fn versions_of_one_song_do_not_meet_in_a_mix() {
    let mut w = World::crowd(8, 3, 3);
    for (i, t) in ["Хит", "Хит (Live)", "Хит - Remastered 2011", "Хит (slowed)"].iter().enumerate() {
        let id = w.song(t, "Звезда", "Rock");
        w.heard(id, 6, i as i64 % 2);
    }
    for m in w.mixes(None) {
        assert!(m.picks.iter().filter(|p| p.key.0.starts_with("хит")).count() <= 1, "{}", m.id);
    }
}

/// Те же данные разбирает телефон (`MixParityTest.kt`), и миксы у него выходят те же, трек в трек. После смены правил ожидаемое
/// записывает запуск с `UPDATE_PARITY=1`; файл потом скопировать в телефон.
#[test]
fn mixes_are_the_same_as_on_the_phone() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mix_parity.json");
    let mut json: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let text = |v: &serde_json::Value| v.as_str().unwrap().to_owned();
    let list = |v: &serde_json::Value| v.as_array().unwrap().clone();
    let start = json["start"].as_i64().unwrap();
    let mut w = World::default();
    for s in list(&json["songs"]) {
        w.song(&text(&s[0]), &text(&s[1]), "");
        w.rows.last_mut().unwrap().favorite_at_ms = s[2].as_i64();
    }
    for l in list(&json["listens"]) {
        w.heard_at(RecordingId(l[0].as_i64().unwrap() + 1), l[1].as_i64().unwrap(), l[2].as_i64().unwrap(), l[3].as_bool().unwrap());
    }
    w.listens.sort_by_key(|l| -l.played_at_ms);
    let mut t = Taste::new(start, json["tz"].as_i64().unwrap() as i32, &w.listens, w.rows);
    let forms = |v: &serde_json::Value| list(v).iter().flat_map(|s| song_forms(&text(&s[0]), &text(&s[1]))).collect();
    (t.disliked, t.unwanted) = (forms(&json["disliked"]), forms(&json["unwanted"]));
    let mut net = Net::default();
    let ranked = |v: &serde_json::Value, each: usize| -> Vec<(NetTrack, f64)> {
        let one = |(i, s): (usize, &serde_json::Value)| (dz(1, &text(&s[0]), &text(&s[1])), 1.0 / (1.0 + 0.15 * (i % each) as f64));
        list(v).iter().enumerate().map(one).collect()
    };
    for a in list(&json["artists"]) {
        net.artists.insert(song_key("", &text(&a[0])).1, SeedNet { own: ranked(&a[1], 99), related: ranked(&a[2], 5) });
    }
    for r in list(&json["radios"]) {
        let tracks = list(&r[2]).iter().map(|s| dz(1, &text(&s[0]), &text(&s[1]))).collect();
        net.radios.insert(song_key(&text(&r[0]), &text(&r[1])), tracks);
    }
    let near: Vec<u64> = list(&json["related"]["near"]).iter().map(|n| n.as_u64().unwrap()).collect();
    let sets = [None, Some(&net)].map(|net| {
        let drafts = assemble(&t, &t.plan(), net, DayPart::Evening);
        let one = |d: &Draft| {
            let picks: Vec<String> = d.picks.iter().map(|p| format!("{}|{}", p.key.0, p.key.1)).collect();
            serde_json::json!({ "id": d.id, "picks": picks, "lead": d.lead() })
        };
        drafts.iter().map(one).collect::<Vec<_>>()
    });
    let got = serde_json::json!({ "related": pick_related(json["related"]["day"].as_i64().unwrap(), &near, 8), "local": sets[0], "net": sets[1] });
    assert!(sets[1].len() >= 8, "{}", sets[1].len());
    if std::env::var_os("UPDATE_PARITY").is_some() {
        json["expected"] = got;
        std::fs::write(path, json.to_string()).unwrap();
    } else {
        assert_eq!(json["expected"], got);
    }
}
