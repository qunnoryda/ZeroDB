use super::*;

const NOW: i64 = 1_000 * DAY_MS;

fn cand(id: i64, artist: &str) -> Cand {
    Cand::new(&format!("Песня {id}"), artist, Some(180_000), Item::Record(RecordingId(id), None))
}

fn sounding(id: i64, artist: &str, energy: f32) -> Cand {
    Cand { energy: Some(energy), ..cand(id, artist) }
}

fn known(c: Cand) -> Cand {
    Cand { known: true, ..c }
}

fn many(from: i64, n: i64, artist: &str, f: impl Fn(Cand) -> Cand) -> Vec<Cand> {
    (from..from + n).map(|i| f(cand(i, &format!("{artist} {i}")))).collect()
}

fn taste(names: &[&str]) -> WaveTaste {
    let songs: Vec<Landmark> = names.iter().map(|n| cand(1, n).landmark()).collect();
    WaveTaste::new([], songs.iter().map(|s| &s.key), NOW).with_songs([], &songs, NOW)
}

fn familiar(f: WaveFamiliarity) -> WaveSettings {
    WaveSettings { familiarity: Some(f), ..Default::default() }
}

fn picker(seed: u64) -> Picker {
    Picker::new(Rng::new(seed), Profile::default())
}

fn signal(p: &mut Picker, signal: Signal, c: &Cand) {
    p.signal(&c.reaction(NOW, Some(signal), None), c);
}

fn choose(p: &mut Picker, pool: &[Cand], s: &WaveSettings, count: usize) -> Vec<Cand> {
    p.choose(pool, &WaveTaste::default(), s, |_| false, &[], count)
}

fn artists(list: &[Cand]) -> Vec<&str> {
    list.iter().map(|c| c.artist.as_str()).collect()
}

#[test]
fn energy_follows_loudness_and_tempo() {
    let e = |gain, bpm| energy(DzSound { gain, bpm });
    assert_eq!(e(0.0, 0.0), None, "ноль — «не знаю»");
    assert!(e(-6.0, 0.0) > e(-12.0, 0.0));
    assert!(e(-9.0, 160.0) > e(-9.0, 70.0));
    assert_eq!(e(0.0, 115.0), Some(0.5));
    assert_eq!((e(-14.0, 70.0), e(-6.0, 160.0)), (Some(0.0), Some(1.0)));
}

#[test]
fn wish_is_the_average_of_activity_and_mood() {
    assert_eq!(wish(&familiar(WaveFamiliarity::Popular)), None);
    let mut s = WaveSettings { mood: Some(WaveMood::Calm), ..Default::default() };
    assert_eq!(wish(&s), Some(0.2));
    s.activity = Some(WaveActivity::Sport);
    assert!((wish(&s).unwrap() - 0.6).abs() < 1e-6);
}

#[test]
fn leaving_a_track_tells_how_it_was_taken() {
    assert_eq!(left_signal(true, 0, 0), Some(Signal::Finish));
    assert_eq!(left_signal(false, 5_000, 200_000), Some(Signal::Skip));
    assert_eq!(left_signal(false, 160_000, 200_000), Some(Signal::Finish));
    assert_eq!(left_signal(false, 100_000, 200_000), None);
    assert_eq!(left_signal(false, 5_000, 0), Some(Signal::Skip));
    assert_eq!(left_signal(false, 60_000, 0), None);
}

#[test]
fn recent_plays_and_favorites_weigh_more() {
    let (old, new) = (song_key("старая", "Старый"), song_key("новая", "Новый feat. Гость"));
    let t = WaveTaste::new([(&old, NOW - 90 * DAY_MS), (&new, NOW - DAY_MS)], [], NOW);
    assert_eq!(t.artists["новый"], 1.0);
    assert!(t.artists["старый"] < 0.2);
    assert!(t.lately.contains(&new) && !t.lately.contains(&old) && t.just_now.is_empty());
    let unknown = song_key("x", UNKNOWN_ARTIST);
    let t = WaveTaste::new([(&new, NOW), (&unknown, NOW)], [&old], NOW);
    assert_eq!((t.artists["старый"], t.artists["новый"], t.artists.len()), (1.0, 0.5, 2));
    assert!(t.just_now.contains(&new));
}

fn draw(p: &mut Picker, t: &WaveTaste, count: usize) -> Vec<String> {
    let mut rng = Rng::new(9);
    let mut got: Vec<String> = p.lots(t, count).draw(None, |_| None, &mut rng).into_iter().map(|s| s.artist).collect();
    got.sort();
    got
}

#[test]
fn landmarks_are_songs_of_different_artists() {
    let mut songs = vec![cand(1, "А").landmark(), cand(2, "А").landmark(), cand(3, "Б").landmark(), cand(4, "В").landmark()];
    songs.push(cand(5, UNKNOWN_ARTIST).landmark());
    let t = WaveTaste::default().with_songs([], &songs, NOW);
    assert_eq!(draw(&mut picker(9), &t, 10), ["А", "Б", "В"]);
    assert_eq!(draw(&mut picker(9), &t, 2).len(), 2);
    assert!(draw(&mut picker(9), &WaveTaste::default(), 5).is_empty());

    // Вокруг каждой песни ищем один раз, а когда поискали вокруг всех — начинается новый круг.
    let mut p = picker(1);
    p.looked_around(&songs[..3]);
    assert_eq!(draw(&mut p, &t, 5), ["В"]);
    p.looked_around(&songs[3..]);
    assert_eq!(draw(&mut p, &t, 5).len(), 3);
}

#[test]
fn a_welcome_find_becomes_the_next_landmark() {
    let t = taste(&["А", "Б"]);
    let mut p = picker(10);
    signal(&mut p, Signal::Finish, &known(cand(1, "Свой")));
    assert!(!p.found_something(), "знакомое — не находка");
    signal(&mut p, Signal::Like, &cand(2, "Находка"));
    assert!(p.found_something());
    let lots = p.lots(&t, 2);
    let got = lots.draw(None, |_| None, &mut Rng::new(1));
    assert_eq!((got[0].artist.as_str(), got.len()), ("Находка", 2));
    assert!(!p.found_something());
    // Отвергнутый исполнитель ориентиром не станет.
    signal(&mut p, Signal::Dislike, &cand(3, "А"));
    assert_eq!(draw(&mut p, &t, 5), ["Б"]);
}

#[test]
fn a_mood_starts_from_songs_that_sound_like_it() {
    let t = taste(&["Тихий 1", "Тихий 2", "Громкий 1", "Громкий 2", "Громкий 3", "Громкий 4"]);
    let sound = |k: &TrackKey| Some(if k.1.starts_with("тихий") { 0.02 } else { 0.98 });
    let quiet = |seed: &u64| {
        let got = picker(3).lots(&t, 2).draw(Some(0.0), sound, &mut Rng::new(*seed));
        got.iter().all(|s| s.artist.starts_with("Тихий"))
    };
    // Жребий: громкая песня изредка возможна.
    assert!((1..=100).filter(quiet).count() >= 85);
}

#[test]
fn songs_played_at_this_hour_and_liked_weigh_more() {
    let songs: Vec<Landmark> = ["Сейчас", "Ночью", "Любимый", "На повторе"].iter().map(|a| cand(1, a).landmark()).collect();
    let mut plays = vec![(&songs[0], NOW - 2 * DAY_MS), (&songs[1], NOW - 2 * DAY_MS + 12 * 3_600_000)];
    plays.extend((0..16).map(|i| (&songs[3], NOW - i * 60_000)));
    let t = WaveTaste::default().with_songs(plays, [&songs[2]], NOW);
    let w = |i: usize| t.weights[&songs[i].key];
    assert!(w(0) > w(1));
    assert_eq!(w(3), 1.0);
    assert!(w(2) > 0.15 && w(0) > 0.15, "повтор не заглушает остальных");
}

fn advised(c: Cand, by: &[(&str, f32)]) -> Cand {
    Cand { sources: by.iter().map(|(s, near)| (Source::Song(((*s).into(), "x".into())), *near)).collect(), ..c }
}

#[test]
fn what_several_landmarks_advise_comes_first() {
    let mut pool = many(1, 20, "Один", |c| advised(c, &[("a", 1.0)]));
    pool.extend(many(21, 4, "Многие", |c| advised(c, &[("a", 0.8), ("b", 0.8), ("c", 0.8)])));
    let got = choose(&mut picker(2), &pool, &familiar(WaveFamiliarity::Discover), 4);
    assert!(got.iter().all(|c| c.artist.starts_with("Многие")), "{:?}", artists(&got));
    // Ориентир с плохими советами теряет доверие.
    let mut p = picker(2);
    (0..3).for_each(|i| signal(&mut p, Signal::Skip, &advised(cand(100 + i, &format!("Мимо {i}")), &[("a", 1.0)])));
    assert!(p.agreement(&advised(cand(1, "X"), &[("a", 1.0)])) < p.agreement(&advised(cand(2, "Y"), &[("b", 1.0)])));
}

#[test]
fn new_music_gives_way_when_it_is_skipped() {
    let mut pool = many(0, 30, "Свой", known);
    pool.extend(many(30, 30, "Новый", |c| c));
    let share = |kind, known_track: bool| {
        let mut p = picker(6);
        (0..5).for_each(|i| signal(&mut p, kind, &Cand { known: known_track, ..cand(700 + i, &format!("Чужой {i}")) }));
        choose(&mut p, &pool, &WaveSettings::default(), 9).iter().filter(|c| c.known).count()
    };
    assert!(share(Signal::Skip, false) >= 5, "пропускают новое — больше знакомого");
    assert!(share(Signal::Skip, true) <= 1, "пропускают знакомое — больше нового");
}

#[test]
fn versions_are_offered_only_to_those_who_play_them() {
    let named = |title: &str, artist: &str, ms| Cand::new(title, artist, Some(ms), Item::Record(RecordingId(1), None));
    let pool = [
        named("Song (Sped Up)", "A", 180_000),
        named("Song カラオケ", "B", 180_000),
        named("Tune (Live at Home)", "C", 180_000),
        named("Skit", "D", 20_000),
        named("Live Forever", "E", 180_000),
        named("Cover Me", "F", 180_000),
        known(named("Своя (Live)", "G", 180_000)),
    ];
    let got = choose(&mut picker(1), &pool, &WaveSettings::default(), 9);
    assert_eq!(artists(&got).into_iter().collect::<HashSet<_>>(), HashSet::from(["E", "F", "G"]));
    let slow = [named("X (slowed)", "S1", 180_000).landmark(), named("Y (super slowed)", "S2", 180_000).landmark()];
    let t = WaveTaste::default().with_songs([], &slow, NOW);
    let got = picker(1).choose(&pool, &t, &WaveSettings::default(), |_| false, &[], 9);
    assert!(artists(&got).contains(&"A") && !artists(&got).contains(&"B"));
}

#[test]
fn one_song_comes_in_one_version_and_resting_goes_last() {
    let named = |title: &str| Cand::new(title, "Группа", Some(180_000), Item::Record(RecordingId(1), None));
    let pool = [known(named("Песня")), known(named("Песня (Remastered 2011)")), Cand { resting: true, ..known(named("Отдыхает")) }];
    let got = choose(&mut picker(1), &pool, &WaveSettings::default(), 9);
    assert_eq!(got.len(), 2);
    assert_eq!(got[1].title, "Отдыхает");

    let mut c = advised(cand(1, "А"), &[("a", 0.5)]);
    c.join(advised(Cand { rank: 7, energy: Some(0.3), ..cand(1, "А") }, &[("a", 0.9), ("b", 0.2)]));
    assert_eq!((c.rank, c.energy, c.sources.len(), c.sources[0].1), (7, Some(0.3), 2, 0.9));
}

#[test]
fn familiarity_filters() {
    let mut pool = many(0, 10, "Свой", known);
    pool.extend(many(10, 10, "Новый", |c| c));
    let got = choose(&mut picker(2), &pool, &familiar(WaveFamiliarity::Favorite), 5);
    assert!(got.len() == 5 && got.iter().all(|c| c.known));
    let got = choose(&mut picker(2), &pool, &familiar(WaveFamiliarity::Discover), 5);
    assert!(got.len() == 5 && got.iter().all(|c| !c.known));
    // «Популярное» — по известности.
    let pool: Vec<Cand> = (0..20).map(|i| Cand { rank: i as u64 * 50_000, ..cand(i, &format!("И{i}")) }).collect();
    let got = choose(&mut picker(2), &pool, &familiar(WaveFamiliarity::Popular), 5);
    assert!(got.iter().all(|c| c.rank >= 500_000), "{:?}", got.iter().map(|c| c.rank).collect::<Vec<_>>());
}

#[test]
fn blend_has_a_known_track_after_two_new_even_one_by_one() {
    let mut pool = many(0, 30, "Свой", known);
    pool.extend(many(30, 30, "Новый", |c| c));
    let s = WaveSettings::default();
    let places = |list: &[Cand]| list.iter().enumerate().filter(|c| c.1.known).map(|c| c.0).collect::<Vec<_>>();
    assert_eq!(places(&choose(&mut picker(6), &pool, &s, 9)), [2, 5, 8]);
    let (mut p, mut queue) = (picker(6), Vec::<Cand>::new());
    for _ in 0..9 {
        let skip = |n: &Cand| queue.iter().any(|c| c.key == n.key);
        let next = p.choose(&pool, &WaveTaste::default(), &s, skip, &queue, 1);
        queue.extend(next);
    }
    assert_eq!(places(&queue), [2, 5, 8]);
    // Одного вида нет — поток не пустеет.
    assert_eq!(choose(&mut p, &pool[..30], &s, 6).len(), 6);
    assert_eq!(choose(&mut p, &pool[30..], &s, 6).len(), 6);
}

#[test]
fn wish_picks_by_sound_and_unknown_sound_goes_last() {
    let loud = many(0, 5, "Громкий", |c| Cand { energy: Some(0.95), known: true, ..c });
    let quiet = many(10, 5, "Тихий", |c| Cand { energy: Some(0.05), ..c });
    let silent = many(20, 5, "Неизвестный", |c| c);
    let pool: Vec<Cand> = loud.iter().chain(&quiet).chain(&silent).cloned().collect();
    for seed in 1..20 {
        let sleep = WaveSettings { activity: Some(WaveActivity::Sleep), ..Default::default() };
        let got = choose(&mut picker(seed), &pool, &sleep, 5);
        assert!(got.iter().all(|c| c.artist.starts_with("Тихий")), "{:?}", artists(&got));
        let sport = WaveSettings { activity: Some(WaveActivity::Sport), ..familiar(WaveFamiliarity::Popular) };
        let got = choose(&mut picker(seed), &pool, &sport, 5);
        assert!(got.iter().all(|c| c.artist.starts_with("Громкий")), "{:?}", artists(&got));
        assert_eq!(choose(&mut picker(seed), &silent, &sleep, 5).len(), 5, "неизвестное звучание — не пустая волна");
    }
}

#[test]
fn session_moves_the_energy_of_what_comes_next() {
    let mut pool = many(0, 6, "Тихий", |c| Cand { energy: Some(0.1), ..c });
    pool.extend(many(10, 6, "Громкий", |c| Cand { energy: Some(0.9), ..c }));
    let s = WaveSettings::default();
    let loud = |list: &[Cand]| list.iter().filter(|c| c.artist.starts_with("Громкий")).count();
    let total = |signals: bool| -> usize {
        (1..=50)
            .map(|seed| {
                let mut p = picker(seed);
                if signals {
                    signal(&mut p, Signal::Skip, &sounding(100, "Х", 0.1));
                    signal(&mut p, Signal::Skip, &sounding(101, "У", 0.15));
                    signal(&mut p, Signal::Finish, &sounding(102, "Ц", 0.9));
                    assert!(p.target(&s).unwrap() > 0.7);
                }
                loud(&choose(&mut p, &pool, &s, 5))
            })
            .sum()
    };
    let (before, after) = (total(false), total(true));
    assert!((90..160).contains(&before), "без сигналов поровну: {before} из 250");
    assert!(after > 225, "после сигналов — бодрое: {after} из 250");
    // Пожелание слушателя важнее сеанса.
    let mut p = picker(1);
    signal(&mut p, Signal::Finish, &sounding(1, "Х", 0.9));
    assert_eq!(p.target(&WaveSettings { mood: Some(WaveMood::Calm), ..s }), Some(0.2));
}

#[test]
fn signals_move_the_artist() {
    let first = |kind| {
        let hits = (1..=40).filter(|seed| {
            let mut p = picker(*seed);
            signal(&mut p, kind, &cand(100, "А"));
            choose(&mut p, &[cand(1, "А"), cand(2, "Б")], &familiar(WaveFamiliarity::Popular), 1)[0].artist == "А"
        });
        hits.count()
    };
    assert!(first(Signal::Like) > 35);
    assert!(first(Signal::Finish) > 22);
    assert!(first(Signal::Skip) < 12);
    assert_eq!(first(Signal::Dislike), 0);
}

#[test]
fn rejected_artist_and_just_played_come_only_when_nothing_else_is_left() {
    let heard = cand(3, "В");
    let t = WaveTaste::new([(&heard.key, NOW - 60_000)], [], NOW);
    let mut p = picker(1);
    signal(&mut p, Signal::Dislike, &cand(100, "А"));
    let pool = [cand(1, "А"), cand(2, "Б"), heard];
    let got = p.choose(&pool, &t, &WaveSettings::default(), |_| false, &[], 5);
    assert_eq!(artists(&got), ["Б", "В", "А"]);
}

#[test]
fn an_artist_waits_for_three_tracks_and_nothing_repeats() {
    let mut pool: Vec<Cand> = (0..12).map(|i| cand(i, &format!("И{}", i % 6))).collect();
    pool.push(cand(0, "И0 feat. Гость"));
    for seed in 1..40 {
        let before = [cand(100, "И1"), cand(101, "И2")];
        let skip = pool[3].key.clone();
        let got = picker(seed).choose(&pool, &WaveTaste::default(), &WaveSettings::default(), |c| c.key == skip, &before, 6);
        assert_eq!(got.len(), 6);
        assert!(got.iter().all(|c| c.key != skip));
        let all: Vec<&Cand> = before.iter().chain(&got).collect();
        for (i, c) in all.iter().enumerate() {
            assert!(all[i + 1..].iter().take(3).all(|n| n.key.1 != c.key.1), "{:?}", artists(&got));
        }
        let keys: HashSet<&TrackKey> = got.iter().map(|c| &c.key).collect();
        assert_eq!(keys.len(), 6);
    }
    // Один исполнитель на всю фонотеку — тоже музыка.
    let same: Vec<Cand> = (0..5).map(|i| cand(i, "Он")).collect();
    assert_eq!(choose(&mut picker(1), &same, &WaveSettings::default(), 5).len(), 5);
}

#[test]
fn same_seed_same_choice() {
    let pool = many(0, 30, "И", |c| c);
    let ids = |seed| choose(&mut picker(seed), &pool, &WaveSettings::default(), 6).iter().map(|c| c.key.clone()).collect::<Vec<_>>();
    assert_eq!(ids(3), ids(3));
    assert_ne!(ids(3), ids(4));
}

// ------------------------------------------------------------------ общий пример с телефоном

#[derive(serde::Deserialize)]
struct Fixture {
    now: i64,
    profiles: Vec<ProfileCase>,
    picks: Vec<PickCase>,
}

#[derive(serde::Deserialize)]
struct ProfileCase {
    name: String,
    events: Vec<Reaction>,
}

#[derive(serde::Deserialize)]
struct PickCase {
    name: String,
    events: Vec<Reaction>,
    taste: TasteCase,
    settings: String,
    pool: Vec<CandCase>,
    before: Vec<CandCase>,
    salt: u64,
    count: usize,
}

#[derive(serde::Deserialize)]
struct TasteCase {
    artists: HashMap<String, f32>,
    weights: HashMap<String, f32>,
    lately: Vec<TrackKey>,
    just_now: Vec<TrackKey>,
}

#[derive(serde::Deserialize)]
#[serde(default)]
#[derive(Default)]
struct CandCase {
    title: String,
    artist: String,
    known: bool,
    energy: Option<f32>,
    rank: u64,
    resting: bool,
    sources: std::collections::BTreeMap<String, f32>,
}

fn pair(id: &str) -> TrackKey {
    let (title, artist) = id.split_once('\n').unwrap();
    (title.into(), artist.into())
}

fn from_case(c: &CandCase) -> Cand {
    Cand {
        known: c.known,
        energy: c.energy,
        rank: c.rank,
        resting: c.resting,
        sources: c.sources.iter().map(|(id, near)| (Source::Song(pair(id)), *near)).collect(),
        ..Cand::new(&c.title, &c.artist, Some(180_000), Item::Record(RecordingId(1), None))
    }
}

fn run_profile(events: &[Reaction], now: i64) -> Profile {
    let mut m = crate::service::reactions::Reactions::default();
    events.iter().for_each(|e| m.add(e.clone()));
    m.profile(now)
}

fn run_pick(case: &PickCase, now: i64) -> Vec<String> {
    let t = &case.taste;
    let taste = WaveTaste {
        artists: t.artists.clone(),
        weights: t.weights.iter().map(|(id, w)| (pair(id), *w)).collect(),
        lately: t.lately.iter().cloned().collect(),
        just_now: t.just_now.iter().cloned().collect(),
        ..Default::default()
    };
    let pool: Vec<Cand> = case.pool.iter().map(from_case).collect();
    let before: Vec<Cand> = case.before.iter().map(from_case).collect();
    let mut p = Picker::new(Rng::new(1), run_profile(&case.events, now));
    p.salt = case.salt;
    let settings = WaveSettings::decode(&case.settings);
    let skip = |c: &Cand| before.iter().any(|b| b.key == c.key);
    p.choose(&pool, &taste, &settings, skip, &before, case.count).into_iter().map(|c| c.title).collect()
}

fn summary(p: &Profile) -> serde_json::Value {
    let trust: HashMap<String, f32> = p.trust.iter().map(|((t, a), v)| (format!("{t}\n{a}"), *v)).collect();
    serde_json::json!({
        "artists": p.artists, "rejected": p.rejected, "trust": trust, "energy": p.energy, "strength": p.strength,
        "known_share": p.known_share, "explore_share": p.explore_share, "run": p.run,
    })
}

/// Равенство с допуском в числах; порядок в списках отвергнутых не важен.
fn same(expected: &serde_json::Value, got: &serde_json::Value) -> bool {
    use serde_json::Value;
    match (expected, got) {
        (Value::Number(a), Value::Number(b)) => (a.as_f64().unwrap() - b.as_f64().unwrap()).abs() < 0.001,
        (Value::Object(a), Value::Object(b)) => a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| same(v, w))),
        (Value::Array(a), Value::Array(b)) => a.len() == b.len() && a.iter().all(|v| b.contains(v)),
        _ => expected == got,
    }
}

const PARITY: &str = include_str!("../../../tests/fixtures/wave_parity.json");

/// Тот же пример проверяет `WaveParityTest.kt` на телефоне: правила в обеих программах одни.
#[test]
fn desktop_and_phone_agree() {
    let json: serde_json::Value = serde_json::from_str(PARITY).unwrap();
    let f: Fixture = serde_json::from_str(PARITY).unwrap();
    for (i, c) in f.profiles.iter().enumerate() {
        let (expected, got) = (&json["profiles"][i]["expect"], summary(&run_profile(&c.events, f.now)));
        assert!(same(expected, &got), "{}: {got}", c.name);
    }
    for (i, c) in f.picks.iter().enumerate() {
        let expected: Vec<String> = serde_json::from_value(json["picks"][i]["expect"].clone()).unwrap();
        assert_eq!(run_pick(c, f.now), expected, "{}", c.name);
    }
}

// ------------------------------------------------------------------ правила профиля и очереди

/// Реакция давности `ago` на трек исполнителя.
fn past(ago: i64, signal: Signal, artist: &str) -> Reaction {
    Reaction { at: NOW - ago, signal: Some(signal), title: "т".into(), artist: artist.into(), ..Default::default() }
}

fn skipped(ago: i64, artist: &str, seconds: u32) -> Reaction {
    Reaction { seconds: Some(seconds), ..past(ago, Signal::Skip, artist) }
}

const HOUR: i64 = 3_600_000;

#[test]
fn what_the_listener_does_weighs_more_than_buttons() {
    let events = [
        past(0, Signal::Like, "like"),
        past(0, Signal::Finish, "full"),
        skipped(0, "at once", 5),
        skipped(0, "soon", 20),
        skipped(0, "late", 60),
    ];
    let p = run_profile(&events, NOW);
    let a = |k: &str| p.artists[k];
    assert!(a("full") > a("like") && a("like") > 0.0);
    assert!(a("at once") < a("soon") && a("soon") < a("late") && a("late") < 0.0);
    assert!(a("at once").abs() > a("like"));
    // Одно «Не нравится» отвергает даже любимого.
    let mut events = vec![past(HOUR, Signal::Finish, "х"); 8];
    events.push(past(0, Signal::Dislike, "х"));
    assert!(run_profile(&events, NOW).rejected.contains("х"));
    assert!(!run_profile(&events, NOW + crate::service::wave::SESSION_MS).rejected.contains("х"));
}

#[test]
fn a_sitting_fades_smoothly_and_long_taste_stays() {
    let events = [Reaction { energy: Some(90), ..past(0, Signal::Finish, "а") }];
    let at = |hours: i64| run_profile(&events, NOW + hours * HOUR);
    let artist: Vec<f32> = [0, 2, 5, 7, 48].iter().map(|h| at(*h).artists["а"]).collect();
    assert!(artist.windows(2).all(|w| w[0] > w[1]), "{artist:?}");
    assert!(artist[2] - artist[3] < 0.1, "без обрыва на шести часах");
    assert!(artist[4] > 0.2, "долгий вкус");
    assert!(at(0).strength > at(2).strength && at(2).strength > at(5).strength);
    assert_eq!(at(48).energy, None);
}

#[test]
fn an_empty_sitting_takes_the_usual_energy_of_the_hour() {
    let day = |n: i64, energy| Reaction { energy: Some(energy), ..past(n * DAY_MS, Signal::Finish, "а") };
    let p = run_profile(&[day(3, 20), day(2, 20), day(1, 20)], NOW);
    assert!((p.energy.unwrap() - 0.2).abs() < 0.001 && p.strength < 1.0);
    // Мало данных или другой час — цели нет.
    assert_eq!(run_profile(&[day(2, 20), day(1, 20)], NOW).energy, None);
    assert_eq!(run_profile(&[day(3, 20), day(2, 20), day(1, 20)], NOW + 12 * HOUR).energy, None);
}

#[test]
fn three_quick_skips_change_direction() {
    let by = |c: i64, song: &str| advised(cand(c, &format!("Мимо {c}")), &[(song, 1.0)]);
    let quick = |p: &mut Picker, c: &Cand| p.signal(&c.reaction(NOW, Some(Signal::Skip), Some((5_000, 180_000))), c);
    let mut p = picker(1);
    quick(&mut p, &by(1, "a"));
    quick(&mut p, &by(2, "a"));
    let two = p.agreement(&by(9, "a"));
    assert!(!p.found_something());
    quick(&mut p, &by(3, "b"));
    assert!(p.found_something(), "пора искать вокруг других песен");
    // Доверие теряют все ориентиры серии, а не только последний.
    assert!(two - p.agreement(&by(9, "a")) > 0.05);
    p.lots(&taste(&["А"]), 2);
    assert!(!p.found_something());
}

#[test]
fn exploring_is_spread_and_follows_how_it_is_received() {
    let mut pool = many(0, 30, "Привычный", |c| advised(c, &[("a", 1.0), ("b", 1.0)]));
    pool.extend(many(30, 30, "Далёкий", |c| c));
    let places = |p: &mut Picker| -> Vec<usize> {
        let got = choose(p, &pool, &WaveSettings::default(), 20);
        got.iter().enumerate().filter(|c| c.1.artist.starts_with("Далёкий")).map(|c| c.0).collect()
    };
    let usual = places(&mut picker(4));
    assert!((4..=8).contains(&usual.len()), "{usual:?}");
    assert!(usual.windows(2).all(|w| w[1] > w[0] + 1), "{usual:?}");
    let mut p = picker(4);
    (0..6).for_each(|i| signal(&mut p, Signal::Skip, &cand(500 + i, &format!("Чужой {i}"))));
    assert!(places(&mut p).len() < usual.len());
    let share = |signal| run_profile(&vec![Reaction { known: Some(false), ..past(0, signal, "н") }; 20], NOW).explore_share;
    assert_eq!((share(Signal::Finish), share(Signal::Skip)), (0.45, 0.15));
}

#[test]
fn neighbours_do_not_come_from_the_same_advisers() {
    let mut pool: Vec<Cand> = (0..3).map(|i| advised(cand(i, &format!("Одни {i}")), &[("a", 1.0), ("b", 0.9)])).collect();
    pool.push(advised(cand(9, "Другой"), &[("c", 1.0), ("d", 0.9)]));
    for seed in 1..20 {
        let got = choose(&mut picker(seed), &pool, &familiar(WaveFamiliarity::Discover), 2);
        assert!(got.iter().any(|c| c.artist == "Другой"), "{:?}", artists(&got));
    }
}

#[test]
fn noise_depends_on_the_song_and_salt_only() {
    let key = song_key("Песня", "Группа");
    assert_eq!(noise(7, &key), noise(7, &key));
    assert_ne!(noise(7, &key), noise(8, &key));
    assert!((0..200).all(|salt| (0.0..NOISE).contains(&noise(salt, &key))));
}
