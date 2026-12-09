//! Радио (2.0): бесконечная очередь похожих треков от трека или исполнителя.
//!
//! Связи исполнителей берутся у Deezer (`/artist/{id}/related`), звук — через сервис `deezer`
//! адаптера, как на странице исполнителя. Сеть идёт в рабочем потоке, очередь меняет только поток
//! ядра. Без сети (или при выключенных запросах) — жанр и исполнители самой фонотеки.
//! Сессия заканчивается, когда очередь заменяют другим способом (`ClearQueue`).

use core_model::i18n::{tr};
use std::collections::{HashSet, VecDeque};
use std::thread;

use core_model::*;
use metadata::{Deezer, DzTrack, Http};
use providers::local::UNKNOWN_ARTIST;
use providers::covers::CoverStore;
use sources::RemoteTrack;
use storage::normalize;

use super::{Core, Msg, unix_ms};
use crate::online::{CoverMemo, fetch_covers, pick_artist, remote_track};

/// Похожих исполнителей за один запрос к Deezer.
const RELATED_LIMIT: u32 = 20;
/// Исполнителей из связей, чьи популярные треки попадают в стартовый пул.
const SAMPLE_ARTISTS: usize = 6;
/// Популярных треков на исполнителя.
const TOP_PER_ARTIST: u32 = 5;
/// Треков ставится в очередь за раз (при старте и при пополнении).
const CHUNK: usize = 10;
/// Пополнять, когда после текущего трека осталось не больше стольких.
const REFILL_LEFT: usize = 3;
/// Исполнителей, которых раскрываем за одно пополнение.
const EXPAND_PER_REFILL: usize = 3;
/// Окно «недавно играли»: такие треки радио не предлагает (2 часа).
const RECENT_MS: i64 = 2 * 60 * 60 * 1000;
/// Треков фонотеки одного жанра в офлайн-выборке.
const LOCAL_GENRE_LIMIT: u32 = 60;

/// Ключ трека для дедупликации: название и исполнитель в нормализованном виде.
pub type TrackKey = (String, String);

/// Что ставить в очередь.
pub enum Pick {
    /// Запись уже в базе: локальный файл, сохранённая запись или затравка.
    Record(RecordingId),
    /// Трек Deezer: временная запись создаётся при постановке в очередь.
    Remote(RemoteTrack),
}

/// Кандидат радио с ключами для дедупликации и перемешивания.
pub struct Cand {
    pub title_key: String,
    pub artist_key: String,
    pub pick: Pick,
}

impl Cand {
    fn key(&self) -> TrackKey {
        (self.title_key.clone(), self.artist_key.clone())
    }
}

/// Генератор для перемешивания (xorshift64*): криптостойкость не нужна.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    pub fn from_clock() -> Self {
        Self::new(unix_ms() as u64 ^ 0x9E37_79B9_7F4A_7C15)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
}

/// Перестановка Фишера–Йетса.
pub fn shuffle<T>(v: &mut [T], rng: &mut Rng) {
    for i in (1..v.len()).rev() {
        let j = rng.below(i + 1);
        v.swap(i, j);
    }
}

/// Убирает кандидатов из `skip` (уже игранные, недавние) и повторы внутри списка; порядок сохраняется.
pub fn fresh(cands: Vec<Cand>, skip: &HashSet<TrackKey>) -> Vec<Cand> {
    let mut seen: HashSet<TrackKey> = HashSet::new();
    cands
        .into_iter()
        .filter(|c| {
            let key = c.key();
            !skip.contains(&key) && seen.insert(key)
        })
        .collect()
}

/// Перемешивает кандидатов так, чтобы один исполнитель не шёл подряд, пока есть другие.
/// Раунд: каждый исполнитель отдаёт по одному треку в случайном порядке; на стыке раундов
/// первый исполнитель не повторяет предыдущего.
pub fn interleave(cands: Vec<Cand>, rng: &mut Rng) -> Vec<Cand> {
    let mut groups: Vec<(String, Vec<Cand>)> = Vec::new();
    for c in cands {
        match groups.iter_mut().find(|(k, _)| *k == c.artist_key) {
            Some((_, list)) => list.push(c),
            None => groups.push((c.artist_key.clone(), vec![c])),
        }
    }
    for (_, list) in &mut groups {
        shuffle(list, rng);
    }
    let total: usize = groups.iter().map(|(_, l)| l.len()).sum();
    let mut out = Vec::with_capacity(total);
    let mut last: Option<String> = None;
    loop {
        let mut live: Vec<usize> = (0..groups.len()).filter(|&i| !groups[i].1.is_empty()).collect();
        if live.is_empty() {
            break;
        }
        shuffle(&mut live, rng);
        if live.len() > 1 && last.as_deref() == Some(groups[live[0]].0.as_str()) {
            live.swap(0, 1);
        }
        for i in live {
            let c = groups[i].1.remove(0);
            last = Some(c.artist_key.clone());
            out.push(c);
        }
    }
    out
}

/// Состояние сессии радио (живёт в потоке ядра). `epoch` отсекает ответы устаревших заданий.
#[derive(Default)]
pub(super) struct RadioState {
    epoch: u64,
    active: bool,
    /// Задание в рабочем потоке: второе не запускаем.
    busy: bool,
    /// Исполнитель затравки: для офлайн-выборки.
    seed_artist: String,
    /// Трек-затравка: ставится первым.
    seed_track: Option<RecordingId>,
    /// Заготовленные, ещё не поставленные кандидаты.
    pool: VecDeque<Cand>,
    /// Ключи треков, уже поставленных в эту сессию.
    played: HashSet<TrackKey>,
    /// Исполнители Deezer, которых уже раскрыли или взяли в стартовый пул.
    visited: HashSet<u64>,
    /// Исполнители, чьи связи ещё не раскрыты (в порядке обхода в ширину).
    frontier: VecDeque<u64>,
    /// Обложки кандидатов (URL → ключ); уходят в кеш поиска при первой постановке.
    covers: Vec<(String, CoverKey)>,
}

/// Задание рабочего потока.
enum Job {
    /// Старт: популярные треки затравки и выбранных из её связей.
    Start { artist: String },
    /// Пополнение: топ и связи этих исполнителей.
    Expand { ids: Vec<u64> },
}

/// Ответ рабочего потока (`Msg::Radio`).
pub(super) struct RadioMsg {
    epoch: u64,
    start: bool,
    result: Result<Fetched, String>,
}

/// Данные из сети: треки, обложки и связи исполнителей.
pub(super) struct Fetched {
    tracks: Vec<RemoteTrack>,
    covers: Vec<(String, CoverKey)>,
    /// Исполнители, которых раскрыли (для старта — затравка и выбранные из связей).
    visited: Vec<u64>,
    /// Связи, которые ещё предстоит раскрыть.
    frontier: Vec<u64>,
}

impl Core {
    /// Радио от трека или исполнителя (`UiCommand::StartRadio`): очередь заменяется.
    pub(super) fn start_radio(&mut self, seed: RadioSeed) {
        let (title, artist, seed_track) = match seed {
            RadioSeed::Track { recording_id } => {
                let info = self
                    .db
                    .recording_meta(recording_id)
                    .ok()
                    .flatten()
                    .map(|m| (m.title, m.artist))
                    .or_else(|| self.remote.recording_title_artist(recording_id));
                match info {
                    Some((title, artist)) => (Some(title), artist, Some(recording_id)),
                    None => return self.error(tr("Радио: трек не найден")),
                }
            }
            RadioSeed::Artist { name } => (None, name, None),
        };
        let artist = artist.trim().to_owned();
        if artist.is_empty() || artist == UNKNOWN_ARTIST {
            return self.error(tr("Радио: у трека не указан исполнитель"));
        }
        let epoch = self.radio.epoch + 1;
        self.radio = RadioState { epoch, active: true, seed_artist: artist.clone(), seed_track, ..Default::default() };
        if let Some(title) = &title {
            self.radio.played.insert((normalize(title), normalize(&artist)));
        }
        let (_, _, playable) = self.deezer_provider();
        if self.online_metadata && playable {
            self.radio.busy = true;
            self.spawn_radio(epoch, true, Job::Start { artist });
        } else {
            self.radio_start_local(true);
        }
    }

    /// Конец сессии: очередь заменили (`ClearQueue`). Ответы прежних заданий отбрасываются.
    pub(super) fn radio_stop(&mut self) {
        self.radio = RadioState { epoch: self.radio.epoch + 1, ..Default::default() };
    }

    /// Ответ рабочего потока радио.
    pub(super) fn finish_radio(&mut self, msg: RadioMsg) {
        if msg.epoch != self.radio.epoch || !self.radio.active {
            return;
        }
        self.radio.busy = false;
        match (msg.start, msg.result) {
            (true, Ok(f)) => {
                let cands = self.radio_absorb(f);
                self.radio_fill(cands);
                if self.radio.pool.is_empty() {
                    self.radio_start_local(false);
                } else {
                    self.radio_start_queue(false);
                }
            }
            (true, Err(e)) => {
                log::info!("радио: сеть недоступна, берём фонотеку: {e}");
                self.radio_start_local(true);
            }
            (false, Ok(f)) => {
                let cands = self.radio_absorb(f);
                self.radio_fill(cands);
                self.radio_refill_check();
            }
            (false, Err(e)) => log::info!("радио: пополнение не удалось: {e}"),
        }
    }

    /// Пополнение: вызывается при старте каждого трека. Когда после текущего осталось мало,
    /// ставит заготовленные треки или раскрывает следующих исполнителей в рабочем потоке.
    pub(super) fn radio_refill_check(&mut self) {
        if !self.radio.active || self.radio.busy {
            return;
        }
        let Some(idx) = self.queue.active_id().and_then(|id| self.queue.index_of(id)) else { return };
        let left = self.queue.entries().len() - idx - 1;
        if left > REFILL_LEFT {
            return;
        }
        let picks = self.radio_take(CHUNK);
        if !picks.is_empty() {
            self.radio_append(picks);
            return;
        }
        let (_, _, playable) = self.deezer_provider();
        if self.online_metadata && playable && !self.radio.frontier.is_empty() {
            let mut ids = Vec::new();
            while ids.len() < EXPAND_PER_REFILL {
                let Some(id) = self.radio.frontier.pop_front() else { break };
                if self.radio.visited.insert(id) {
                    ids.push(id);
                }
            }
            if !ids.is_empty() {
                self.radio.busy = true;
                let epoch = self.radio.epoch;
                self.spawn_radio(epoch, false, Job::Expand { ids });
            }
            return;
        }
        // Без сети: новая выборка из фонотеки (случайный порядок даёт другие треки).
        let artist = self.radio.seed_artist.clone();
        let cands = self.radio_local_cands(&artist);
        self.radio_fill(cands);
        let picks = self.radio_take(CHUNK);
        if !picks.is_empty() {
            self.radio_append(picks);
        }
    }

    /// Очередь = затравка и первые треки радио; старт воспроизведения.
    fn radio_start_queue(&mut self, offline: bool) {
        let mut picks: Vec<Pick> = self.radio.seed_track.map(Pick::Record).into_iter().collect();
        picks.extend(self.radio_take(CHUNK));
        if picks.is_empty() {
            self.radio.active = false;
            let text = if offline { tr("Радио недоступно без интернета") } else { tr("Для радио не нашлось похожих треков") };
            return self.error(text);
        }
        self.abandon_pending();
        self.handle_ui(UiCommand::Stop);
        self.handle_ui(UiCommand::SetShuffle { enabled: false });
        self.queue.clear(false);
        let ids = self.radio_enqueue(picks);
        self.queue_reset();
        self.playback_changed();
        match ids.first().copied() {
            Some(first) => self.play_entry(first),
            None => {
                self.radio.active = false;
                self.error(tr("Радио: не удалось поставить треки в очередь"));
            }
        }
    }

    /// Старт без сети (или после неудачи сети): выборка из фонотеки.
    fn radio_start_local(&mut self, offline: bool) {
        let artist = self.radio.seed_artist.clone();
        let cands = self.radio_local_cands(&artist);
        self.radio_fill(cands);
        self.radio_start_queue(offline);
    }

    /// Ставит в конец очереди без запуска воспроизведения.
    fn radio_append(&mut self, picks: Vec<Pick>) {
        self.radio_enqueue(picks);
        self.queue_reset();
    }

    /// Добавляет кандидатов в пул, перемешав их и убрав уже игранные и недавние.
    fn radio_fill(&mut self, cands: Vec<Cand>) {
        let mut skip = self.radio_skip();
        skip.extend(self.radio.pool.iter().map(Cand::key));
        let mut rng = Rng::from_clock();
        let mixed = interleave(fresh(cands, &skip), &mut rng);
        self.radio.pool.extend(mixed);
    }

    /// Берёт из пула до `n` треков, которых ещё не было в сессии и недавно не играли.
    fn radio_take(&mut self, n: usize) -> Vec<Pick> {
        let mut skip = self.radio_skip();
        let mut out = Vec::new();
        while out.len() < n {
            let Some(c) = self.radio.pool.pop_front() else { break };
            let key = c.key();
            if !skip.insert(key.clone()) {
                continue;
            }
            self.radio.played.insert(key);
            out.push(c.pick);
        }
        out
    }

    /// Ключи, которые радио не предлагает: поставленные в сессии и играные за последние два часа.
    fn radio_skip(&self) -> HashSet<TrackKey> {
        let mut skip = self.radio.played.clone();
        if let Ok(keys) = self.db.radio_recent_keys(unix_ms() - RECENT_MS) {
            skip.extend(keys);
        }
        skip
    }

    /// Ставит записи в конец очереди. Треки Deezer сперва регистрируются как временные записи.
    fn radio_enqueue(&mut self, picks: Vec<Pick>) -> Vec<QueueEntryId> {
        let (pid, pname, _) = self.deezer_provider();
        let mut ids = Vec::with_capacity(picks.len());
        for pick in picks {
            let rid = match pick {
                Pick::Record(rid) => rid,
                Pick::Remote(track) => {
                    // Обложки уходят в кеш поиска при первой регистрации; дальше берутся оттуда.
                    let covers = std::mem::take(&mut self.radio.covers);
                    match self.remote.register_tracks(&self.db, vec![track], &pid, &pname, covers).first() {
                        Some(row) => row.recording_id,
                        None => continue,
                    }
                }
            };
            if let Some((rid, cand)) = self.promote_for_queue(rid, None) {
                ids.push(self.queue.append(rid, cand));
            }
        }
        ids
    }

    /// Учитывает ответ сети: раскрытые исполнители, связи, обложки. Возвращает кандидатов.
    fn radio_absorb(&mut self, f: Fetched) -> Vec<Cand> {
        self.radio.visited.extend(f.visited);
        for id in f.frontier {
            if !self.radio.visited.contains(&id) && !self.radio.frontier.contains(&id) {
                self.radio.frontier.push_back(id);
            }
        }
        self.radio.covers.extend(f.covers);
        self.radio_cands(f.tracks)
    }

    /// Трек Deezer → кандидат. Если такой трек есть в фонотеке, играем локальный файл.
    fn radio_cands(&self, tracks: Vec<RemoteTrack>) -> Vec<Cand> {
        tracks
            .into_iter()
            .map(|t| {
                let title_key = normalize(&t.title);
                let artist_key = normalize(&t.artist);
                let pick = match self.db.radio_local_match(&t.title, &t.artist) {
                    Ok(Some(row)) => Pick::Record(row.recording_id),
                    _ => Pick::Remote(t),
                };
                Cand { title_key, artist_key, pick }
            })
            .collect()
    }

    /// Офлайн-кандидаты: треки исполнителя и случайные треки того же жанра из фонотеки.
    fn radio_local_cands(&self, artist: &str) -> Vec<Cand> {
        let mut rows = Vec::new();
        if let Ok(page) = self.db.artist_detail(artist) {
            rows.extend(page.tracks);
        }
        if let Ok(Some(genre)) = self.db.radio_artist_genre(artist)
            && let Ok(more) = self.db.radio_genre_tracks(&genre, artist, LOCAL_GENRE_LIMIT)
        {
            rows.extend(more);
        }
        rows.into_iter()
            .map(|t| Cand {
                title_key: normalize(&t.title),
                artist_key: normalize(&t.artist),
                pick: Pick::Record(t.recording_id),
            })
            .collect()
    }

    /// Запускает задание в рабочем потоке; ответ придёт как `Msg::Radio`.
    fn spawn_radio(&mut self, epoch: u64, start: bool, job: Job) {
        let (http, memo, tx, dir) =
            (self.online_http.clone(), self.online_memo.clone(), self.self_tx.clone(), self.covers_dir.clone());
        let spawned = thread::Builder::new().name("radio".into()).spawn(move || {
            let store = CoverStore::new(&dir).ok();
            let result = match job {
                Job::Start { artist } => fetch_start(&http, store.as_ref(), &memo, &artist),
                Job::Expand { ids } => fetch_expand(&http, store.as_ref(), &memo, &ids),
            };
            let _ = tx.send(Msg::Radio(RadioMsg { epoch, start, result }));
        });
        if let Err(e) = spawned {
            log::warn!("поток радио не запущен: {e}");
            self.finish_radio(RadioMsg { epoch, start, result: Err(e.to_string()) });
        }
    }
}

/// Старт: исполнитель затравки, его популярные треки и популярные треки нескольких связанных.
fn fetch_start(http: &Http, store: Option<&CoverStore>, memo: &CoverMemo, artist: &str) -> Result<Fetched, String> {
    let dz = Deezer::new(http.clone());
    let found = dz.search_artist(artist).map_err(|e| e.to_string())?;
    let seed = pick_artist(artist, &found).ok_or_else(|| tr("Исполнителя нет в каталоге Deezer").to_owned())?;
    let seed_id = seed.id;
    let mut tracks = dz.artist_top(seed_id, TOP_PER_ARTIST).map_err(|e| e.to_string())?;
    let related = dz.artist_related(seed_id, RELATED_LIMIT).map_err(|e| e.to_string())?;
    let mut others: Vec<u64> = related.iter().map(|a| a.id).filter(|id| *id != seed_id).collect();
    shuffle(&mut others, &mut Rng::from_clock());
    let sample: Vec<u64> = others.iter().take(SAMPLE_ARTISTS).copied().collect();
    let frontier = others[sample.len()..].to_vec();
    for id in &sample {
        match dz.artist_top(*id, TOP_PER_ARTIST) {
            Ok(list) => tracks.extend(list),
            Err(e) => log::info!("радио: популярные треки исполнителя {id}: {e}"),
        }
    }
    let mut visited = vec![seed_id];
    visited.extend(sample);
    Ok(pack(http, store, memo, tracks, visited, frontier))
}

/// Пополнение: популярные треки и связи выбранных исполнителей (поиск в ширину по связям).
fn fetch_expand(http: &Http, store: Option<&CoverStore>, memo: &CoverMemo, ids: &[u64]) -> Result<Fetched, String> {
    let dz = Deezer::new(http.clone());
    let mut tracks = Vec::new();
    let mut frontier = Vec::new();
    let mut answered = false;
    for id in ids {
        match dz.artist_top(*id, TOP_PER_ARTIST) {
            Ok(list) => {
                answered = true;
                tracks.extend(list);
            }
            Err(e) => log::info!("радио: популярные треки исполнителя {id}: {e}"),
        }
        match dz.artist_related(*id, RELATED_LIMIT) {
            Ok(related) => {
                answered = true;
                frontier.extend(related.iter().map(|a| a.id));
            }
            Err(e) => log::info!("радио: связи исполнителя {id}: {e}"),
        }
    }
    if !answered {
        return Err(tr("Deezer не ответил").to_owned());
    }
    Ok(pack(http, store, memo, tracks, Vec::new(), frontier))
}

/// Треки Deezer → `RemoteTrack`, обложки скачиваются здесь же (в рабочем потоке).
fn pack(
    http: &Http,
    store: Option<&CoverStore>,
    memo: &CoverMemo,
    tracks: Vec<DzTrack>,
    visited: Vec<u64>,
    frontier: Vec<u64>,
) -> Fetched {
    let tracks: Vec<RemoteTrack> = tracks.iter().map(remote_track).collect();
    let urls: Vec<String> = tracks.iter().filter_map(|t| t.cover_url.clone()).collect();
    let covers = fetch_covers(http, store, memo, urls).into_iter().collect();
    Fetched { tracks, covers, visited, frontier }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(title: &str, artist: &str, id: i64) -> Cand {
        Cand { title_key: normalize(title), artist_key: normalize(artist), pick: Pick::Record(RecordingId(id)) }
    }

    fn artists(list: &[Cand]) -> Vec<String> {
        list.iter().map(|c| c.artist_key.clone()).collect()
    }

    #[test]
    fn interleave_keeps_same_artist_apart() {
        // Три исполнителя по три трека: раунды полные, соседних одинаковых быть не должно.
        let mut input = Vec::new();
        let mut id = 1;
        for artist in ["A", "B", "C"] {
            for t in 0..3 {
                input.push(cand(&format!("t{t}"), artist, id));
                id += 1;
            }
        }
        for seed in 1..40 {
            let out = interleave(input.iter().map(|c| cand(&c.title_key, &c.artist_key, 0)).collect(), &mut Rng::new(seed));
            assert_eq!(out.len(), 9, "ни один трек не теряется");
            let names = artists(&out);
            assert!(names.windows(2).all(|w| w[0] != w[1]), "исполнители подряд: {names:?}");
        }
    }

    #[test]
    fn interleave_keeps_every_track_once() {
        let input = vec![cand("x", "A", 1), cand("y", "A", 2), cand("z", "B", 3)];
        let mut ids: Vec<i64> = interleave(input, &mut Rng::new(7))
            .iter()
            .map(|c| match c.pick {
                Pick::Record(r) => r.0,
                Pick::Remote(_) => -1,
            })
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, [1, 2, 3]);
    }

    #[test]
    fn fresh_drops_played_and_repeated_tracks() {
        let mut skip = HashSet::new();
        skip.insert((normalize("Played"), normalize("Band")));
        let input = vec![
            cand("New", "Band", 1),
            cand("new", " BAND ", 2),
            cand("Played", "Band", 3),
            cand("Other", "Band", 4),
        ];
        let out = fresh(input, &skip);
        let ids: Vec<i64> = out
            .iter()
            .map(|c| match c.pick {
                Pick::Record(r) => r.0,
                Pick::Remote(_) => -1,
            })
            .collect();
        assert_eq!(ids, [1, 4], "повтор и игранный трек отброшены");
    }

    #[test]
    fn rng_shuffle_is_a_permutation() {
        let mut v: Vec<u32> = (0..50).collect();
        shuffle(&mut v, &mut Rng::new(42));
        let mut sorted = v.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..50).collect::<Vec<u32>>());
        assert_ne!(v, (0..50).collect::<Vec<u32>>());
    }
}
