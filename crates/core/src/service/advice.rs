//! Общие правила советов для миксов и радио: сколько весит совет, какие версии песен не предлагать и
//! как узнать песню под другим написанием. Чистые функции; числа — из приложения для телефона
//! (`TrackVersions.kt`, `MixPicker.kt`), там же описан замер.

use std::collections::{HashMap, HashSet};

use storage::normalize;

use super::mixes::pick::{main_artist, song_key};
use super::radio::TrackKey;

/// Вес популярного у похожих исполнителей рядом с радио песни: оно примерно вчетверо точнее.
pub const RELATED: f64 = 0.3;
/// Столько своих песен одного вида нужно, чтобы предлагать такие и дальше.
const OWN_VERSIONS: usize = 2;
/// Короче — заставка, длиннее — сборник.
const SONG_LENGTH_MS: std::ops::RangeInclusive<u64> = 60_000..=900_000;

/// Число от текста, одинаковое здесь и на телефоне: FNV-1a, перемешанный.
pub fn hash(text: &str) -> u64 {
    let mut h = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    h = (h ^ (h >> 33)).wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^ (h >> 33)
}

/// Вес совета по месту в радио песни (с нуля): 1 у ближайшего, половина у сорок второго.
pub fn closeness(place: usize) -> f64 {
    41.0 / (41 + place) as f64
}

/// Длина песни; неизвестная подходит.
pub fn song_length(ms: Option<u64>) -> bool {
    ms.is_none_or(|ms| ms == 0 || SONG_LENGTH_MS.contains(&ms))
}

/// Записи, которые вместо самой песни нужны не всем.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Version {
    Karaoke,
    Speed,
    Cover,
    Live,
    Remix,
    Instrumental,
    Medley,
}

/// Слова вида: в пометках к названию (в скобках и после « - ») и где угодно, даже в имени исполнителя.
const VERSIONS: &[(Version, &[&str], &[&str])] = &[
    (
        Version::Karaoke,
        &["минусовка"],
        &["karaoke", "караоке", "カラオケ", "歌っちゃ王", "原曲歌手", "originally performed", "in the style of", "made famous", "tribute to", "backing track"],
    ),
    (
        Version::Speed,
        &["speed up", "slowed", "reverb", "nightcore", "daycore", "8d", "ускоренная", "замедленная"],
        &["sped up", "slowed", "nightcore"],
    ),
    (Version::Cover, &["cover", "covered", "歌ってみた", "кавер"], &[]),
    (Version::Live, &["live", "concert", "unplugged", "liveshow", "концерт", "концертная", "концертный"], &[]),
    (Version::Remix, &["remix", "bootleg", "flip", "mashup", "vip", "ремикс"], &[]),
    (Version::Instrumental, &["instrumental", "off vocal", "inst", "инструментал"], &[]),
    (Version::Medley, &["medley", "megamix", "full album", "mix", "compilation", "попурри", "сборник"], &[]),
];
/// «Mix» в этих пометках — обычная сводка песни, а не сборник.
const PLAIN_MIXES: &[&str] = &["extended mix", "original mix", "radio mix", "club mix", "album mix"];
/// Хвосты названия без скобок и тире, которые говорят только о версии.
const TAILS: &[&str] = &[
    " extended mix", " original mix", " radio mix", " club mix", " album mix", " radio edit", " super slowed",
    " ultra slowed", " slowed", " sped up", " nightcore", " instrumental",
];
/// Слова, по которым хвост после « - » — пометка, а не часть названия.
const NOTES: &[&str] = &[
    "remaster", "remastered", "version", "ver", "edit", "mono", "stereo", "deluxe", "bonus", "acoustic", "demo",
    "session", "ost", "soundtrack", "from", "feat", "ft", "single", "original", "extended", "radio", "explicit",
    "take", "mv", "official", "theme", "акустика", "версия",
];

/// Есть ли слово или фраза целиком. Граница — смена письменности: «live版» тоже «live».
fn has(text: &str, phrase: &str) -> bool {
    let joined = |c: Option<char>, near: Option<char>| {
        matches!((c, near), (Some(a), Some(b)) if a.is_alphanumeric() && b.is_alphanumeric() && a.is_ascii() == b.is_ascii())
    };
    // В японском пробелов между словами нет.
    let hieroglyphs = phrase.chars().any(|c| c > '\u{2E7F}');
    text.match_indices(phrase).any(|(i, m)| {
        hieroglyphs
            || !joined(text[..i].chars().next_back(), m.chars().next())
                && !joined(text[i + m.len()..].chars().next(), m.chars().next_back())
    })
}

/// Название без скобок и то, что в них было.
fn split_brackets(title: &str) -> (String, String) {
    let (mut bare, mut notes, mut inside) = (String::new(), String::new(), false);
    for c in title.chars() {
        match c {
            '(' | '[' | '（' | '【' => {
                inside = true;
                bare.push(' ');
                notes.push(' ');
            }
            ')' | ']' | '）' | '】' => inside = false,
            _ if inside => notes.push(c),
            _ => bare.push(c),
        }
    }
    (bare, notes)
}

/// Части названия между « - »; имя исполнителя впереди («Исполнитель - Песня» в названиях видео) отброшено.
fn parts<'a>(bare: &'a str, artist: &str) -> Vec<&'a str> {
    let mut parts: Vec<&str> = bare.split(" - ").map(str::trim).filter(|p| !p.is_empty()).collect();
    if parts.len() > 1 && [normalize(artist), normalize(main_artist(artist))].contains(&normalize(parts[0])) {
        parts.remove(0);
    }
    parts
}

/// Каких видов эта запись. «Live Forever» и «Cover Me» — обычные песни.
pub fn versions(title: &str, artist: &str) -> Vec<Version> {
    let all = format!("{title} {artist}").to_lowercase();
    let (bare, mut notes) = split_brackets(title);
    for tail in parts(&bare, artist).into_iter().skip(1) {
        notes.push(' ');
        notes.push_str(tail);
    }
    let mut notes = notes.to_lowercase();
    for plain in PLAIN_MIXES {
        notes = notes.replace(plain, " ");
    }
    let hit = |v: &&(Version, &[&str], &[&str])| v.1.iter().any(|w| has(&notes, w)) || v.2.iter().any(|w| has(&all, w));
    VERSIONS.iter().filter(hit).map(|v| v.0).collect()
}

/// Виды, которые слушатель включает сам: таких песен у него хотя бы две.
pub fn own_versions<'a>(songs: impl IntoIterator<Item = (&'a str, &'a str)>) -> HashSet<Version> {
    let mut count: HashMap<Version, usize> = HashMap::new();
    for v in songs.into_iter().flat_map(|(title, artist)| versions(title, artist)) {
        *count.entry(v).or_default() += 1;
    }
    count.into_iter().filter(|(_, n)| *n >= OWN_VERSIONS).map(|(v, _)| v).collect()
}

fn is_note(tail: &str) -> bool {
    let low = tail.to_lowercase();
    NOTES.iter().any(|w| has(&low, w)) || VERSIONS.iter().any(|v| v.1.iter().chain(v.2).any(|w| has(&low, w)))
}

fn foreign(s: &str) -> bool {
    s.chars().any(|c| c.is_alphabetic() && !matches!(c, '\0'..='\u{24F}' | '\u{1E00}'..='\u{1EFF}'))
}

/// Все написания песни. Первое — сама песня без пометок о версии, поэтому у замедленной копии и оригинала оно
/// общее. YouTube Music пишет японские и корейские названия как «оригинал - латиница»: каждая половина —
/// тоже имя этой песни.
pub fn song_forms(title: &str, artist: &str) -> Vec<TrackKey> {
    let (mut bare, _) = split_brackets(title);
    if bare.trim().is_empty() {
        bare = title.to_owned();
    }
    let low = bare.to_ascii_lowercase();
    if let Some(i) = [" feat. ", " ft. ", " feat "].iter().filter_map(|j| low.find(j)).min().filter(|i| *i > 0) {
        bare.truncate(i);
    }
    while let Some(n) = TAILS.iter().find(|t| bare.trim_end().to_ascii_lowercase().ends_with(**t)).map(|t| t.len()) {
        let end = bare.trim_end().len() - n;
        if bare[..end].trim().is_empty() {
            break;
        }
        bare.truncate(end);
    }
    let mut parts = parts(&bare, artist);
    while parts.len() > 1 && is_note(parts[parts.len() - 1]) {
        parts.pop();
    }
    let mut names: Vec<String> = Vec::new();
    if parts.len() == 2 && foreign(parts[0]) != foreign(parts[1]) {
        names.extend(parts.iter().map(|p| (*p).to_owned()));
    }
    names.push(parts.join(" - "));
    names.push(title.to_owned());
    let mut out: Vec<TrackKey> = Vec::new();
    for key in names.iter().map(|n| song_key(n, artist)) {
        if !key.0.is_empty() && !out.contains(&key) {
            out.push(key);
        }
    }
    if out.is_empty() {
        return out;
    }
    // Каталоги ставят первым то одного, то другого исполнителя: общая песня узнаётся по любому из них.
    let guests = artist.split([',', ';']).map(normalize).filter(|a| !a.is_empty() && *a != out[0].1);
    let title = out[0].0.clone();
    out.extend(guests.collect::<Vec<_>>().into_iter().map(|a| (title.clone(), a)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_found_in_notes_only() {
        for (title, want) in [
            ("Live Forever", None),
            ("Cover Me", None),
            ("Remix", None),
            ("Alive (Olive Edit)", None),
            ("Song (Live at Wembley)", Some(Version::Live)),
            ("Song - Live", Some(Version::Live)),
            ("Song [Cover]", Some(Version::Cover)),
            ("Песня (кавер)", Some(Version::Cover)),
            ("Song (Sped Up)", Some(Version::Speed)),
            ("Song super slowed", Some(Version::Speed)),
            ("Song (SUPER slowed + reverb)", Some(Version::Speed)),
            ("Song カラオケ", Some(Version::Karaoke)),
            ("Song (DJ X Remix)", Some(Version::Remix)),
            ("シカ色デイズ (Inst)", Some(Version::Instrumental)),
            ("Song (Off Vocal)", Some(Version::Instrumental)),
            ("Best Hits (Summer Mix)", Some(Version::Medley)),
            ("Song (Extended Mix)", None),
            ("Song (Instant)", None),
        ] {
            assert_eq!(versions(title, "Кто-то").first().copied(), want, "{title}");
        }
        assert_eq!(versions("Song", "Karaoke Stars"), [Version::Karaoke]);
        // Привычка — это хотя бы две песни.
        assert!(own_versions([("A (slowed)", "x"), ("B (live)", "y")]).is_empty());
        assert_eq!(own_versions([("A (slowed)", "x"), ("B sped up", "y")]), HashSet::from([Version::Speed]));
    }

    #[test]
    fn a_song_is_known_under_any_spelling() {
        let same = |a: (&str, &str), b: (&str, &str)| {
            let known = song_forms(a.0, a.1);
            song_forms(b.0, b.1).iter().any(|k| known.contains(k))
        };
        let pair = ("きゅびびびびずむ - Cubibibibism", "Angel");
        assert!(same(pair, ("Cubibibibism", "Angel")));
        assert!(same(pair, ("きゅびびびびずむ", "Angel, Другой")));
        assert!(same(("뚜두뚜두 - DDU-DU DDU-DU", "B"), ("DDU-DU DDU-DU (Remix)", "B")));
        assert!(same(("Song (Remastered 2011)", "A"), ("Song", "A feat. B")));
        assert!(same(("Song - Live", "A"), ("Song (slowed)", "A")));
        assert!(same(("Группа - Песня", "Группа"), ("Песня", "Группа")));
        assert!(same(("天国 (feat. B) Extended Mix", "A"), ("天国 (feat. B)", "A")));
        assert!(same(("Song super slowed", "A"), ("Song", "A")));
        assert!(same(("YAMERO (Anime version)", "Aiobahn"), ("YAMERO", "OVERDOSE, KOTOKO, Aiobahn")));
        assert!(!same(("YAMERO", "KOTOKO"), ("YAMERO", "Другие, Гость")));
        // Пометка — не название, а две части одного сочинения — разные вещи.
        assert!(!same(("Песня - Live", "A"), ("Другая - Live", "A")));
        assert!(!same(("Песня - Remastered 2011", "A"), ("Другая - Remastered 2011", "A")));
        assert!(!same(("Symphony - Allegro", "A"), ("Symphony - Andante", "A")));
        assert!(!same(("Группа - Одна", "Группа"), ("Группа - Другая", "Группа")));
        assert!(!same(("Song", "A"), ("Song", "B")));
    }

    #[test]
    fn length_and_weight() {
        assert!(song_length(None) && song_length(Some(60_000)) && song_length(Some(900_000)));
        assert!(!song_length(Some(59_000)) && !song_length(Some(901_000)));
        assert_eq!(closeness(0), 1.0);
        assert_eq!(closeness(41), 0.5);
    }
}
