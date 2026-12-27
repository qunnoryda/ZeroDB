//! Профиль «Моей волны»: что реакции аккаунта говорят о слушателе сейчас. Чистая функция от общего журнала реакций
//! (`reactions.rs`, ADR 0005) и момента, поэтому на любом устройстве он один и тот же. Правила и числа — те же, что в
//! `WaveProfile.kt` приложения для телефона; их держит вместе общий пример `tests/fixtures/wave_parity.json`.
//!
//! Два горизонта: долгий вкус (привычки, вдвое слабее за 30 дней) и нынешнее прослушивание, которое гаснет за часы.

use std::collections::{HashMap, HashSet};

use core_model::DAY_MS;

use super::pick::Signal;
use crate::service::mixes::pick::{main_artist, song_key};
use crate::service::radio::TrackKey;
use crate::service::reactions::{Reaction, habits, pull, quick};

/// Столько «Не нравится» держит исполнителя в отвергнутых; по нему же считается, как быстро гаснет прослушивание.
pub const SESSION_MS: i64 = 6 * 3_600_000;
/// Реакция этой давности весит вдвое меньше свежей.
const SITTING_HALF_MS: i64 = SESSION_MS / 4;
/// Старше этого реакция на нынешнее настроение уже не влияет.
const SITTING_REACH_MS: i64 = 4 * SESSION_MS;

/// Шаг исполнителя за реакцию силы 1; «Не нравится» — отдельно и сразу в отвергнутые.
const ARTIST_STEP: f32 = 0.6;
const REJECT_STEP: f32 = 1.0;
/// Шаг доверия к песне-ориентиру.
const TRUST_STEP: f32 = 0.3;
/// Столько скорых пропусков подряд — направление неверное: ориентиры теряют доверие.
const RUN: usize = 3;
const RUN_PENALTY: f32 = 0.4;
/// Доли знакомого и разведки вначале и их границы.
const KNOWN_SHARE: f32 = 1.0 / 3.0;
const KNOWN_RANGE: (f32, f32) = (0.15, 0.6);
const EXPLORE_SHARE: f32 = 0.3;
const EXPLORE_RANGE: (f32, f32) = (0.15, 0.45);
const EXPLORE_STEP: f32 = 0.04;
/// Насколько энергия тянется к принятому треку и отступает от пропущенного.
const TOWARDS: f32 = 0.4;
const AWAY: f32 = 0.3;
/// Час суток: насколько близкий, сколько нужно треков и как сильна цель по сравнению с нынешним прослушиванием.
const SAME_HOUR_MS: i64 = 3 * 3_600_000;
const HOUR_SAMPLES: usize = 3;
const HOUR_STRENGTH: f32 = 0.5;
const HOUR_HALF_LIFE_DAYS: f64 = 30.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    /// Поправка к весу исполнителя.
    pub artists: HashMap<String, f32>,
    /// Отвергнутые «Не нравится» в этом прослушивании.
    pub rejected: HashSet<String>,
    /// Насколько хороши советы каждой песни-ориентира; вначале 1.
    pub trust: HashMap<TrackKey, f32>,
    /// К какой энергии идёт слушатель; `None` — ещё не показал.
    pub energy: Option<f32>,
    /// Насколько уверенно: 1 — только что показал.
    pub strength: f32,
    /// Доля знакомых треков, когда слушатель её не выбрал.
    pub known_share: f32,
    /// Доля треков на разведку.
    pub explore_share: f32,
    /// Скорых пропусков подряд.
    pub run: usize,
    run_at: i64,
    run_sources: Vec<TrackKey>,
    /// Энергия нынешнего прослушивания, её момент и свежесть.
    sitting: Option<(f32, i64, f32)>,
    /// Что обычно слушают в этот час.
    hour: Option<f32>,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            artists: HashMap::new(),
            rejected: HashSet::new(),
            trust: HashMap::new(),
            energy: None,
            strength: 0.0,
            known_share: KNOWN_SHARE,
            explore_share: EXPLORE_SHARE,
            run: 0,
            run_at: 0,
            run_sources: Vec::new(),
            sitting: None,
            hour: None,
        }
    }
}

/// Обычная энергия того, что в этот час дослушивали и отмечали. Разность по модулю суток не зависит от пояса.
fn hour_energy<'a>(events: impl Iterator<Item = &'a Reaction>, now: i64) -> Option<f32> {
    let (mut sum, mut weights, mut count) = (0.0f32, 0.0f32, 0);
    for r in events {
        let ago = now - r.at;
        let apart = ago.rem_euclid(DAY_MS);
        let welcome = r.signal.map(|s| pull(r, s)).filter(|p| *p > 0.0);
        let (Some(p), Some(energy)) = (welcome, r.energy()) else { continue };
        if ago < SESSION_MS || apart.min(DAY_MS - apart) > SAME_HOUR_MS {
            continue;
        }
        let w = p * 0.5f64.powf(ago as f64 / DAY_MS as f64 / HOUR_HALF_LIFE_DAYS) as f32;
        (sum, weights, count) = (sum + energy * w, weights + w, count + 1);
    }
    (count >= HOUR_SAMPLES && weights > 0.0).then(|| sum / weights)
}

impl Profile {
    /// `events` — весь журнал аккаунта по порядку.
    pub fn new<'a>(events: impl IntoIterator<Item = &'a Reaction> + Clone, now: i64) -> Self {
        let mut p = Self { artists: habits(events.clone(), now), ..Self::default() };
        p.hour = hour_energy(events.clone().into_iter(), now);
        for r in events {
            let age = (now - r.at).max(0);
            if age < SITTING_REACH_MS {
                p.apply(r, 0.5f64.powf(age as f64 / SITTING_HALF_MS as f64) as f32);
            }
        }
        p.blend();
        p
    }

    /// Слушатель только что принял трек.
    pub fn learn(&mut self, r: &Reaction) {
        self.apply(r, 1.0);
        if r.signal == Some(Signal::Dislike) {
            self.rejected.insert(song_key("", main_artist(&r.artist)).1);
        }
        self.blend();
    }

    /// Только что набралась очередная серия скорых пропусков.
    pub fn turned(&self) -> bool {
        self.run > 0 && self.run.is_multiple_of(RUN)
    }

    /// `weight` — свежесть реакции.
    fn apply(&mut self, r: &Reaction, weight: f32) {
        let Some(signal) = r.signal else { return };
        let pull = pull(r, signal);
        let artist = song_key("", main_artist(&r.artist)).1;
        if !super::pick::artist_unknown(&artist) {
            let delta = self.artists.entry(artist).or_default();
            if signal == Signal::Dislike {
                *delta = delta.min(0.0) - REJECT_STEP * weight;
            } else {
                *delta += ARTIST_STEP * pull * weight;
            }
            *delta = delta.clamp(-2.0, 2.0);
        }
        for source in &r.sources {
            self.teach(source, TRUST_STEP * pull * weight);
        }
        self.count_run(r, weight);
        let welcome = pull > 0.0;
        if let Some(known) = r.known {
            // Непринятое новое уступает место знакомому, и наоборот.
            let step = match (welcome, known) {
                (true, true) => 0.03,
                (true, false) => -0.05,
                (false, true) => -0.09,
                (false, false) => 0.09,
            };
            self.known_share = (self.known_share + step * pull.abs() * weight).clamp(KNOWN_RANGE.0, KNOWN_RANGE.1);
            // Разведка — незнакомое, которое советовала не больше чем одна песня.
            if !known && r.sources.len() <= 1 {
                let share = self.explore_share + EXPLORE_STEP * pull * weight;
                self.explore_share = share.clamp(EXPLORE_RANGE.0, EXPLORE_RANGE.1);
            }
        }
        let Some(at) = r.energy() else { return };
        let old = self.sitting.filter(|s| r.at - s.1 <= SESSION_MS).map(|s| s.0);
        let energy = if welcome {
            old.map_or(at, |old| old + (at - old) * TOWARDS * pull * weight)
        } else {
            let base = old.unwrap_or(0.5);
            (base + (at - base) * AWAY * pull * weight).clamp(0.0, 1.0)
        };
        self.sitting = Some((energy, r.at, weight));
    }

    fn teach(&mut self, source: &TrackKey, step: f32) {
        let trust = self.trust.entry(source.clone()).or_insert(1.0);
        *trust = (*trust + step).clamp(0.2, 2.0);
    }

    fn count_run(&mut self, r: &Reaction, weight: f32) {
        if !quick(r) || r.at - self.run_at > SITTING_HALF_MS {
            self.run = 0;
            self.run_sources.clear();
        }
        if !quick(r) {
            return;
        }
        (self.run, self.run_at) = (self.run + 1, r.at);
        for source in &r.sources {
            if !self.run_sources.contains(source) {
                self.run_sources.push(source.clone());
            }
        }
        if self.turned() {
            for source in std::mem::take(&mut self.run_sources) {
                self.teach(&source, -RUN_PENALTY * weight);
            }
        }
    }

    /// Нынешнее прослушивание, а по мере того как оно гаснет — привычка этого часа.
    fn blend(&mut self) {
        let (now, fresh) = self.sitting.map_or((0.0, 0.0), |s| (s.0, s.2));
        let (usual, habit) = self.hour.map_or((0.0, 0.0), |h| (h, (1.0 - fresh) * HOUR_STRENGTH));
        self.strength = fresh + habit;
        self.energy = (self.strength > 0.0).then(|| (now * fresh + usual * habit) / self.strength);
    }
}
