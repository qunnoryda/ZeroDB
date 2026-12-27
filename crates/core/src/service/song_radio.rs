//! Радио песни из YouTube Music для миксов и радио: песня ищется в каталоге, затем берётся похожее на неё.
//! API недокументированный, поэтому пустой ответ и ошибка — обычное дело: подбор продолжает Deezer.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use metadata::YtTrack;
use metadata::ytmusic::is_video_id;

use super::MixCatalog;
use super::advice::{song_forms, versions};
use super::mixes::pick::main_artist;
use super::radio::TrackKey;
use super::wave::catalog::each;

/// Одновременных запросов.
const REQUESTS: usize = 4;
/// Столько ошибок подряд без единого ответа — сервис недоступен, остальных не спрашиваем.
const GIVE_UP: usize = 3;
const SONG_TTL: Duration = Duration::from_secs(24 * 3600);
const RADIO_TTL: Duration = Duration::from_secs(6 * 3600);
const SONGS_LIMIT: usize = 300;
const RADIOS_LIMIT: usize = 60;
/// Наибольшая разница длительностей с найденной песней.
const DURATION_SLACK_MS: u64 = 15_000;

/// Песня-ориентир: вокруг неё ищем похожее.
#[derive(Clone, Debug, PartialEq)]
pub struct Landmark {
    pub key: TrackKey,
    pub title: String,
    pub artist: String,
    pub duration_ms: Option<u64>,
    /// Её собственное видео: пригодится, если в каталоге песни не нашлось.
    pub video: Option<String>,
}

#[derive(Default)]
struct Cache {
    /// Номер видео песни; `None` — в каталоге её нет.
    songs: HashMap<TrackKey, (Instant, Option<String>)>,
    radios: HashMap<String, (Instant, Vec<YtTrack>)>,
}

/// Ответы, которые незачем спрашивать дважды, и ограничитель одновременных запросов.
#[derive(Default)]
pub struct SongRadios {
    cache: Mutex<Cache>,
    running: Mutex<usize>,
    freed: Condvar,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn put<K: std::hash::Hash + Eq + Clone, V>(map: &mut HashMap<K, (Instant, V)>, limit: usize, key: K, value: V) {
    if map.len() >= limit
        && let Some(old) = map.iter().min_by_key(|(_, v)| v.0).map(|(k, _)| k.clone())
    {
        map.remove(&old);
    }
    map.insert(key, (Instant::now(), value));
}

fn words(s: &str) -> HashSet<String> {
    s.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_owned).collect()
}

/// Та же песня среди найденных: слова названия (пометки в скобках не в счёт), кто-то из исполнителей, близкая длина
/// и никаких чужих версий. Лучше — ровно то же название и та же версия.
fn best_match<'a>(song: &Landmark, found: &'a [YtTrack]) -> Option<&'a YtTrack> {
    let own = song_forms(&song.title, &song.artist);
    let names: Vec<HashSet<String>> = own.iter().map(|f| words(&f.0)).filter(|w| !w.is_empty()).collect();
    let author = words(main_artist(&song.artist));
    let kinds = versions(&song.title, &song.artist);
    let off = |t: &YtTrack| match (song.duration_ms, t.duration_s) {
        (Some(own), s) if own > 0 && s > 0 => own.abs_diff(u64::from(s) * 1000),
        _ => 0,
    };
    let fits = |t: &&YtTrack| {
        let all = words(&format!("{} {}", t.title, t.artist));
        names.iter().any(|name| name.is_subset(&all))
            && (author.is_empty() || !author.is_disjoint(&all))
            && off(t) <= DURATION_SLACK_MS
            && versions(&t.title, &t.artist).iter().all(|v| kinds.contains(v))
    };
    let rank = |t: &&YtTrack| {
        let theirs = versions(&t.title, &t.artist);
        let missing = kinds.iter().filter(|v| !theirs.contains(v)).count();
        let other = !song_forms(&t.title, &t.artist).iter().any(|f| own.iter().any(|o| o.0 == f.0));
        (missing, other, off(t))
    };
    found.iter().filter(fits).min_by_key(rank)
}

impl SongRadios {
    /// Запрос в сеть: одновременно не больше [`REQUESTS`], сколько бы потоков ни спрашивало.
    fn ask<T>(&self, request: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let mut running = lock(&self.running);
        while *running >= REQUESTS {
            running = self.freed.wait(running).unwrap_or_else(|e| e.into_inner());
        }
        *running += 1;
        drop(running);
        let answer = request();
        *lock(&self.running) -= 1;
        self.freed.notify_one();
        answer
    }

    /// Похожее на песню, ближайшее первым. Пусто — YouTube Music её не знает.
    fn around(&self, cat: &dyn MixCatalog, song: &Landmark) -> Result<Vec<YtTrack>, String> {
        let known = lock(&self.cache).songs.get(&song.key).filter(|s| s.0.elapsed() < SONG_TTL).map(|s| s.1.clone());
        let id = match known {
            Some(id) => id,
            None => {
                let query = format!("{} {}", main_artist(&song.artist), song.title);
                let found = self.ask(|| cat.find_song(query.trim()))?;
                let id = best_match(song, &found).map(|t| t.video_id.clone());
                put(&mut lock(&self.cache).songs, SONGS_LIMIT, song.key.clone(), id.clone());
                id
            }
        };
        let Some(id) = id.or_else(|| song.video.clone()).filter(|id| is_video_id(id)) else { return Ok(Vec::new()) };
        if let Some((_, list)) = lock(&self.cache).radios.get(&id).filter(|r| r.0.elapsed() < RADIO_TTL) {
            return Ok(list.clone());
        }
        let own = song_forms(&song.title, &song.artist);
        let mut list = self.ask(|| cat.song_radio(&id))?;
        list.retain(|t| t.video_id != id && !song_forms(&t.title, &t.artist).iter().any(|k| own.contains(k)));
        put(&mut lock(&self.cache).radios, RADIOS_LIMIT, id, list.clone());
        Ok(list)
    }

    /// Радио нескольких песен. Без ответа — ошибка только тогда, когда не ответили ни об одной.
    pub fn around_all(&self, cat: &dyn MixCatalog, songs: &[Landmark]) -> Result<HashMap<TrackKey, Vec<YtTrack>>, String> {
        let (failed, answered) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let give_up = || failed.load(Ordering::Relaxed) >= GIVE_UP && answered.load(Ordering::Relaxed) == 0;
        let answers = each(songs, REQUESTS, give_up, |song| {
            let answer = self.around(cat, song);
            if answer.is_ok() { &answered } else { &failed }.fetch_add(1, Ordering::Relaxed);
            answer
        });
        let mut out = HashMap::new();
        let mut last = None;
        for (song, answer) in songs.iter().zip(answers) {
            match answer {
                Some(Ok(list)) => {
                    out.insert(song.key.clone(), list);
                }
                Some(Err(e)) => last = Some(e),
                None => {}
            }
        }
        match last {
            Some(e) if out.is_empty() => Err(e),
            Some(e) => {
                log::info!("радио песни: ответили не обо всех: {e}");
                Ok(out)
            }
            None => Ok(out),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use metadata::{DzArtist, DzTrack};

    fn yt(id: usize, title: &str, artist: &str, s: u32) -> YtTrack {
        YtTrack { video_id: format!("{id:011}"), title: title.into(), artist: artist.into(), album: None, duration_s: s, cover: None }
    }

    fn song(title: &str) -> Landmark {
        Landmark {
            key: song_forms(title, "Группа").remove(0),
            title: title.into(),
            artist: "Группа".into(),
            duration_ms: Some(200_000),
            video: None,
        }
    }

    #[derive(Default)]
    struct Catalog {
        dead: bool,
        calls: AtomicUsize,
        now: AtomicUsize,
        most: AtomicUsize,
    }

    impl Catalog {
        fn call(&self) -> Result<(), String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(5));
            self.now.fetch_sub(1, Ordering::SeqCst);
            if self.dead { Err("не ответил".into()) } else { Ok(()) }
        }
    }

    impl MixCatalog for Catalog {
        fn search_artist(&self, _: &str) -> Result<Vec<DzArtist>, String> {
            unreachable!()
        }
        fn artist_top(&self, _: u64, _: u32) -> Result<Vec<DzTrack>, String> {
            unreachable!()
        }
        fn artist_related(&self, _: u64, _: u32) -> Result<Vec<DzArtist>, String> {
            unreachable!()
        }
        fn find_song(&self, query: &str) -> Result<Vec<YtTrack>, String> {
            self.call()?;
            let title = query.strip_prefix("Группа ").unwrap();
            Ok(if title == "Нет" { Vec::new() } else { vec![yt(title.len() * 1000 + 1, title, "Группа", 201)] })
        }
        fn song_radio(&self, id: &str) -> Result<Vec<YtTrack>, String> {
            self.call()?;
            let own = YtTrack { video_id: id.into(), ..yt(0, "Она сама", "Группа", 200) };
            Ok(vec![own, yt(7, "Похожая", "Другие", 200), yt(8, "Первая (Live)", "Группа", 200)])
        }
    }

    #[test]
    fn the_same_recording_is_found() {
        let found = [yt(1, "Песня (Live)", "Группа", 200), yt(2, "Песня", "Чужие", 200), yt(3, "Песня", "Группа", 300),
            yt(4, "Песня - Pesnya", "Группа, Гость", 203)];
        assert_eq!(best_match(&song("Песня"), &found).unwrap().video_id, "00000000004");
        assert!(best_match(&song("Другая"), &found).is_none());
        // Гость и пометка есть только в нашем названии.
        assert_eq!(best_match(&song("Песня (feat. Гость) [Theme]"), &found).unwrap().video_id, "00000000004");
        let versions = [yt(1, "Песня", "Группа", 200), yt(2, "Песня (slowed)", "Группа", 210), yt(3, "Песня о песне", "Группа", 200)];
        assert_eq!(best_match(&song("Песня (slowed)"), &versions).unwrap().video_id, "00000000002");
        assert_eq!(best_match(&song("Песня"), &versions).unwrap().video_id, "00000000001");
    }

    #[test]
    fn answers_are_cached_and_the_song_itself_is_dropped() {
        let (cat, radios) = (Catalog::default(), SongRadios::default());
        let first = radios.around_all(&cat, &[song("Первая"), song("Нет")]).unwrap();
        let titles: Vec<&str> = first[&song("Первая").key].iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, ["Похожая"], "ни её самой, ни другой её версии");
        assert!(first[&song("Нет").key].is_empty());
        let calls = cat.calls.load(Ordering::SeqCst);
        assert_eq!(calls, 3);
        assert_eq!(radios.around_all(&cat, &[song("Первая"), song("Нет")]).unwrap(), first);
        assert_eq!(cat.calls.load(Ordering::SeqCst), calls, "второй раз не спрашиваем");
        // Песни в каталоге нет, но известно её видео.
        let own = Landmark { video: Some("abcdefghijk".into()), ..song("Нет") };
        assert_eq!(radios.around_all(&cat, &[own]).unwrap()[&song("Нет").key].len(), 2);
    }

    #[test]
    fn at_most_four_requests_at_once_and_a_dead_service_is_left_alone() {
        let songs: Vec<Landmark> = (0..12).map(|i| song(&"я".repeat(i + 1))).collect();
        let (cat, radios) = (Catalog::default(), SongRadios::default());
        std::thread::scope(|s| {
            s.spawn(|| radios.around_all(&cat, &songs[..6]).unwrap());
            s.spawn(|| radios.around_all(&cat, &songs[6..]).unwrap());
        });
        assert!(cat.most.load(Ordering::SeqCst) <= REQUESTS);
        let dead = Catalog { dead: true, ..Default::default() };
        assert!(SongRadios::default().around_all(&dead, &songs).is_err());
        assert!(dead.calls.load(Ordering::SeqCst) < songs.len());
    }
}
