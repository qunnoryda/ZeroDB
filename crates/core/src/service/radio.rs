//! Радио (2.0): бесконечная очередь похожих треков от трека или исполнителя.
//!
//! Похожее ищется вокруг песен-ориентиров (радио песни YouTube Music, `song_radio.rs`) и по связям
//! исполнителей Deezer (`/artist/{id}/related`); порядок решает `radio/pick.rs`. Реакции слушателя меняют
//! подбор на ходу: понравившиеся новинки становятся ориентирами, пропуски лишают ориентир доверия.
//! Сеть идёт в рабочем потоке, очередь меняет только поток ядра. Без сети (или при выключенных
//! запросах) — жанр и исполнители самой фонотеки. Сессия заканчивается, когда очередь заменяют другим
//! способом (`ClearQueue`).

mod pick;

use core_model::i18n::tr;
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::thread;

use core_model::*;
use metadata::DzTrack;
use providers::local::UNKNOWN_ARTIST;

use super::advice::{RELATED, Version, closeness, own_versions, song_forms, song_length, versions};
use super::mixes::NetCatalog;
use super::song_radio::{Landmark, SongRadios};
use super::wave::{Signal, left_signal};
use super::{Core, MixCatalog, Msg, unix_ms};
use crate::online::{NetTrack, pick_artist};
use pick::{Cand, Pick, Picker};

/// Похожих исполнителей за один запрос к Deezer.
const RELATED_LIMIT: u32 = 20;
/// Исполнителей из связей, чьи популярные треки попадают в стартовый пул.
const SAMPLE_ARTISTS: usize = 6;
/// Популярных треков на исполнителя.
const TOP_PER_ARTIST: u32 = 5;
/// Песен исполнителя-затравки, вокруг которых ищем похожее.
const ARTIST_SONGS: usize = 2;
/// Треков ставится в очередь за раз. Впереди их немного, чтобы реакции были слышны скоро.
const CHUNK: usize = 5;
/// Пополнять, когда после текущего трека осталось не больше стольких.
const REFILL_LEFT: usize = 3;
/// Искать ещё, когда заготовленных кандидатов меньше.
const POOL_LOW: usize = 15;
/// Исполнителей, которых раскрываем за одно пополнение.
const EXPAND_PER_REFILL: usize = 3;
/// Окно «недавно играли»: такие треки радио не предлагает (2 часа).
const RECENT_MS: i64 = 2 * 60 * 60 * 1000;
/// Треков фонотеки одного жанра в офлайн-выборке.
const LOCAL_GENRE_LIMIT: u32 = 60;
/// История и избранное, по которым узнаём знакомое.
const HISTORY_LIMIT: u32 = 20_000;
const FAVORITES_LIMIT: u32 = 3_000;

/// Ключ трека для дедупликации: название и исполнитель в нормализованном виде.
pub type TrackKey = (String, String);

/// Кто посоветовал трек: песня-ориентир или связи исполнителя Deezer.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    Song(TrackKey),
    Artist(u64),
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

    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    /// Дробь от 0 до 1 (единица не выпадает).
    pub fn unit(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / (1u32 << 24) as f32
    }
}

/// Перестановка Фишера–Йетса.
pub fn shuffle<T>(v: &mut [T], rng: &mut Rng) {
    for i in (1..v.len()).rev() {
        let j = rng.below(i + 1);
        v.swap(i, j);
    }
}

/// Песни, которые слушатель уже знает, и версии, которые он включает сам.
#[derive(Default)]
struct Familiar {
    forms: HashSet<TrackKey>,
    versions: HashSet<Version>,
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
    picker: Option<Picker>,
    familiar: Familiar,
    /// Заготовленные, ещё не поставленные кандидаты.
    pool: Vec<Cand>,
    /// Все написания песен, уже поставленных в эту сессию.
    played: HashSet<TrackKey>,
    /// Исполнители поставленных треков по порядку.
    artists: Vec<String>,
    /// Вхождения очереди, поставленные радио, в порядке постановки.
    queued: Vec<(QueueEntryId, Cand)>,
    /// Трек, о котором сигнал уже учтён: одно включение — один сигнал.
    judged: Option<QueueEntryId>,
    liked: HashSet<RecordingId>,
    /// Исполнители Deezer, которых уже раскрыли или взяли в стартовый пул.
    visited: HashSet<u64>,
    /// Исполнители, чьи связи ещё не раскрыты (в порядке обхода в ширину).
    frontier: VecDeque<u64>,
}

/// Задание рабочего потока: где искать похожее.
struct Job {
    /// Старт: исполнитель затравки. Его популярные треки, связи, а если песен нет — и ориентиры.
    artist: Option<String>,
    /// Пополнение: топ и связи этих исполнителей Deezer.
    expand: Vec<u64>,
    /// Песни-ориентиры.
    songs: Vec<Landmark>,
    /// Какие каталоги можно играть.
    deezer: bool,
    ytmusic: bool,
}

/// Ответ рабочего потока (`Msg::Radio`).
pub(super) struct RadioMsg {
    epoch: u64,
    start: bool,
    result: Result<Fetched, String>,
}

/// Данные из сети: советы и связи исполнителей.
#[derive(Default)]
pub(super) struct Fetched {
    /// Советы каждого ориентира: треки и близость от 0 до 1.
    advice: Vec<(Source, Vec<(NetTrack, f32)>)>,
    /// Исполнители, которых раскрыли (для старта — затравка и выбранные из связей).
    visited: Vec<u64>,
    /// Связи, которые ещё предстоит раскрыть.
    frontier: Vec<u64>,
}

impl Core {
    /// Радио от трека или исполнителя (`UiCommand::StartRadio`): очередь заменяется.
    pub(super) fn start_radio(&mut self, seed: RadioSeed) {
        let (seed_song, artist, seed_track) = match seed {
            RadioSeed::Track { recording_id } => {
                let info = self
                    .db
                    .recording_meta(recording_id)
                    .ok()
                    .flatten()
                    .map(|m| (m.title, m.artist, m.duration_ms))
                    .or_else(|| self.remote.recording_title_artist(recording_id).map(|(t, a)| (t, a, None)));
                match info {
                    Some((title, artist, ms)) => (Some((title, ms)), artist, Some(recording_id)),
                    None => return self.error(tr("Радио: трек не найден")),
                }
            }
            RadioSeed::Artist { name } => (None, name, None),
        };
        let artist = artist.trim().to_owned();
        if artist.is_empty() || artist == UNKNOWN_ARTIST {
            return self.error(tr("Радио: у трека не указан исполнитель"));
        }
        self.wave_cancel_start();
        let mut picker = Picker::new(Rng::from_clock(), self.reactions.habits(unix_ms()));
        let mut songs = Vec::new();
        let mut played = HashSet::new();
        if let Some((title, duration_ms)) = seed_song {
            let forms = song_forms(&title, &artist);
            if let Some(key) = forms.first().cloned() {
                let video = seed_track.and_then(|id| self.song_video(id));
                let song = Landmark { key, title, artist: artist.clone(), duration_ms, video };
                picker.start_from(&song);
                songs.push(song);
            }
            played.extend(forms);
        }
        self.radio = RadioState {
            epoch: self.radio.epoch + 1,
            active: true,
            seed_artist: artist.clone(),
            seed_track,
            picker: Some(picker),
            familiar: self.radio_familiar(),
            played,
            ..Default::default()
        };
        if !self.radio_spawn(true, Some(artist), Vec::new(), songs) {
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
                self.radio_absorb(f);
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
                self.radio_absorb(f);
                self.radio_refill(false);
            }
            (false, Err(e)) => log::info!("радио: пополнение не удалось: {e}"),
        }
    }

    /// Пополнение: вызывается при старте каждого трека. Когда после текущего осталось мало, ставит заготовленные
    /// треки; когда мало и заготовленных — ищет вокруг новых ориентиров.
    pub(super) fn radio_refill_check(&mut self) {
        self.radio_refill(true);
    }

    /// `ahead` — искать заранее, пока впереди ещё есть что играть.
    fn radio_refill(&mut self, ahead: bool) {
        if !self.radio.active {
            return;
        }
        let queue = &self.queue;
        self.radio.queued.retain(|(id, _)| queue.get(*id).is_some());
        let Some(idx) = self.queue.active_id().and_then(|id| self.queue.index_of(id)) else { return };
        let short = self.queue.entries().len() - idx - 1 <= REFILL_LEFT;
        let empty = short && !self.radio_append();
        if self.radio.busy || !(empty || ahead && self.radio.pool.len() < POOL_LOW) {
            return;
        }
        if !self.radio_look_around() && empty {
            // Без сети: новая выборка из фонотеки (случайный порядок даёт другие треки).
            self.radio_add_local();
            self.radio_append();
        }
    }

    /// Ищет вокруг новых ориентиров и следующих исполнителей. `false` — негде.
    fn radio_look_around(&mut self) -> bool {
        let Some(picker) = self.radio.picker.as_mut() else { return false };
        if !self.online_metadata {
            return false;
        }
        let songs = picker.landmarks(&self.radio.queued.iter().map(|q| &q.1).collect::<Vec<_>>());
        let mut ids = Vec::new();
        while ids.len() < EXPAND_PER_REFILL {
            let Some(id) = self.radio.frontier.pop_front() else { break };
            if self.radio.visited.insert(id) {
                ids.push(id);
            }
        }
        self.radio_spawn(false, None, ids, songs)
    }

    // ------------------------------------------------------------------ реакции

    /// Активный трек оставляют: `finished` — доиграл, иначе слушатель перешёл дальше.
    pub(super) fn radio_leave(&mut self, finished: bool) {
        let playing = matches!(
            self.status,
            PlaybackStatus::Playing | PlaybackStatus::Paused | PlaybackStatus::PreparingPending
        );
        let Some(id) = self.queue.active_id() else { return };
        if !self.radio.active || self.radio.judged == Some(id) || !playing || self.track_seq.is_none() {
            return;
        }
        if let Some(signal) = left_signal(finished, self.current_position(), self.duration_ms.unwrap_or(0))
            && self.radio_signal(id, signal)
        {
            self.radio.judged = Some(id);
        }
    }

    /// Запись добавили в избранное.
    pub(super) fn radio_liked(&mut self, recording: RecordingId) {
        let ours = |id: &QueueEntryId| self.queue.get(*id).is_some_and(|e| e.recording_id == recording);
        let Some(id) = self.radio.queued.iter().map(|q| q.0).find(ours) else { return };
        if self.radio.active && self.radio.liked.insert(recording) {
            self.radio_signal(id, Signal::Like);
        }
    }

    fn radio_signal(&mut self, id: QueueEntryId, signal: Signal) -> bool {
        let Some(cand) = self.radio.queued.iter().find(|q| q.0 == id).map(|q| q.1.clone()) else { return false };
        let Some(picker) = self.radio.picker.as_mut() else { return false };
        picker.signal(signal, &cand);
        let found = picker.found_something();
        self.react(Some(signal), &cand.song.title, &cand.song.artist);
        // Вокруг понравившейся новинки ищем сразу, не дожидаясь конца запаса.
        if found && !self.radio.busy {
            self.radio_look_around();
        }
        true
    }

    // ------------------------------------------------------------------ очередь

    /// Очередь = затравка и первые треки радио; старт воспроизведения.
    fn radio_start_queue(&mut self, offline: bool) {
        let picks = self.radio_take(CHUNK);
        if self.radio.seed_track.is_none() && picks.is_empty() {
            self.radio.active = false;
            let text = if offline { tr("Радио недоступно без интернета") } else { tr("Для радио не нашлось похожих треков") };
            return self.error(text);
        }
        self.wave_stop();
        self.abandon_pending();
        self.handle_ui(UiCommand::Stop);
        self.handle_ui(UiCommand::SetShuffle { enabled: false });
        self.queue.clear(false);
        let seed = self.radio.seed_track.and_then(|rid| self.promote_for_queue(rid, None));
        let seed = seed.map(|(rid, cand)| self.queue.append(rid, cand));
        let first = self.radio_enqueue(picks);
        self.queue_reset();
        self.playback_changed();
        match seed.or(first) {
            Some(first) => self.play_entry(first),
            None => {
                self.radio.active = false;
                self.error(tr("Радио: не удалось поставить треки в очередь"));
            }
        }
    }

    /// Старт без сети (или после неудачи сети): выборка из фонотеки.
    fn radio_start_local(&mut self, offline: bool) {
        self.radio_add_local();
        self.radio_start_queue(offline);
    }

    /// Ставит заготовленные треки в конец очереди без запуска воспроизведения. `false` — ставить нечего.
    fn radio_append(&mut self) -> bool {
        let picks = self.radio_take(CHUNK);
        if picks.is_empty() {
            return false;
        }
        self.radio_enqueue(picks);
        self.queue_reset();
        true
    }

    /// Берёт из пула до `n` треков, которых ещё не было в сессии и недавно не играли.
    fn radio_take(&mut self, n: usize) -> Vec<Cand> {
        let recent = self.radio_recent();
        let radio = &mut self.radio;
        let Some(picker) = radio.picker.as_mut() else { return Vec::new() };
        radio.pool.retain(|c| !c.forms.iter().any(|f| radio.played.contains(f) || recent.contains(f)));
        let picks = picker.take(&mut radio.pool, &radio.artists, n);
        for c in &picks {
            radio.played.extend(c.forms.iter().cloned());
            radio.artists.push(c.song.key.1.clone());
        }
        picks
    }

    /// Песни, игравшие за последние два часа.
    fn radio_recent(&self) -> HashSet<TrackKey> {
        let keys = self.db.radio_recent_keys(unix_ms() - RECENT_MS).unwrap_or_default();
        keys.iter().flat_map(|(title, artist)| song_forms(title, artist)).collect()
    }

    /// Что слушатель уже знает: история и избранное.
    fn radio_familiar(&self) -> Familiar {
        let load = || -> storage::Result<Familiar> {
            let now = unix_ms();
            let listens = self.db.mix_listens(now, HISTORY_LIMIT)?;
            let mut ids: Vec<RecordingId> = listens.iter().map(|l| l.recording_id).collect();
            ids.extend(self.db.mix_favorites(now, FAVORITES_LIMIT)?);
            ids.sort_unstable_by_key(|r| r.0);
            ids.dedup();
            let rows = self.db.mix_tracks(&ids)?;
            Ok(Familiar {
                forms: rows.iter().flat_map(|r| song_forms(&r.title, &r.artist)).collect(),
                versions: own_versions(rows.iter().map(|r| (r.title.as_str(), r.artist.as_str()))),
            })
        };
        load().inspect_err(|e| log::warn!("радио: вкус не прочитан: {e}")).unwrap_or_default()
    }

    /// Ставит треки в конец очереди; возвращает первое вхождение. Трек каталога сохраняется в базе, обложка
    /// докачивается в фоне.
    fn radio_enqueue(&mut self, picks: Vec<Cand>) -> Option<QueueEntryId> {
        let mut first = None;
        for cand in picks {
            let recording = match &cand.pick {
                Pick::Record(rid) => *rid,
                Pick::Remote(track) => {
                    let (pid, name, _) = self.net_provider(track);
                    let track = track.remote();
                    let url = track.cover_url.clone();
                    let Some(row) = self.remote.register_tracks(&self.db, vec![track], &pid, &name, Vec::new()).pop() else {
                        continue;
                    };
                    let Some((rid, _)) = self.promote_for_queue(row.recording_id, None) else { continue };
                    if let Some(url) = url.filter(|_| row.cover_key.is_none()) {
                        self.remote.fetch_saved_covers(&pid, &name, vec![(rid, url)]);
                    }
                    rid
                }
            };
            if let Some((rid, copy)) = self.promote_for_queue(recording, None) {
                let id = self.queue.append(rid, copy);
                self.radio.queued.push((id, cand));
                first.get_or_insert(id);
            }
        }
        self.apply_promoted_covers();
        first
    }

    // ------------------------------------------------------------------ кандидаты

    /// Учитывает ответ сети: раскрытых исполнителей, связи и советы.
    fn radio_absorb(&mut self, f: Fetched) {
        self.radio.visited.extend(f.visited);
        for id in f.frontier {
            if !self.radio.visited.contains(&id) && !self.radio.frontier.contains(&id) {
                self.radio.frontier.push_back(id);
            }
        }
        let resting = self.reactions.resting(unix_ms());
        for (source, tracks) in f.advice {
            for (track, near) in tracks {
                let (title, artist) = (track.title().to_owned(), track.artist().to_owned());
                let forms = song_forms(&title, &artist);
                let Some(key) = forms.first().cloned() else { continue };
                if forms.iter().any(|f| self.radio.played.contains(f)) {
                    continue;
                }
                // Тот же трек советует ещё один ориентир: советы складываются.
                if let Some(c) = self.radio.pool.iter_mut().find(|c| c.is(&forms)) {
                    if !c.sources.iter().any(|s| s.0 == source) {
                        c.sources.push((source.clone(), near));
                    }
                    continue;
                }
                let own = self.library_match(&title, &artist);
                let known = own.is_some() || forms.iter().any(|f| self.radio.familiar.forms.contains(f));
                let allowed = &self.radio.familiar.versions;
                let fits = known
                    || song_length(track.duration_ms()) && versions(&title, &artist).iter().all(|v| allowed.contains(v));
                if !fits || resting(&forms, known) {
                    continue;
                }
                let video = if let NetTrack::YtMusic(t) = &track { Some(t.video_id.clone()) } else { None };
                let song = Landmark { key, title, artist, duration_ms: track.duration_ms(), video };
                // Что есть в фонотеке, играет своим файлом.
                let pick = own.map_or(Pick::Remote(track), Pick::Record);
                self.radio.pool.push(Cand { song, forms, pick, known, sources: vec![(source.clone(), near)] });
            }
        }
    }

    /// Без сети: треки исполнителя и случайные треки того же жанра из фонотеки.
    fn radio_add_local(&mut self) {
        let artist = self.radio.seed_artist.clone();
        let mut rows = Vec::new();
        if let Ok(page) = self.db.artist_detail(&artist) {
            rows.extend(page.tracks);
        }
        if let Ok(Some(genre)) = self.db.radio_artist_genre(&artist)
            && let Ok(more) = self.db.radio_genre_tracks(&genre, &artist, LOCAL_GENRE_LIMIT)
        {
            rows.extend(more);
        }
        for t in rows {
            let forms = song_forms(&t.title, &t.artist);
            let Some(key) = forms.first().cloned() else { continue };
            if self.radio.pool.iter().any(|c| c.is(&forms)) {
                continue;
            }
            let song = Landmark { key, title: t.title, artist: t.artist, duration_ms: None, video: None };
            let pick = Pick::Record(t.recording_id);
            self.radio.pool.push(Cand { song, forms, pick, known: true, sources: Vec::new() });
        }
    }

    /// Запускает поиск в рабочем потоке; ответ придёт как `Msg::Radio`. `false` — искать негде.
    fn radio_spawn(&mut self, start: bool, artist: Option<String>, expand: Vec<u64>, songs: Vec<Landmark>) -> bool {
        let (deezer, ytmusic) = (self.deezer_provider().2, self.ytmusic_provider().2);
        let job = Job { artist, expand, songs, deezer, ytmusic };
        let useful = deezer && (job.artist.is_some() || !job.expand.is_empty()) || ytmusic && !job.songs.is_empty();
        if !self.online_metadata || !useful {
            return false;
        }
        self.radio.busy = true;
        let epoch = self.radio.epoch;
        let (http, custom, radios, tx) =
            (self.online_http.clone(), self.mix_catalog.clone(), self.song_radios.clone(), self.self_tx.clone());
        let spawned = thread::Builder::new().name("radio".into()).spawn(move || {
            let net = NetCatalog::new(http);
            let cat: &dyn MixCatalog = custom.as_deref().unwrap_or(&net);
            let result = fetch(cat, &radios, job);
            let _ = tx.send(Msg::Radio(RadioMsg { epoch, start, result }));
        });
        if let Err(e) = spawned {
            log::warn!("поток радио не запущен: {e}");
            self.radio.busy = false;
            return false;
        }
        true
    }
}

/// Популярные треки исполнителя как советы: рядом с радио песни они весят меньше.
fn popular(tracks: Vec<DzTrack>) -> Vec<(NetTrack, f32)> {
    let near = |i: usize| (RELATED / (1.0 + 0.15 * i as f64)) as f32;
    tracks.into_iter().enumerate().map(|(i, t)| (t.into(), near(i))).collect()
}

/// Оба каталога сразу. Хватает ответа одного из них.
fn fetch(cat: &dyn MixCatalog, radios: &Arc<SongRadios>, job: Job) -> Result<Fetched, String> {
    let around = |songs: &[Landmark]| -> Result<Vec<(Source, Vec<(NetTrack, f32)>)>, String> {
        if !job.ytmusic || songs.is_empty() {
            return Ok(Vec::new());
        }
        let mut found = radios.around_all(cat, songs)?;
        // Порядок ориентиров, а не случайный порядок `HashMap`.
        let advice = songs.iter().filter_map(|s| Some((Source::Song(s.key.clone()), found.remove(&s.key)?)));
        let near = |list: Vec<metadata::YtTrack>| {
            list.into_iter().enumerate().map(|(i, t)| (t.into(), closeness(i) as f32)).collect()
        };
        Ok(advice.map(|(source, list)| (source, near(list))).collect())
    };
    let (alike, related) = thread::scope(|s| {
        let alike = s.spawn(|| around(&job.songs));
        let related = match &job.artist {
            Some(artist) if job.deezer => fetch_start(cat, artist),
            None if !job.expand.is_empty() => fetch_expand(cat, &job.expand),
            _ => Ok(Fetched::default()),
        };
        (alike.join().unwrap_or_else(|_| Err("поток радио песен упал".to_owned())), related)
    });
    let mut out = match (&alike, related) {
        (_, Ok(f)) => f,
        (Ok(a), Err(e)) if a.iter().any(|a| !a.1.is_empty()) => {
            log::info!("радио: Deezer не ответил, подбираем по песням: {e}");
            Fetched::default()
        }
        (_, Err(e)) => return Err(e),
    };
    match alike {
        Ok(a) => out.advice.extend(a),
        // Без Deezer искать больше негде.
        Err(e) if out.advice.is_empty() => return Err(e),
        Err(e) => log::info!("радио: YouTube Music не ответил, подбираем по Deezer: {e}"),
    }
    // Радио исполнителя: ориентиры — его популярные песни.
    if job.artist.is_some() && job.songs.is_empty() {
        let own = out.advice.first().map(|a| a.1.as_slice()).unwrap_or_default();
        let songs: Vec<Landmark> = own.iter().take(ARTIST_SONGS).filter_map(|(t, _)| landmark(t)).collect();
        match around(&songs) {
            Ok(a) => out.advice.extend(a),
            Err(e) => log::info!("радио: YouTube Music не ответил, подбираем по Deezer: {e}"),
        }
    }
    Ok(out)
}

fn landmark(t: &NetTrack) -> Option<Landmark> {
    let key = song_forms(t.title(), t.artist()).into_iter().next()?;
    Some(Landmark { key, title: t.title().into(), artist: t.artist().into(), duration_ms: t.duration_ms(), video: None })
}

/// Старт: исполнитель затравки, его популярные треки и популярные треки нескольких связанных.
fn fetch_start(cat: &dyn MixCatalog, artist: &str) -> Result<Fetched, String> {
    let found = cat.search_artist(artist)?;
    let seed = pick_artist(artist, &found).ok_or_else(|| tr("Исполнителя нет в каталоге Deezer").to_owned())?;
    let seed_id = seed.id;
    let mut advice = vec![(Source::Artist(seed_id), popular(cat.artist_top(seed_id, TOP_PER_ARTIST)?))];
    let related = cat.artist_related(seed_id, RELATED_LIMIT)?;
    let mut others: Vec<u64> = related.iter().map(|a| a.id).filter(|id| *id != seed_id).collect();
    shuffle(&mut others, &mut Rng::from_clock());
    let sample: Vec<u64> = others.iter().take(SAMPLE_ARTISTS).copied().collect();
    let frontier = others[sample.len()..].to_vec();
    for id in &sample {
        match cat.artist_top(*id, TOP_PER_ARTIST) {
            Ok(list) => advice.push((Source::Artist(*id), popular(list))),
            Err(e) => log::info!("радио: популярные треки исполнителя {id}: {e}"),
        }
    }
    let mut visited = vec![seed_id];
    visited.extend(sample);
    Ok(Fetched { advice, visited, frontier })
}

/// Пополнение: популярные треки и связи выбранных исполнителей (поиск в ширину по связям).
fn fetch_expand(cat: &dyn MixCatalog, ids: &[u64]) -> Result<Fetched, String> {
    let mut out = Fetched::default();
    let mut answered = false;
    for id in ids {
        match cat.artist_top(*id, TOP_PER_ARTIST) {
            Ok(list) => {
                answered = true;
                out.advice.push((Source::Artist(*id), popular(list)));
            }
            Err(e) => log::info!("радио: популярные треки исполнителя {id}: {e}"),
        }
        match cat.artist_related(*id, RELATED_LIMIT) {
            Ok(related) => {
                answered = true;
                out.frontier.extend(related.iter().map(|a| a.id));
            }
            Err(e) => log::info!("радио: связи исполнителя {id}: {e}"),
        }
    }
    if answered { Ok(out) } else { Err(tr("Deezer не ответил").to_owned()) }
}

#[cfg(test)]
mod tests {
    use super::*;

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
