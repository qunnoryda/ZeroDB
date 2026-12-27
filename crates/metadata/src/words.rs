//! Слова песни по времени.
//!
//! Внутри программы (кеш и таблица `lyrics`) такой текст хранится расширенным LRC:
//! `[00:27.395]<00:27.395>I <00:27.549>been <00:27.740>`. Метка перед словом — его начало, метка без
//! слова — конец предыдущего. Сюда же переводятся форматы сервисов: Lyricsfile (LRCLIB) и YRC (NetEase).

use serde::Deserialize;

use crate::lrclib::parse_timestamp;

/// Слово (или слог) строки. `text` — с пробелом после слова, если он есть.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LrcWord {
    pub start_ms: u64,
    /// `None` — слово звучит до следующего (последнее — до конца строки).
    pub end_ms: Option<u64>,
    pub text: String,
}

/// Строка LRC. `words` пуст, если размечено только начало строки.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LrcLine {
    pub time_ms: u64,
    pub text: String,
    pub words: Vec<LrcWord>,
}

/// Строки LRC по порядку времени, со словами, если они размечены. Правила — как у
/// [`crate::lrclib::parse_lrc`].
pub fn parse_lrc_lines(text: &str) -> Vec<LrcLine> {
    let mut out = Vec::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let mut rest = line.trim_start();
        let mut stamps = Vec::new();
        while let Some(after) = rest.strip_prefix('[') {
            let Some(end) = after.find(']') else { break };
            stamps.extend(parse_timestamp(&after[..end]));
            // Служебные метки ([ti:…], [offset:…]) пропускаем.
            rest = &after[end + 1..];
        }
        let Some(&first) = stamps.first() else { continue };
        let (text, words) = parse_words(rest.trim(), first);
        for ms in stamps {
            // Повтор строки (припев с несколькими метками): слова сдвигаются вместе с ней.
            let shift = |t: u64| (t + ms).saturating_sub(first);
            let words = words
                .iter()
                .map(|w| LrcWord { start_ms: shift(w.start_ms), end_ms: w.end_ms.map(shift), text: w.text.clone() })
                .collect();
            out.push(LrcLine { time_ms: ms, text: text.clone(), words });
        }
    }
    out.sort_by_key(|l| l.time_ms);
    out
}

/// Делит строку по меткам `<мм:сс.xxx>`. Без меток слов нет, строка остаётся как есть.
fn parse_words(content: &str, line_ms: u64) -> (String, Vec<LrcWord>) {
    let mut words: Vec<LrcWord> = Vec::new();
    let mut start = line_ms;
    let mut chunk = String::new();
    let mut tagged = false;
    let mut rest = content;
    while let Some(open) = rest.find('<') {
        let tail = &rest[open + 1..];
        let stamp = tail.find('>').and_then(|end| Some((end, parse_timestamp(&tail[..end])?)));
        let Some((end, ms)) = stamp else {
            // Обычный знак «<» в тексте.
            chunk.push_str(&rest[..=open]);
            rest = tail;
            continue;
        };
        chunk.push_str(&rest[..open]);
        push_word(&mut words, start, Some(ms), std::mem::take(&mut chunk));
        tagged = true;
        start = ms;
        rest = &tail[end + 1..];
    }
    chunk.push_str(rest);
    if !tagged {
        return (chunk, Vec::new());
    }
    push_word(&mut words, start, None, chunk);
    let text: String = words.iter().map(|w| w.text.as_str()).collect();
    (text.trim().to_owned(), words)
}

fn push_word(words: &mut Vec<LrcWord>, start_ms: u64, end_ms: Option<u64>, text: String) {
    if !text.trim().is_empty() {
        words.push(LrcWord { start_ms, end_ms: end_ms.map(|e| e.max(start_ms)), text });
    } else if let Some(last) = words.last_mut() {
        // Пробел отдельным куском относится к предыдущему слову.
        last.text.push_str(&text);
    }
}

/// Есть ли в тексте разметка по словам (хотя бы одна строка из двух и больше слов).
pub fn has_words(synced: &str) -> bool {
    parse_lrc_lines(synced).iter().any(|l| l.words.len() > 1)
}

fn stamp(ms: u64) -> String {
    format!("{:02}:{:02}.{:03}", ms / 60_000, ms / 1000 % 60, ms % 1000)
}

/// Строки обратно в LRC (со словами — в расширенный).
fn to_lrc(lines: &[LrcLine]) -> String {
    let mut out = String::new();
    for line in lines {
        out.push_str(&format!("[{}]", stamp(line.time_ms)));
        if line.words.is_empty() {
            out.push_str(&line.text);
        }
        for (i, w) in line.words.iter().enumerate() {
            out.push_str(&format!("<{}>{}", stamp(w.start_ms), w.text));
            if let Some(end) = w.end_ms
                && line.words.get(i + 1).is_none_or(|n| n.start_ms != end)
            {
                out.push_str(&format!("<{}>", stamp(end)));
            }
        }
        out.push('\n');
    }
    out
}

// ------------------------------------------------------------------ Lyricsfile (LRCLIB)

#[derive(Deserialize)]
struct Lyricsfile {
    #[serde(default)]
    lines: Vec<FileLine>,
}

#[derive(Deserialize)]
struct FileLine {
    #[serde(default)]
    text: String,
    start_ms: Option<u64>,
    end_ms: Option<u64>,
    #[serde(default)]
    words: Vec<FileWord>,
}

#[derive(Deserialize)]
struct FileWord {
    #[serde(default)]
    text: String,
    start_ms: Option<u64>,
    end_ms: Option<u64>,
}

/// Lyricsfile (YAML) → расширенный LRC. `None`, если файл не разобрался или слов в нём нет.
pub fn lyricsfile_to_lrc(yaml: &str) -> Option<String> {
    let file: Lyricsfile = serde_saphyr::from_str(yaml).map_err(|e| log::debug!("lyricsfile: {e}")).ok()?;
    let mut lines: Vec<LrcLine> = file
        .lines
        .into_iter()
        .filter_map(|l| {
            let time_ms = l.start_ms.or_else(|| l.words.first()?.start_ms)?;
            let text = one_line(&l.text);
            let mut words: Vec<LrcWord> = l
                .words
                .into_iter()
                .filter_map(|w| Some(LrcWord { start_ms: w.start_ms?, end_ms: w.end_ms, text: one_line(&w.text) }))
                .filter(|w| !w.text.trim().is_empty())
                .collect();
            restore_spaces(&text, &mut words);
            // Слов нет, но конец строки известен: вся строка — одно «слово».
            if words.is_empty() && l.end_ms.is_some() && !text.trim().is_empty() {
                words.push(LrcWord { start_ms: time_ms, end_ms: l.end_ms, text: text.trim().to_owned() });
            }
            Some(LrcLine { time_ms, text: text.trim().to_owned(), words })
        })
        .collect();
    lines.sort_by_key(|l| l.time_ms);
    lines.iter().any(|l| l.words.len() > 1).then(|| to_lrc(&lines))
}

/// Перевод строки внутри текста сломал бы LRC.
fn one_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

/// Слова бывают записаны без пробелов («I», «been»): берём их из целой строки, если буквы совпадают,
/// иначе ставим пробел между словами сами.
fn restore_spaces(line: &str, words: &mut [LrcWord]) {
    let letters = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    let joined: String = words.iter().map(|w| w.text.as_str()).collect();
    if letters(&joined) == letters(line) {
        let mut rest = line.trim();
        for w in words.iter_mut() {
            let mut left = letters(&w.text).chars().count();
            // Конец слова: его буквы и пробелы сразу за ними.
            let end = rest
                .char_indices()
                .find(|(_, c)| {
                    if c.is_whitespace() {
                        return false;
                    }
                    if left == 0 {
                        return true;
                    }
                    left -= 1;
                    false
                })
                .map_or(rest.len(), |(i, _)| i);
            w.text = rest[..end].to_owned();
            rest = &rest[end..];
        }
    } else if words.len() > 1 && !joined.trim().contains(char::is_whitespace) {
        words.iter_mut().for_each(|w| w.text.push(' '));
    }
}

// ------------------------------------------------------------------ YRC (NetEase)

/// YRC → расширенный LRC. Строка: `[начало,длина](начало,длина,0)слово(…)слово`, время в мс от начала песни.
/// Строки с данными об авторах (JSON) пропускаются. `None`, если строк со словами нет.
pub fn yrc_to_lrc(yrc: &str) -> Option<String> {
    let mut lines: Vec<LrcLine> = yrc.lines().filter_map(yrc_line).collect();
    lines.sort_by_key(|l| l.time_ms);
    drop_credits(&mut lines);
    lines.iter().any(|l| l.words.len() > 1).then(|| to_lrc(&lines))
}

fn yrc_line(line: &str) -> Option<LrcLine> {
    let (head, mut rest) = line.trim().strip_prefix('[')?.split_once(']')?;
    let time_ms: u64 = head.split(',').next()?.trim().parse().ok()?;
    let mut words = Vec::new();
    while let Some((start_ms, len, tail)) = yrc_tag(rest) {
        // Слово идёт до следующей метки: скобки в самом тексте метками не считаем.
        let end = tail.char_indices().find(|&(i, c)| c == '(' && yrc_tag(&tail[i..]).is_some()).map_or(tail.len(), |(i, _)| i);
        push_word(&mut words, start_ms, Some(start_ms.saturating_add(len)), tail[..end].to_owned());
        rest = &tail[end..];
    }
    let text: String = words.iter().map(|w| w.text.as_str()).collect();
    (!words.is_empty()).then(|| LrcLine { time_ms, text: text.trim().to_owned(), words })
}

/// Метка слова `(начало,длина,0)` в начале строки: время, длина и остаток.
fn yrc_tag(s: &str) -> Option<(u64, u64, &str)> {
    let (tag, tail) = s.strip_prefix('(')?.split_once(')')?;
    let mut parts = tag.split(',');
    let start = parts.next()?.parse().ok()?;
    let len = parts.next()?.parse().ok()?;
    parts.next()?;
    Some((start, len, tail))
}

/// Убирает из обычного LRC NetEase вступительные строки об авторах («作词 : …»).
pub fn without_credits(lrc: &str) -> String {
    let mut lines = parse_lrc_lines(lrc);
    let before = lines.len();
    drop_credits(&mut lines);
    if lines.len() == before { lrc.to_owned() } else { to_lrc(&lines) }
}

fn drop_credits(lines: &mut Vec<LrcLine>) {
    let sung = lines.iter().position(|l| !l.text.is_empty() && !is_credit(&l.text)).unwrap_or(lines.len());
    // Пустые строки перед первой спетой тоже не нужны, но без строк об авторах текст не трогаем.
    if lines[..sung].iter().any(|l| !l.text.is_empty()) {
        lines.drain(..sung);
    }
}

/// «作词 : Имя», «制作人：Имя»: два и больше иероглифа (не «男：» — партию певца), затем двоеточие.
fn is_credit(text: &str) -> bool {
    let Some((role, _)) = text.split_once([':', '：']) else { return false };
    let role = role.trim();
    (2..=12).contains(&role.chars().count()) && role.chars().all(|c| matches!(c, '\u{4E00}'..='\u{9FFF}' | '/' | ' '))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(start_ms: u64, end_ms: Option<u64>, text: &str) -> LrcWord {
        LrcWord { start_ms, end_ms, text: text.into() }
    }

    #[test]
    fn enhanced_lrc_gives_words_and_clean_text() {
        let lines = parse_lrc_lines("[00:01.00]<00:01.00>Hel<00:01.30>lo <00:01.60><00:02.00>you<00:02.50>\n[00:05.00] a < b");
        assert_eq!(lines[0].text, "Hello you");
        assert_eq!(
            lines[0].words,
            [word(1000, Some(1300), "Hel"), word(1300, Some(1600), "lo "), word(2000, Some(2500), "you")]
        );
        assert_eq!((lines[1].text.as_str(), lines[1].words.len()), ("a < b", 0));
        assert_eq!(crate::lrclib::parse_lrc("[00:01.00]<00:01.00>Hey<00:02.00>"), [(1000, "Hey".to_owned())]);
    }

    #[test]
    fn repeated_line_moves_its_words() {
        let lines = parse_lrc_lines("[00:01.00][00:11.00]<00:01.00>a <00:02.00>b");
        assert_eq!(lines[1].words, [word(11_000, Some(12_000), "a "), word(12_000, None, "b")]);
    }

    #[test]
    fn lyricsfile_becomes_lrc_with_words() {
        let yaml = "version: \"1.0\"\nmetadata:\n  title: T\n\nlines:\n- text: \"I'm been \"\n  start_ms: 1000\n  end_ms: 2000\n  words:\n  - text: \"I'm\"\n    start_ms: 1000\n    end_ms: 1200\n  - text: \"been\"\n    start_ms: 1300\n    end_ms: 1900\n- text: ''\n  start_ms: 2000\n- text: whole line\n  start_ms: 3000\n  end_ms: 4000\n";
        let lrc = lyricsfile_to_lrc(yaml).expect("слова есть");
        assert!(has_words(&lrc));
        let lines = parse_lrc_lines(&lrc);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].text, "I'm been");
        assert_eq!(lines[0].words, [word(1000, Some(1200), "I'm "), word(1300, Some(1900), "been")]);
        assert_eq!(lines[1].text, "");
        assert_eq!(lines[2].words, [word(3000, Some(4000), "whole line")]);
    }

    #[test]
    fn lyricsfile_without_words_or_broken_is_none() {
        assert_eq!(lyricsfile_to_lrc("lines:\n- text: a\n  start_ms: 1\n"), None);
        assert_eq!(lyricsfile_to_lrc("lines: [oops"), None);
        assert_eq!(lyricsfile_to_lrc(""), None);
    }

    #[test]
    fn yrc_becomes_lrc_with_words() {
        let yrc = "{\"t\":0,\"c\":[{\"tx\":\"作词: \"}]}\n[1,500](1,250,0)制(251,250,0)作(300,1,0)人(400,1,0)：(410,1,0)X\n\
                   [27400,1500](27400,150,0)I (27550,200,0)(been) (28000,900,0)tryna";
        let lines = parse_lrc_lines(&yrc_to_lrc(yrc).unwrap());
        assert_eq!(lines.len(), 1, "строки об авторах убраны");
        assert_eq!(lines[0].text, "I (been) tryna");
        assert_eq!(lines[0].words[1], word(27_550, Some(27_750), "(been) "));
        assert_eq!(yrc_to_lrc("{\"t\":0}"), None);
    }

    #[test]
    fn credits_go_but_singer_parts_stay() {
        assert_eq!(without_credits("[00:00.00] 作词 : A\n[00:01.00] 作曲 : B\n[00:10.00] 男：歌\n[00:12.00]b"), "[00:10.000]男：歌\n[00:12.000]b\n");
        assert_eq!(without_credits("[00:10.00] Note: hi"), "[00:10.00] Note: hi");
    }
}
