//! Подбор радио: чистые функции без базы и сети. Выше стоит то, что советуют несколько ориентиров; ориентир,
//! чьи советы пропускают, теряет доверие, а понравившаяся новинка сама становится ориентиром. Числа — из
//! `WavePicker.kt`; случайность — только из переданного зерна.

use std::collections::HashMap;

use super::{Rng, Source, TrackKey};
use crate::online::NetTrack;
use crate::service::guides::{FINDS, Guides};
use crate::service::song_radio::Landmark;
use crate::service::wave::Signal;
use core_model::RecordingId;

/// Один исполнитель не звучит снова раньше, чем через столько треков.
const ARTIST_GAP: usize = 3;
const NOISE: f32 = 0.15;
/// С этой поправки исполнителя больше не ставим, а с этой — не ищем вокруг него.
const REJECTED: f32 = -1.0;
const UNWELCOME: f32 = -0.2;

/// Что ставить в очередь.
#[derive(Clone, Debug)]
pub enum Pick {
    /// Запись уже в базе: локальный файл, сохранённая запись или затравка.
    Record(RecordingId),
    /// Трек каталога: временная запись создаётся при постановке в очередь.
    Remote(NetTrack),
}

/// Кандидат радио.
#[derive(Clone, Debug)]
pub struct Cand {
    /// Сама песня: название, исполнитель, длина, видео.
    pub song: Landmark,
    /// Все её написания.
    pub forms: Vec<TrackKey>,
    pub pick: Pick,
    /// Есть в истории, избранном или фонотеке.
    pub known: bool,
    /// Кто посоветовал и насколько близко, от 0 до 1.
    pub sources: Vec<(Source, f32)>,
}

impl Cand {
    pub fn is(&self, forms: &[TrackKey]) -> bool {
        self.forms.iter().any(|f| forms.contains(f))
    }
}

/// Подбор одного сеанса: помнит, как слушатель принимал треки.
pub struct Picker {
    rng: Rng,
    /// Поправка к исполнителю: начальная — из памяти о прошлых сеансах.
    deltas: HashMap<String, f32>,
    guides: Guides,
}

impl Picker {
    pub fn new(rng: Rng, habits: HashMap<String, f32>) -> Self {
        Self { rng, deltas: habits, guides: Guides::default() }
    }

    fn delta(&self, artist: &str) -> f32 {
        self.deltas.get(artist).copied().unwrap_or(0.0)
    }

    /// Затравка — первый ориентир.
    pub fn start_from(&mut self, seed: &Landmark) {
        self.guides.mark_asked([seed]);
    }

    pub fn signal(&mut self, signal: Signal, cand: &Cand) {
        let step = match signal {
            Signal::Like => 0.6,
            Signal::Finish => 0.25,
            Signal::Skip => -0.4,
            Signal::Dislike => -1.0,
        };
        let delta = self.deltas.entry(cand.song.key.1.clone()).or_default();
        *delta = (*delta + step).clamp(-2.0, 2.0);
        self.guides.learn(signal, cand.sources.iter().map(|s| &s.0), (!cand.known).then_some(&cand.song));
    }

    pub fn found_something(&self) -> bool {
        self.guides.found_something()
    }

    /// Следующие ориентиры: понравившиеся новинки, а без них — лучшее из того, что уже поставили (`queued`).
    pub fn landmarks(&mut self, queued: &[&Cand]) -> Vec<Landmark> {
        let mut out = self.guides.take_finds();
        if out.is_empty() {
            let fits = |c: &&&Cand| !self.guides.asked(&c.song.key) && self.delta(&c.song.key.1) > UNWELCOME;
            let mut rest: Vec<&&Cand> = queued.iter().filter(fits).collect();
            rest.sort_by(|a, b| self.agreement(b).total_cmp(&self.agreement(a)));
            out.extend(rest.into_iter().take(FINDS).map(|c| c.song.clone()));
        }
        self.guides.mark_asked(&out);
        out
    }

    pub fn agreement(&self, cand: &Cand) -> f32 {
        self.guides.agreement(&cand.sources)
    }

    /// Забирает из `pool` до `count` следующих треков. `before` — исполнители уже поставленных по порядку.
    pub fn take(&mut self, pool: &mut Vec<Cand>, before: &[String], count: usize) -> Vec<Cand> {
        let mut last: Vec<String> = before.to_vec();
        let mut scores: Vec<f32> = pool
            .iter()
            .map(|c| {
                let turns = before.iter().filter(|a| **a == c.song.key.1).count().min(5) as f32;
                1.6 * self.agreement(c) + self.delta(&c.song.key.1) / 2.0 + self.rng.unit() * NOISE - 0.1 * turns
            })
            .collect();
        let mut out = Vec::new();
        while out.len() < count {
            let near = &last[last.len().saturating_sub(ARTIST_GAP)..];
            let best = |apart: bool| {
                (0..pool.len())
                    .filter(|&i| self.delta(&pool[i].song.key.1) > REJECTED)
                    .filter(|&i| !apart || !near.contains(&pool[i].song.key.1))
                    .max_by(|&a, &b| scores[a].total_cmp(&scores[b]))
            };
            let Some(i) = best(true).or_else(|| best(false)) else { break };
            scores.swap_remove(i);
            let cand = pool.swap_remove(i);
            last.push(cand.song.key.1.clone());
            out.push(cand);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::advice::song_forms;

    fn cand(title: &str, artist: &str, sources: &[(&str, f32)]) -> Cand {
        let forms = song_forms(title, artist);
        Cand {
            song: Landmark { key: forms[0].clone(), title: title.into(), artist: artist.into(), duration_ms: None, video: None },
            forms,
            pick: Pick::Record(RecordingId(1)),
            known: false,
            sources: sources.iter().map(|(s, near)| (source(s), *near)).collect(),
        }
    }

    fn source(s: &str) -> Source {
        Source::Song((s.into(), "x".into()))
    }

    fn picker() -> Picker {
        Picker::new(Rng::new(5), HashMap::new())
    }

    fn titles(list: &[Cand]) -> Vec<&str> {
        list.iter().map(|c| c.song.title.as_str()).collect()
    }

    #[test]
    fn what_several_landmarks_advise_comes_first() {
        let mut pool: Vec<Cand> = (0..20).map(|i| cand(&format!("Одна {i}"), &format!("А{i}"), &[("a", 1.0)])).collect();
        pool.extend((0..4).map(|i| cand(&format!("Общая {i}"), &format!("Б{i}"), &[("a", 0.8), ("b", 0.8), ("c", 0.8)])));
        let out = picker().take(&mut pool, &[], 4);
        assert!(out.iter().all(|c| c.song.title.starts_with("Общая")), "{:?}", titles(&out));
        assert_eq!(pool.len(), 20);
    }

    #[test]
    fn artists_do_not_follow_each_other() {
        let mut pool: Vec<Cand> =
            (0..20).map(|i| cand(&format!("П{i}"), &format!("А{}", i % 5), &[("a", 1.0 - i as f32 / 40.0)])).collect();
        let out = picker().take(&mut pool, &["а0".into()], 10);
        let names: Vec<&str> = std::iter::once("а0").chain(out.iter().map(|c| c.song.key.1.as_str())).collect();
        assert!(names.windows(4).all(|w| w[3] != w[0] && w[3] != w[1] && w[3] != w[2]), "{names:?}");
        // Когда других нет, исполнитель повторяется.
        let mut one: Vec<Cand> = (0..3).map(|i| cand(&format!("П{i}"), "А", &[])).collect();
        assert_eq!(picker().take(&mut one, &[], 5).len(), 3);
    }

    #[test]
    fn a_landmark_with_bad_advice_loses_trust() {
        let mut p = picker();
        for i in 0..3 {
            p.signal(Signal::Skip, &cand(&format!("Мимо {i}"), &format!("М{i}"), &[("a", 1.0)]));
        }
        assert!(p.agreement(&cand("x", "X", &[("a", 1.0)])) < 0.5 * p.agreement(&cand("y", "Y", &[("b", 1.0)])));
        let mut pool = vec![cand("От плохого", "В", &[("a", 1.0)]), cand("От хорошего", "Г", &[("b", 0.6)])];
        assert_eq!(titles(&p.take(&mut pool, &[], 1)), ["От хорошего"]);
    }

    #[test]
    fn welcome_finds_become_landmarks() {
        let mut p = picker();
        let keys = |l: Vec<Landmark>| l.into_iter().map(|l| l.title).collect::<Vec<_>>();
        p.signal(Signal::Finish, &cand("Первая", "А", &[]));
        assert!(!p.found_something(), "одной дослушанной мало");
        p.signal(Signal::Finish, &Cand { known: true, ..cand("Знакомая", "Б", &[]) });
        assert!(!p.found_something(), "знакомая — не новинка");
        p.signal(Signal::Like, &cand("Лайк", "В", &[]));
        assert!(p.found_something());
        assert_eq!(keys(p.landmarks(&[])), ["Лайк", "Первая"]);
        assert!(!p.found_something(), "вокруг каждой ищем один раз");
        p.signal(Signal::Like, &cand("Лайк", "В", &[]));
        assert!(!p.found_something());

        // Реакций нет: ориентир — лучшее из поставленного, но не пропущенное.
        let (good, bad) = (cand("Близкая", "Г", &[("a", 1.0)]), cand("Пропуск", "Д", &[("a", 1.0), ("b", 1.0)]));
        p.signal(Signal::Skip, &bad);
        assert_eq!(keys(p.landmarks(&[&good, &bad])), ["Близкая"]);
        assert!(p.landmarks(&[&good, &bad]).is_empty());
    }

    #[test]
    fn a_rejected_artist_is_left_out() {
        let mut p = picker();
        p.signal(Signal::Dislike, &cand("Плохая", "А", &[]));
        let mut pool = vec![cand("Ещё", "А", &[("a", 1.0)]), cand("Другая", "Б", &[])];
        assert_eq!(titles(&p.take(&mut pool, &[], 5)), ["Другая"]);
    }
}
