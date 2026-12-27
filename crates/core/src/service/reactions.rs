//! Память о том, как слушатель принимал треки радио и «Моей волны»: лайк, дослушал, пропустил, «Не нравится».
//! По ней радио не предлагает недавно пропущенное, а миксы — пропущенное дважды. Числа — из `WaveMemory.kt`.
//!
//! Память общая для устройств аккаунта (ADR 0005): каждая реакция — своя строка `wave.r.<номер>` в `kv_settings`, она
//! не меняется. «Простить отвергнутое» и «забыть всё» — моменты `wave.forgiven` и `wave.forgotten`: более ранние
//! реакции не в счёт. В резервную копию не входит.

use std::collections::{HashMap, HashSet, VecDeque};

use core_model::DAY_MS;

use super::advice::song_forms;
use super::mixes::pick::{main_artist, song_key};
use super::radio::TrackKey;
use super::shared::{REACTION, parse_reaction, reaction_line};
use super::wave::{Profile, SESSION_MS, Signal};
use super::{Core, unix_ms};

/// Где память и «Не нравится» лежали, пока были у каждого компьютера свои.
const OLD_REACTIONS: &str = "radio.reactions";
const OLD_DISLIKES: &str = "wave.dislikes";
const FORGIVEN: &str = "wave.forgiven";
const FORGOTTEN: &str = "wave.forgotten";
const LIMIT: usize = 2_000;
const HALF_LIFE_DAYS: f64 = 30.0;
/// Долгая склонность за реакцию силы 1 и за «Не нравится»; границы — одна реакция не отвергает.
const HABIT_STEP: f32 = 0.25;
const HABIT_DISLIKE: f32 = -0.6;
const HABIT_RANGE: (f32, f32) = (-0.7, 0.8);

/// Насколько сильна реакция, от -1 до 1. Поведение говорит больше кнопок.
const FINISH: f32 = 1.0;
const MOSTLY_FINISH: f32 = 0.8;
const LIKE: f32 = 0.6;
const DISLIKE: f32 = -0.6;
const SKIP_AT_ONCE: f32 = -1.0;
const SKIP_SOON: f32 = -0.8;
const SKIP_LATE: f32 = -0.4;
/// Пропуск быстрее этого — «сразу» и «скоро».
const AT_ONCE_S: u32 = 15;
const SOON_S: u32 = 30;
/// Без секунд о скором пропуске говорит прослушанная доля, в процентах.
const SOON_PART: u8 = 25;

/// Сила реакции: знак — принял или нет.
pub(super) fn pull(r: &Reaction, signal: Signal) -> f32 {
    match signal {
        Signal::Finish if r.part.is_some_and(|p| p < 95) => MOSTLY_FINISH,
        Signal::Finish => FINISH,
        Signal::Like => LIKE,
        Signal::Dislike => DISLIKE,
        Signal::Skip => match (r.seconds, r.part) {
            (Some(s), _) if s < AT_ONCE_S => SKIP_AT_ONCE,
            (Some(s), _) if s < SOON_S => SKIP_SOON,
            (Some(_), _) => SKIP_LATE,
            (None, Some(p)) if p >= SOON_PART => SKIP_LATE,
            (None, _) => SKIP_SOON,
        },
    }
}

/// Пропустил, едва начав.
pub(super) fn quick(r: &Reaction) -> bool {
    r.signal == Some(Signal::Skip) && r.seconds.map_or_else(|| r.part.is_some_and(|p| p < SOON_PART), |s| s < SOON_S)
}

#[derive(serde::Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub(crate) struct Reaction {
    pub at: i64,
    /// `None` — звучал, но об отношении это не говорит.
    pub signal: Option<Signal>,
    pub title: String,
    pub artist: String,
    /// Дальше — что знала о треке волна; у прежних записей и радио пусто. Доли — в процентах: у всех устройств они равны
    /// точь-в-точь.
    pub energy: Option<u8>,
    pub known: Option<bool>,
    /// Сколько прослушано: доля и секунды.
    pub part: Option<u8>,
    pub seconds: Option<u32>,
    /// Песни-ориентиры, которые посоветовали трек, самые близкие первыми.
    pub sources: Vec<TrackKey>,
}

impl Reaction {
    pub fn energy(&self) -> Option<f32> {
        self.energy.map(|e| f32::from(e) / 100.0)
    }
}

#[derive(Default)]
pub(super) struct Reactions {
    events: VecDeque<Reaction>,
}

impl Reactions {
    /// Отвергнутое до `forgiven` и остальное до `forgotten` не в счёт.
    fn new(mut events: Vec<Reaction>, forgiven: i64, forgotten: i64) -> Self {
        events.retain(|e| e.at > if e.signal == Some(Signal::Dislike) { forgiven } else { forgotten });
        events.sort_by_key(|e| e.at);
        let mut out = Self { events: events.into() };
        out.trim();
        out
    }

    pub(super) fn add(&mut self, event: Reaction) {
        self.events.push_back(event);
        self.trim();
    }

    /// Самое старое уходит; «Не нравится» помним, пока не простят.
    fn trim(&mut self) {
        let mut extra = self.events.len().saturating_sub(LIMIT);
        if extra > 0 {
            self.events.retain(|e| {
                let drop = extra > 0 && e.signal != Some(Signal::Dislike);
                extra -= usize::from(drop);
                !drop
            });
        }
    }

    /// Отвергнутые песни.
    pub fn disliked(&self) -> HashSet<TrackKey> {
        self.events.iter().filter(|e| e.signal == Some(Signal::Dislike)).map(|e| song_key(&e.title, &e.artist)).collect()
    }

    /// Склонность к исполнителю по его ключу. За месяц слабеет вдвое и одна никого не отвергает.
    pub fn habits(&self, now: i64) -> HashMap<String, f32> {
        habits(&self.events, now)
    }

    /// Профиль волны из всего журнала, на каких бы устройствах ни слушали.
    pub fn profile(&self, now: i64) -> Profile {
        let mut profile = Profile::new(&self.events, now);
        let fresh = self.events.iter().filter(|e| e.signal == Some(Signal::Dislike) && now - e.at < SESSION_MS);
        profile.rejected.extend(fresh.map(|e| song_key("", main_artist(&e.artist)).1));
        profile
    }

    /// Песни, которые пока не предлагать. Пропущенная отдыхает 60 дней, дважды пропущенная — полгода,
    /// прозвучавшая — две недели; знакомым (`true`) хватает четырёх дней и одного.
    pub fn resting(&self, now: i64) -> impl Fn(&[TrackKey], bool) -> bool + use<> {
        // Песня → последняя реакция, последний пропуск, пропусков.
        let mut songs: HashMap<TrackKey, (i64, i64, usize)> = HashMap::new();
        for e in &self.events {
            let skip = matches!(e.signal, Some(Signal::Skip | Signal::Dislike));
            for key in song_forms(&e.title, &e.artist) {
                let s = songs.entry(key).or_insert((i64::MIN, i64::MIN, 0));
                s.0 = s.0.max(e.at);
                if skip {
                    s.1 = s.1.max(e.at);
                    s.2 += 1;
                }
            }
        }
        move |forms, known| {
            forms.iter().filter_map(|k| songs.get(k)).any(|(last, skip, skips)| {
                let within = |at: i64, days: i64| at != i64::MIN && now - at < days * DAY_MS;
                (*skips >= 2 && within(*skip, 180)) || within(*skip, if known { 4 } else { 60 }) || within(*last, if known { 1 } else { 14 })
            })
        }
    }

    /// Отвергнутые песни под всеми написаниями.
    pub fn disliked_forms(&self) -> HashSet<TrackKey> {
        self.events.iter().filter(|e| e.signal == Some(Signal::Dislike)).flat_map(|e| song_forms(&e.title, &e.artist)).collect()
    }

    /// Песни, которые за полгода пропустили дважды: миксам они тоже не нужны.
    pub fn unwanted(&self, now: i64) -> HashSet<TrackKey> {
        let mut skips: HashMap<TrackKey, usize> = HashMap::new();
        for e in self.events.iter().filter(|e| e.signal == Some(Signal::Skip) && e.at <= now && now - e.at < 180 * DAY_MS) {
            for key in song_forms(&e.title, &e.artist) {
                *skips.entry(key).or_default() += 1;
            }
        }
        skips.into_iter().filter(|(_, n)| *n >= 2).map(|(k, _)| k).collect()
    }
}

pub(super) fn habits<'a>(events: impl IntoIterator<Item = &'a Reaction>, now: i64) -> HashMap<String, f32> {
    let mut out: HashMap<String, f32> = HashMap::new();
    for e in events {
        let value = match e.signal {
            Some(Signal::Dislike) => HABIT_DISLIKE,
            Some(signal) => HABIT_STEP * pull(e, signal),
            None => continue,
        };
        let days = (now - e.at).max(0) as f64 / DAY_MS as f64;
        *out.entry(song_key("", main_artist(&e.artist)).1).or_default() += (f64::from(value) * 0.5f64.powf(days / HALF_LIFE_DAYS)) as f32;
    }
    out.values_mut().for_each(|v| *v = v.clamp(HABIT_RANGE.0, HABIT_RANGE.1));
    out
}

impl Core {
    pub(super) fn reactions_restore(&mut self) {
        self.reactions_import();
        let moment = |key: &str| self.db.get_setting(key).ok().flatten().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        let rows = self.db.settings_with_prefix(REACTION).inspect_err(|e| log::warn!("реакции не прочитаны: {e}")).unwrap_or_default();
        let events = rows.iter().filter_map(|(_, line)| parse_reaction(line)).collect();
        self.reactions = Reactions::new(events, moment(FORGIVEN), moment(FORGOTTEN));
    }

    /// Память прежних версий — в общую. Один раз: старые ключи пустеют.
    fn reactions_import(&mut self) {
        let old = |key: &str| self.db.get_setting(key).ok().flatten().filter(|v| !v.is_empty());
        let (reactions, dislikes) = (old(OLD_REACTIONS), old(OLD_DISLIKES));
        if reactions.is_none() && dislikes.is_none() {
            return;
        }
        let mut events: Vec<Reaction> = reactions.and_then(|j| serde_json::from_str(&j).ok()).unwrap_or_default();
        let known: HashSet<TrackKey> =
            events.iter().filter(|e| e.signal == Some(Signal::Dislike)).map(|e| song_key(&e.title, &e.artist)).collect();
        let dislikes: Vec<TrackKey> = dislikes.and_then(|j| serde_json::from_str(&j).ok()).unwrap_or_default();
        let at = unix_ms();
        events.extend(dislikes.into_iter().filter(|k| !known.contains(k)).map(|(title, artist)| Reaction {
            at,
            signal: Some(Signal::Dislike),
            title,
            artist,
            ..Default::default()
        }));
        let mut rows: Vec<(String, String)> = events.iter().map(reaction_row).collect();
        rows.extend([OLD_REACTIONS, OLD_DISLIKES].map(|k| (k.to_owned(), String::new())));
        if let Err(e) = self.db.set_settings(&rows) {
            log::warn!("прежние реакции не перенесены: {e}");
        }
    }

    pub(super) fn react(&mut self, signal: Option<Signal>, title: &str, artist: &str) {
        self.react_with(Reaction { at: unix_ms(), signal, title: title.to_owned(), artist: artist.to_owned(), ..Default::default() });
    }

    pub(super) fn react_with(&mut self, event: Reaction) {
        let (key, line) = reaction_row(&event);
        self.save_setting(&key, &line);
        self.reactions.add(event);
    }

    /// Слушатель простил отвергнутое.
    pub(super) fn reactions_forget_dislikes(&mut self) {
        self.reactions.events.retain(|e| e.signal != Some(Signal::Dislike));
        self.save_setting(FORGIVEN, &unix_ms().to_string());
    }

    /// Историю очистили: память о реакциях — её часть. «Не нравится» остаётся.
    pub(super) fn reactions_forget(&mut self) {
        self.reactions.events.retain(|e| e.signal == Some(Signal::Dislike));
        self.save_setting(FORGOTTEN, &unix_ms().to_string());
    }
}

fn reaction_row(r: &Reaction) -> (String, String) {
    (format!("{REACTION}{}", crate::account::random_id()), reaction_line(r))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_keeps_habits_and_lets_songs_rest() {
        let now = 1_000 * DAY_MS;
        let mut m = Reactions::default();
        let event = |at, signal, title: &str, artist: &str| Reaction { at, signal, title: title.into(), artist: artist.into(), ..Default::default() };
        let mut add = |signal, title: &str, artist: &str, days: i64| m.add(event(now - days * DAY_MS, Some(signal), title, artist));
        for i in 0..3 {
            add(Signal::Finish, &format!("Хорошая {i}"), "Друг", 5);
        }
        add(Signal::Skip, "Раз", "Чужой", 40);
        add(Signal::Skip, "Раз (Live)", "Чужой feat. Гость", 10);
        add(Signal::Skip, "Давно", "Далёкий", 100);
        add(Signal::Skip, "Недавно", "Новый", 30);
        let habits = m.habits(now);
        assert!(habits["друг"] > 0.3 && habits["чужой"] < -0.2 && habits["далёкий"] > habits["чужой"]);
        let resting = m.resting(now);
        let rests = |title: &str, artist: &str, known| resting(&song_forms(title, artist), known);
        assert!(rests("Раз", "Чужой", true), "пропустили дважды");
        assert!(rests("Недавно", "Новый", false) && !rests("Недавно", "Новый", true));
        assert!(rests("Хорошая 1", "Друг", false) && !rests("Хорошая 1", "Друг", true));
        assert!(!rests("Давно", "Далёкий", false));
        assert_eq!(m.unwanted(now).into_iter().filter(|k| k.0 == "раз").count(), 1);
        assert!(!m.unwanted(now).contains(&song_key("Недавно", "Новый")));

        m.add(event(1, Some(Signal::Dislike), "Плохая", "Чужой"));
        for i in 0..LIMIT + 5 {
            m.add(event(i as i64, Some(Signal::Finish), "x", "y"));
        }
        assert_eq!(m.events.len(), LIMIT);
        assert_eq!(m.disliked(), HashSet::from([song_key("Плохая", "Чужой")]), "отвергнутое не вытесняется");
    }

    /// Реакции двух устройств складываются в любом порядке, а «простить» и «забыть» действуют на обоих.
    #[test]
    fn forgiven_and_forgotten_reactions_do_not_count() {
        let event = |at, signal| Reaction { at, signal: Some(signal), title: format!("Т{at}"), artist: "И".into(), ..Default::default() };
        let all = || vec![event(30, Signal::Dislike), event(5, Signal::Skip), event(10, Signal::Dislike), event(40, Signal::Like)];
        let at = |r: Reactions| r.events.iter().map(|e| e.at).collect::<Vec<_>>();
        assert_eq!(at(Reactions::new(all(), 0, 0)), [5, 10, 30, 40]);
        assert_eq!(at(Reactions::new(all(), 10, 0)), [5, 30, 40]);
        assert_eq!(at(Reactions::new(all(), 0, 40)), [10, 30]);
    }
}
