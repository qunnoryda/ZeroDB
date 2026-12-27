//! Замена для загрузки: источник (например, SoundCloud) разрешает только слушать, поэтому ту же
//! запись ищем по метаданным в других источниках, где скачивание разрешено.
//!
//! Здесь — чистый выбор лучшего совпадения и запрос к источникам (вызывается в рабочем потоке).

use std::time::Duration;

use core_model::ProviderId;
use sources::RemoteTrack;

use crate::remote_search::search_with_timeout;
use crate::sources_cfg::ActiveSource;

/// Срок ответа одного источника при поиске замены.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(20);
/// Наибольшая разница длительностей, при которой треки считаются одной записью.
const DURATION_SLACK_MS: u64 = 7_000;

/// Пометки других версий трека: без такой же пометки в исходном названии это уже не та запись.
const VERSION_MARKS: &[&str] = &[
    "slowed", "sped up", "speed up", "reverb", "nightcore", "remix", "cover", "live", "acoustic", "instrumental",
    "karaoke", "8d", "bass boosted", "mashup", "edit", "lofi", "lo fi", "замедл", "ускор", "ремикс", "кавер",
];

/// Найденная замена: трек, его источник и название источника.
#[derive(Debug, Clone)]
pub struct Substitute {
    pub track: RemoteTrack,
    pub provider_id: ProviderId,
    pub provider_name: String,
}

/// Название/исполнитель для сравнения: нижний регистр, без скобок, «feat.», пунктуации и лишних пробелов.
fn simplify(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0i32;
    for ch in s.to_lowercase().chars() {
        match ch {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = (depth - 1).max(0),
            _ if depth > 0 => {}
            c if c.is_alphanumeric() => out.push(c),
            _ => out.push(' '),
        }
    }
    let words: Vec<&str> = out.split_whitespace().collect();
    let cut = words.iter().position(|w| matches!(*w, "feat" | "ft" | "featuring" | "prod")).unwrap_or(words.len());
    words[..cut].join(" ")
}

/// Пометки версий в названии (и в скобках тоже). Сравниваем по словам: «live» не находится в «alive»;
/// длинные пометки — по началу слова («remixed», «замедленная»).
fn version_marks(s: &str) -> Vec<&'static str> {
    let words: String = s.to_lowercase().chars().map(|c| if c.is_alphanumeric() { c } else { ' ' }).collect();
    let words: Vec<&str> = words.split_whitespace().collect();
    let padded = format!(" {} ", words.join(" "));
    VERSION_MARKS
        .iter()
        .copied()
        .filter(|m| {
            if m.contains(' ') {
                padded.contains(&format!(" {m} "))
            } else if m.chars().count() >= 5 {
                words.iter().any(|w| w.starts_with(m))
            } else {
                words.iter().any(|w| w == m)
            }
        })
        .collect()
}

/// Есть ли `needle` в `hay` целыми словами: «ed» не находится в «need you».
fn contains_words(hay: &str, needle: &str) -> bool {
    format!(" {hay} ").contains(&format!(" {needle} "))
}

/// Совпадение исполнителя: одно имя содержит другое или у них есть общее слово (от 3 букв).
fn artist_score(want: &str, got: &str, got_title: &str) -> Option<u32> {
    let (w, g) = (simplify(want), simplify(got));
    if w.is_empty() {
        return Some(0);
    }
    if w == g {
        return Some(3);
    }
    if !g.is_empty() && (contains_words(&g, &w) || contains_words(&w, &g)) {
        return Some(2);
    }
    let shared = w.split(' ').filter(|x| x.chars().count() >= 3).any(|x| g.split(' ').any(|y| y == x));
    if shared {
        return Some(1);
    }
    // Загрузки на YouTube: исполнитель бывает только в названии («Artist - Title»).
    if contains_words(&simplify(got_title), &w) {
        return Some(1);
    }
    None
}

/// Оценка кандидата; `None` — не та запись или скачивать нельзя.
pub fn match_score(want_title: &str, want_artist: &str, want_ms: Option<u64>, t: &RemoteTrack) -> Option<u32> {
    if !t.actions.download {
        return None;
    }
    // Другие версии («slowed», «remix», …) подходят, только если такая же пометка есть у исходного трека.
    let want_marks = version_marks(want_title);
    let got_marks = version_marks(&t.title);
    if got_marks.iter().any(|m| !want_marks.contains(m)) {
        return None;
    }
    // И наоборот: вместо «slowed» не берём обычную версию. «Edit» («Radio Edit») источники часто опускают.
    if want_marks.iter().any(|m| *m != "edit" && !got_marks.contains(m)) {
        return None;
    }
    let (w, g) = (simplify(want_title), simplify(&t.title));
    if w.is_empty() || g.is_empty() {
        return None;
    }
    let title = if w == g {
        4
    } else if (g.contains(&w) && w.chars().count() >= 3) || (w.contains(&g) && g.chars().count() >= 3) {
        2
    } else {
        return None;
    };
    let artist = artist_score(want_artist, &t.artist, &t.title)?;
    let duration = match (want_ms, t.duration_ms) {
        (Some(a), Some(b)) => {
            let diff = a.abs_diff(b);
            if diff > DURATION_SLACK_MS {
                return None;
            }
            if diff <= 2_000 { 3 } else { 1 }
        }
        _ => 0,
    };
    Some(title + artist + duration)
}

/// Индекс лучшего совпадения в выдаче.
pub fn best_match(want_title: &str, want_artist: &str, want_ms: Option<u64>, found: &[RemoteTrack]) -> Option<usize> {
    found
        .iter()
        .enumerate()
        .filter_map(|(i, t)| match_score(want_title, want_artist, want_ms, t).map(|s| (s, i)))
        // при равной оценке — раньше в выдаче (источник сам ставит лучшие выше)
        .max_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)))
        .map(|(_, i)| i)
}

/// Ищет запись во всех переданных источниках по очереди и возвращает лучшее совпадение.
/// Вызывать в рабочем потоке: каждый источник отвечает до `SEARCH_TIMEOUT`.
pub fn find_substitute(sources: &[ActiveSource], title: &str, artist: &str, duration_ms: Option<u64>) -> Option<Substitute> {
    let query = if artist.trim().is_empty() { title.to_owned() } else { format!("{artist} {title}") };
    let mut best: Option<(u32, Substitute)> = None;
    for s in sources {
        let Ok(found) = search_with_timeout(s.source.clone(), &query, SEARCH_TIMEOUT, &s.name, Default::default()) else { continue };
        let Some(i) = best_match(title, artist, duration_ms, &found) else { continue };
        let score = match_score(title, artist, duration_ms, &found[i]).unwrap_or(0);
        if best.as_ref().is_none_or(|(b, _)| score > *b) {
            let sub = Substitute { track: found[i].clone(), provider_id: s.provider_id.clone(), provider_name: s.name.clone() };
            best = Some((score, sub));
        }
    }
    best.map(|(_, s)| s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sources::{Actions, License, ProviderKind};

    fn track(title: &str, artist: &str, ms: Option<u64>, download: bool) -> RemoteTrack {
        RemoteTrack {
            provider: ProviderKind::External,
            remote_id: title.into(),
            title: title.into(),
            artist: artist.into(),
            album: None,
            duration_ms: ms,
            isrc: None,
            cover_url: None,
            format: None,
            bitrate_kbps: None,
            license: License::default(),
            actions: Actions { stream: true, download, open_source_page: false },
            page_url: None,
        }
    }

    #[test]
    fn picks_same_track_and_skips_other_versions() {
        let found = [
            track("Night Drive (slowed)", "Example Artist", Some(101_000), true),
            track("Night Drive", "Example Artist", Some(94_000), true),
            track("Night Drive", "Example Artist", Some(94_000), false),
        ];
        assert_eq!(best_match("Night Drive", "Example Artist", Some(94_500), &found), Some(1));
        // у исходного «slowed» — подходит только «slowed»
        assert_eq!(best_match("Night Drive (slowed)", "Example Artist", Some(101_000), &found), Some(0));
    }

    #[test]
    fn marked_version_is_not_replaced_by_original() {
        let found = [track("Night Drive", "Example Artist", None, true)];
        assert_eq!(best_match("Night Drive (slowed)", "Example Artist", None, &found), None);
        assert_eq!(best_match("Night Drive (Radio Edit)", "Example Artist", None, &found), Some(0));
    }

    #[test]
    fn short_artist_matches_whole_words_only() {
        assert_eq!(best_match("Need You", "Ed", None, &[track("Need You", "Someone", None, true)]), None);
        assert_eq!(best_match("Song", "Jo", None, &[track("Song", "Elton John", None, true)]), None);
        assert_eq!(best_match("Song", "Jo", None, &[track("Song", "Jo & Band", None, true)]), Some(0));
    }

    #[test]
    fn version_marks_match_whole_words() {
        assert!(version_marks("Alive").is_empty());
        assert_eq!(version_marks("Song (Live)"), vec!["live"]);
        assert_eq!(version_marks("Song - Remixed"), vec!["remix"]);
    }

    #[test]
    fn rejects_far_duration_and_other_artist() {
        let found = [track("Song", "Someone Else", Some(180_000), true), track("Song", "Artist", Some(240_000), true)];
        assert_eq!(best_match("Song", "Artist", Some(180_000), &found), None);
    }

    #[test]
    fn youtube_title_carries_artist_and_feat_is_ignored() {
        let found = [track("Artist - Song (Official Video)", "Some Channel", Some(200_000), true)];
        assert_eq!(best_match("Song", "Artist", Some(201_000), &found), Some(0));
        let found = [track("Song feat. Other", "Artist", None, true)];
        assert_eq!(best_match("Song", "Artist", None, &found), Some(0));
    }
}
