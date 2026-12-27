//! Ориентиры сеанса — песни, вокруг которых ищем похожее. Общее для радио и «Моей волны»: насколько хороши
//! советы каждого, какие новинки понравились и вокруг чего уже искали. Числа — из `WavePicker.kt`.

use std::collections::{HashMap, HashSet};

use super::radio::{Source, TrackKey};
use super::song_radio::Landmark;
use super::wave::Signal;

/// Понравившихся новинок за раз.
pub const FINDS: usize = 2;

/// Чему реакция на трек учит о его советчике.
pub fn lesson(signal: Signal) -> f32 {
    match signal {
        Signal::Like => 0.4,
        Signal::Finish => 0.15,
        Signal::Skip => -0.25,
        Signal::Dislike => -0.5,
    }
}

#[derive(Default)]
pub struct Guides {
    /// Насколько хороши советы каждого ориентира; вначале 1.
    trust: HashMap<Source, f32>,
    /// Новинки, которые приняли хорошо; `true` — лайк.
    finds: Vec<(Landmark, bool)>,
    asked: HashSet<TrackKey>,
}

impl Guides {
    /// Слушатель принял трек: `sources` — кто его посоветовал, `find` — сам трек, если это новинка.
    pub fn learn<'a>(&mut self, signal: Signal, sources: impl IntoIterator<Item = &'a Source>, find: Option<&Landmark>) {
        let lesson = lesson(signal);
        for source in sources {
            let trust = self.trust.entry(source.clone()).or_insert(1.0);
            *trust = (*trust + lesson).clamp(0.2, 2.0);
        }
        let liked = signal == Signal::Like;
        if let Some(song) = find.filter(|s| (liked || signal == Signal::Finish) && !self.asked(&s.key)) {
            self.finds.retain(|f| f.0.key != song.key);
            self.finds.push((song.clone(), liked));
        }
    }

    /// Доверие к советчикам известно из профиля аккаунта.
    pub fn set_trust(&mut self, trust: HashMap<Source, f32>) {
        self.trust = trust;
    }

    /// Слушатель показал то, вокруг чего стоит искать: один лайк или две дослушанные новинки.
    pub fn found_something(&self) -> bool {
        self.finds.iter().any(|f| f.1) || self.finds.len() >= FINDS
    }

    /// Забирает находки, сначала с лайком; вокруг каждой ищем один раз.
    pub fn take_finds(&mut self) -> Vec<Landmark> {
        let mut finds = std::mem::take(&mut self.finds);
        finds.sort_by_key(|f| !f.1);
        finds.into_iter().map(|f| f.0).take(FINDS).collect()
    }

    pub fn asked(&self, key: &TrackKey) -> bool {
        self.asked.contains(key)
    }

    pub fn mark_asked<'a>(&mut self, songs: impl IntoIterator<Item = &'a Landmark>) {
        self.asked.extend(songs.into_iter().map(|s| s.key.clone()));
    }

    /// Вокруг всего любимого уже искали: новый круг принесёт другие советы.
    pub fn forget_asked(&mut self) {
        self.asked.clear();
    }

    /// Насколько ориентиры сошлись на треке: около 0,45 за одного уверенного, около 0,9 за двоих.
    pub fn agreement(&self, sources: &[(Source, f32)]) -> f32 {
        let sum: f32 = sources.iter().map(|(s, near)| self.trust.get(s).copied().unwrap_or(1.0) * near).sum();
        (0.45 * sum).min(1.3)
    }
}
