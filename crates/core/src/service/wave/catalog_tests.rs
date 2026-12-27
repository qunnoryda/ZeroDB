use std::sync::atomic::AtomicUsize;

use core_model::RecordingId;
use metadata::{DzArtist, DzSound, DzTrack, YtTrack};

use super::*;
use crate::service::wave::pick::Item;

#[derive(Default)]
struct Catalog {
    down: bool,
    slow: Duration,
    /// YouTube Music не отвечает.
    no_music: bool,
    searches: AtomicUsize,
    sounds: AtomicUsize,
}

fn track(id: u64, title: &str, artist: &str) -> DzTrack {
    DzTrack {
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
    }
}

fn yt(id: usize, title: &str, artist: &str) -> YtTrack {
    YtTrack { video_id: format!("{id:011}"), title: title.into(), artist: artist.into(), album: None, duration_s: 200, cover: None }
}

fn list(kind: &str, id: u64, n: u32) -> Vec<DzRanked> {
    let one = |i| DzRanked { track: track(id * 100 + i, &format!("{kind} {i}"), &format!("И{id}")), rank: 1 };
    (0..u64::from(n)).map(one).collect()
}

impl MixCatalog for Catalog {
    fn search_artist(&self, name: &str) -> Result<Vec<DzArtist>, String> {
        self.searches.fetch_add(1, Ordering::SeqCst);
        if self.down {
            return Err("нет сети".into());
        }
        let name = if name == "Чужой" { "Чужой Tribute" } else { name };
        Ok(vec![DzArtist { id: 7, name: name.into(), picture_big: None, picture_xl: None, nb_fan: None, nb_album: None }])
    }
    fn artist_top(&self, _: u64, _: u32) -> Result<Vec<DzTrack>, String> {
        unreachable!("волне нужна популярность")
    }
    fn artist_related(&self, _: u64, limit: u32) -> Result<Vec<DzArtist>, String> {
        let artist = |id| DzArtist { id, name: format!("И{id}"), picture_big: None, picture_xl: None, nb_fan: None, nb_album: None };
        Ok((10..10 + u64::from(limit)).map(artist).collect())
    }
    fn artist_radio(&self, id: u64, _: u32) -> Result<Vec<DzRanked>, String> {
        Ok(list("радио", id, 10))
    }
    fn artist_top_ranked(&self, id: u64, limit: u32) -> Result<Vec<DzRanked>, String> {
        Ok(list("топ", id, limit))
    }
    fn find_song(&self, query: &str) -> Result<Vec<YtTrack>, String> {
        if self.no_music { Err("не ответил".into()) } else { Ok(vec![yt(1, query, query)]) }
    }
    fn song_radio(&self, _: &str) -> Result<Vec<YtTrack>, String> {
        Ok((2..7).map(|i| yt(i, &format!("похожая {i}"), &format!("С{i}"))).collect())
    }
    fn chart(&self, _: u32) -> Result<Vec<DzRanked>, String> {
        if self.down { Err("нет сети".into()) } else { Ok(list("чарт", 1, 10)) }
    }
    fn find_track(&self, title: &str, artist: &str) -> Result<Vec<DzTrack>, String> {
        Ok(vec![track(1, "другая", artist), track(2, title, artist)])
    }
    fn track_sound(&self, id: u64) -> Result<Option<DzSound>, String> {
        self.sounds.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(self.slow);
        Ok((id == 2).then_some(DzSound { gain: -6.0, bpm: 160.0 }))
    }
}

fn song(artist: &str) -> Landmark {
    let key = song_key("Песня", artist);
    Landmark { key, title: "Песня".into(), artist: artist.into(), duration_ms: Some(200_000), video: None }
}

fn job(seeds: &[&str], popular: bool, listen: usize) -> Job {
    Job {
        cancel: Arc::default(),
        delay: Duration::ZERO,
        gather: Some(Gather {
            lots: Lots { songs: seeds.iter().map(|s| (song(s), 1.0)).collect(), count: 5, ..Default::default() },
            wish: None,
            ids: HashMap::new(),
            popular,
            songs: None,
            listen,
            skip: HashSet::new(),
        }),
        ask: Vec::new(),
        budget: Duration::from_secs(5),
    }
}

#[test]
fn music_around_artists_or_the_chart() {
    let (cat, memo) = (Catalog::default(), SharedMemo::default());
    let found = run(&cat, &memo, job(&["Кино"], false, 4));
    assert_eq!((found.tracks.len(), found.failed, found.asked.len()), (10, false, 4));
    assert!(found.tracks.iter().all(|t| t.track.title().starts_with("радио")));
    assert_eq!(found.seeds.len(), 1);
    let found = run(&cat, &memo, job(&["Кино"], true, 0));
    assert_eq!(found.tracks.len(), OWN_TOP as usize + RELATED_TAKE * RELATED_TOP as usize);
    assert_eq!(cat.searches.load(Ordering::SeqCst), 1, "исполнитель уже известен");
    for seeds in [&[][..], &["Чужой"]] {
        let found = run(&cat, &memo, job(seeds, false, 0));
        assert!(found.tracks.len() == 10 && found.tracks[0].track.title().starts_with("чарт"));
    }
}

#[test]
fn dead_network_is_reported_without_a_second_wait() {
    let cat = Catalog { down: true, ..Default::default() };
    let found = run(&cat, &SharedMemo::default(), job(&["А", "Б"], false, 5));
    assert!(found.failed && found.tracks.is_empty() && found.asked.is_empty());
    assert_eq!(cat.searches.load(Ordering::SeqCst), 2);
}

#[test]
fn sound_is_asked_once_within_the_budget() {
    let (cat, memo) = (Catalog::default(), SharedMemo::default());
    let own = |title: &str, ms| Ask::from(&Cand::new(title, "Кино", Some(ms), Item::Record(RecordingId(1), None)));
    let ask = vec![own("Группа крови [from OST]", 201_000), own("Концерт", 600_000)];
    for _ in 0..2 {
        let found = run(&cat, &memo, Job { gather: None, ask: ask.clone(), ..job(&[], false, 0) });
        assert_eq!(found.asked.len(), 2);
    }
    assert_eq!(lock(&memo).sound(&ask[0].key), Some(Some(1.0)));
    assert_eq!(lock(&memo).sound(&ask[1].key), Some(None), "другая длительность — другая запись");
    assert_eq!(cat.sounds.load(Ordering::SeqCst), 1);

    let slow = Catalog { slow: Duration::from_millis(60), ..Default::default() };
    let many = (0..100).map(|i| own(&format!("п{i}"), 200_000)).collect();
    let budget = Duration::from_millis(100);
    let found = run(&slow, &memo, Job { gather: None, ask: many, budget, ..job(&[], false, 0) });
    assert!(found.asked.len() < 30, "{}", found.asked.len());
}

#[test]
fn cancelled_job_asks_nothing() {
    let cat = Catalog::default();
    let j = job(&["Кино"], false, 5);
    j.cancel.store(true, Ordering::SeqCst);
    assert!(run(&cat, &SharedMemo::default(), j).tracks.is_empty());
    assert_eq!(cat.searches.load(Ordering::SeqCst), 0);
}

/// Радио песен и Deezer дополняют друг друга, но радио весит больше; молчит одно — остаётся другое.
#[test]
fn song_radio_is_added_to_deezer() {
    let ask = |cat: &Catalog| {
        let mut j = job(&["Кино"], false, 0);
        j.gather.as_mut().unwrap().songs = Some(Arc::default());
        run(cat, &SharedMemo::default(), j)
    };
    let found = ask(&Catalog::default());
    assert_eq!(found.tracks.len(), 15);
    let near = |a: &Advice| a.source.as_ref().unwrap().1;
    assert!(found.tracks[..5].iter().all(|a| matches!(a.track, NetTrack::YtMusic(_)) && near(a) > 0.8), "ближайшие — первыми");
    assert!(found.tracks[5..].iter().all(|a| near(a) <= 0.3 && a.source.as_ref().unwrap().0 == song("Кино").key));
    let found = ask(&Catalog { no_music: true, ..Default::default() });
    assert_eq!((found.tracks.len(), found.failed), (10, false));
    let found = ask(&Catalog { down: true, ..Default::default() });
    assert_eq!((found.tracks.len(), found.failed), (5, true));
}

/// С пожеланием сначала узнаём, как звучат любимые песни; дальше это помнится.
#[test]
fn a_wish_learns_how_the_favourites_sound() {
    let (cat, memo) = (Catalog::default(), SharedMemo::default());
    for sounds in [2, 2] {
        let mut j = job(&["А", "Б"], false, 0);
        j.gather.as_mut().unwrap().wish = Some(1.0);
        let found = run(&cat, &memo, j);
        assert_eq!(found.seeds.len(), 2);
        assert_eq!(cat.sounds.load(Ordering::SeqCst), sounds);
    }
    let memo = SharedMemo::default();
    lock(&memo).remember([(song("А").key, Some(0.2))]);
    let mut j = job(&["А"], false, 0);
    j.gather.as_mut().unwrap().wish = Some(0.0);
    assert!(run(&cat, &memo, j).learned.is_empty());
    assert_eq!(cat.sounds.load(Ordering::SeqCst), 2, "известное с прошлых запусков не спрашиваем");
}
