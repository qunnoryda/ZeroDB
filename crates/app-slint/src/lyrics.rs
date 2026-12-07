//! Текст песни: режим показа и текущая строка по позиции. Чистые функции, без UI.

use core_model::LyricsData;

/// Что показывать в блоке текста на экране «Сейчас играет». Код совпадает с `AppWindow.lyrics-state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LyricsMode {
    /// Текста для текущего трека ещё нет (ждём событие ядра): блок пустой.
    Hidden,
    Synced,
    Plain,
    Instrumental,
    NotFound,
    /// Запрос текста в интернет идёт (ядро ещё не ответило по этой записи). Серым, без подписи.
    Loading,
}

impl LyricsMode {
    pub fn code(self) -> i32 {
        match self {
            Self::Hidden => 0,
            Self::Synced => 1,
            Self::Plain => 2,
            Self::Instrumental => 3,
            Self::NotFound => 4,
            Self::Loading => 5,
        }
    }
}

/// Режим по данным ядра: `None` — текста нет. Синхронизированный текст важнее обычного.
pub fn lyrics_mode(data: Option<&LyricsData>) -> LyricsMode {
    match data {
        None => LyricsMode::NotFound,
        Some(d) if d.instrumental => LyricsMode::Instrumental,
        Some(d) if !d.synced.is_empty() => LyricsMode::Synced,
        Some(d) if d.plain.as_deref().is_some_and(|p| !p.trim().is_empty()) => LyricsMode::Plain,
        Some(_) => LyricsMode::NotFound,
    }
}

/// Индекс строки, которая звучит в позицию `position_ms`: последняя строка с `time_ms <= position_ms`.
/// `times` отсортирован по возрастанию. До первой строки результат `None`.
pub fn current_line_index(times: &[u64], position_ms: u64) -> Option<usize> {
    times.partition_point(|&t| t <= position_ms).checked_sub(1)
}

/// Подпись источника под текстом. Пустой источник — без подписи.
pub fn caption(source: &str) -> String {
    if source.trim().is_empty() { String::new() } else { format!("Текст: {source}") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_model::LyricLine;

    fn synced(times: &[u64]) -> LyricsData {
        LyricsData {
            synced: times.iter().map(|&t| LyricLine { time_ms: t, text: format!("л{t}") }).collect(),
            source: "LRCLIB".into(),
            ..Default::default()
        }
    }

    #[test]
    fn current_line_follows_position() {
        let times = [1000, 2000, 2000, 5000];
        assert_eq!(current_line_index(&[], 10), None);
        assert_eq!(current_line_index(&times, 0), None);
        assert_eq!(current_line_index(&times, 999), None);
        assert_eq!(current_line_index(&times, 1000), Some(0));
        assert_eq!(current_line_index(&times, 1999), Some(0));
        // при одинаковых временах берём последнюю из них
        assert_eq!(current_line_index(&times, 2000), Some(2));
        assert_eq!(current_line_index(&times, 4999), Some(2));
        assert_eq!(current_line_index(&times, 5000), Some(3));
        assert_eq!(current_line_index(&times, 999_999), Some(3));
    }

    #[test]
    fn mode_by_content() {
        assert_eq!(lyrics_mode(None), LyricsMode::NotFound);
        let instrumental = LyricsData { instrumental: true, source: "x".into(), ..Default::default() };
        assert_eq!(lyrics_mode(Some(&instrumental)), LyricsMode::Instrumental);
        assert_eq!(lyrics_mode(Some(&synced(&[0, 100]))), LyricsMode::Synced);
        let plain = LyricsData { plain: Some("строка\nвторая".into()), ..Default::default() };
        assert_eq!(lyrics_mode(Some(&plain)), LyricsMode::Plain);
        let blank = LyricsData { plain: Some("  \n ".into()), ..Default::default() };
        assert_eq!(lyrics_mode(Some(&blank)), LyricsMode::NotFound);
        let both = LyricsData { plain: Some("текст".into()), ..synced(&[0]) };
        assert_eq!(lyrics_mode(Some(&both)), LyricsMode::Synced);
    }

    #[test]
    fn caption_and_codes() {
        assert_eq!(caption(""), "");
        assert_eq!(caption("  "), "");
        assert_eq!(caption("LRCLIB"), "Текст: LRCLIB");
        assert_eq!(LyricsMode::Hidden.code(), 0);
        assert_eq!(LyricsMode::NotFound.code(), 4);
        assert_eq!(LyricsMode::Loading.code(), 5);
    }
}
