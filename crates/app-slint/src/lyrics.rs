//! Текст песни: режим показа и текущая строка по позиции. Чистые функции, без UI.

use core_model::i18n::{tr, trf};
use core_model::{LyricLine, LyricsData, LyricsProvider};

use crate::lyrics_blur::Row;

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
        Some(d) if d.synced.iter().any(|l| !l.text.trim().is_empty()) => LyricsMode::Synced,
        Some(d) if d.plain.as_deref().is_some_and(|p| !p.trim().is_empty()) => LyricsMode::Plain,
        Some(_) => LyricsMode::NotFound,
    }
}

/// Индекс строки, которая звучит в позицию `position_ms`: последняя строка с `time_ms <= position_ms`.
/// `times` отсортирован по возрастанию. До первой строки результат `None`.
pub fn current_line_index(times: &[u64], position_ms: u64) -> Option<usize> {
    times.partition_point(|&t| t <= position_ms).checked_sub(1)
}

/// Строка проигрыша: три точки, которые заполняются по очереди до следующей строки.
pub const BREAK_TEXT: &str = "• • •";
/// Проигрыш короче — просто пауза между строками, точек для неё нет.
const BREAK_MIN_MS: u64 = 5_000;
/// То же, когда конец пения неизвестен и посчитан на глаз.
const BREAK_MIN_GUESS_MS: u64 = 7_000;

/// Отрезок заливки: пока идёт время `start_ms..end_ms`, закрашиваются буквы `from..to` (без пробелов).
#[derive(Clone, Debug, PartialEq)]
struct Span {
    start_ms: u64,
    end_ms: u64,
    from: usize,
    to: usize,
}

/// Строка на экране: спетая или проигрыш (точки).
#[derive(Clone, Debug, PartialEq)]
pub struct ShownLine {
    pub start_ms: u64,
    pub text: String,
    spans: Vec<Span>,
}

fn letters(text: &str) -> usize {
    text.chars().filter(|c| !c.is_whitespace()).count()
}

impl ShownLine {
    fn pause(start_ms: u64, end_ms: u64) -> Self {
        let at = |i: u64| start_ms + (end_ms - start_ms) * i / 3;
        let spans = (0..3).map(|i| Span { start_ms: at(i), end_ms: at(i + 1), from: i as usize, to: i as usize + 1 });
        Self { start_ms, text: BREAK_TEXT.to_owned(), spans: spans.collect() }
    }

    /// `end_ms` — когда строка допета.
    fn sung(line: &LyricLine, end_ms: u64, show: &impl Fn(&str) -> String) -> Self {
        let text = show(line.text.trim());
        let end_ms = end_ms.max(line.time_ms + 1);
        let mut spans = Vec::with_capacity(line.words.len().max(1));
        let (mut from, mut clock) = (0, line.time_ms);
        for (i, w) in line.words.iter().enumerate() {
            let next = line.words.get(i + 1).map_or(end_ms, |n| n.start_ms);
            // Время только вперёд и не дальше конца строки, какой бы ни была разметка.
            let start = w.start_ms.clamp(clock, end_ms);
            clock = w.end_ms.unwrap_or(next).clamp(start, end_ms);
            let to = from + letters(&show(&w.text));
            spans.push(Span { start_ms: start, end_ms: clock, from, to });
            from = to;
        }
        if spans.is_empty() {
            spans.push(Span { start_ms: line.time_ms, end_ms, from: 0, to: letters(&text) });
        }
        Self { start_ms: line.time_ms, text, spans }
    }

    /// Закрашенная доля строки (0…1) в момент `at_ms`. Место слова — по нарисованным рядам `rows`,
    /// а пока их нет — по числу букв.
    pub fn fill(&self, at_ms: u64, rows: Option<&[Row]>) -> f32 {
        let all = letters(&self.text);
        let place = |n: usize| {
            rows.and_then(|r| crate::lyrics_blur::fraction(r, n)).unwrap_or(if all == 0 { 0.0 } else { n as f32 / all as f32 })
        };
        let Some(i) = self.spans.partition_point(|s| s.start_ms <= at_ms).checked_sub(1) else { return 0.0 };
        let s = &self.spans[i];
        let (from, to) = (place(s.from), place(s.to));
        let t = if at_ms >= s.end_ms { 1.0 } else { (at_ms - s.start_ms) as f32 / (s.end_ms - s.start_ms) as f32 };
        (from + (to - from) * t).clamp(0.0, 1.0)
    }
}

/// Строки для показа: спетые, а между ними — точки в проигрышах, во вступлении и после последней строки.
/// Проигрыш размечен пустой строкой, виден по концу последнего слова или угадан по темпу пения.
/// `show` — вид текста («Латиница»).
pub fn timeline(lines: &[LyricLine], duration_ms: Option<u64>, show: impl Fn(&str) -> String) -> Vec<ShownLine> {
    let is_text = |l: &LyricLine| !l.text.trim().is_empty();
    // Обычный темп песни: сколько звучит одна буква (медиана по строкам, за которыми сразу идёт следующая).
    let mut paces: Vec<u64> = lines
        .windows(2)
        .filter(|w| is_text(&w[0]) && is_text(&w[1]))
        .map(|w| (w[1].time_ms - w[0].time_ms) / letters(&w[0].text) as u64)
        .collect();
    paces.sort_unstable();
    let pace = paces.get(paces.len() / 2).copied().unwrap_or(100).clamp(40, 200);

    let mut out = Vec::with_capacity(lines.len() + 4);
    match lines.iter().find(|l| is_text(l)) {
        Some(first) if first.time_ms >= BREAK_MIN_MS => out.push(ShownLine::pause(0, first.time_ms)),
        Some(_) => {}
        None => return out,
    }
    for (i, line) in lines.iter().enumerate().filter(|(_, l)| is_text(l)) {
        let rest = &lines[i + 1..];
        // Начало следующей спетой строки; после последней — конец трека.
        let next = rest.iter().find(|l| is_text(l)).map(|l| l.time_ms).or(duration_ms.filter(|d| *d > line.time_ms));
        let limit = next.unwrap_or(u64::MAX);
        let marked = rest.first().filter(|l| !is_text(l)).map(|l| l.time_ms);
        let known = line.words.last().and_then(|w| w.end_ms).or(marked);
        // Без известного конца — по темпу: от последнего слова, а если слова не размечены, от начала строки.
        let (from, left) = line.words.last().map_or((line.time_ms, line.text.as_str()), |w| (w.start_ms, w.text.as_str()));
        let guess = from.max(line.time_ms) + letters(left) as u64 * pace * 5 / 4 + 400;
        let end = known.unwrap_or(guess).clamp(line.time_ms, limit);
        out.push(ShownLine::sung(line, end, &show));
        let min = if known.is_some() { BREAK_MIN_MS } else { BREAK_MIN_GUESS_MS };
        if let Some(next) = next
            && next - end >= min
        {
            out.push(ShownLine::pause(end, next));
        }
    }
    out
}

/// Позиция, по которой выбирается строка: звук + смещение синхронизации. `+` сдвигает строки раньше
/// (текст отстаёт от звука). Не уходит ниже нуля.
pub fn shifted_position(position_ms: u64, offset_ms: i64) -> u64 {
    (position_ms as i64).saturating_add(offset_ms).max(0) as u64
}

/// Смещение для показа: «+1,0 с», «−0,5 с», «0,0 с». Десятые округляются.
pub fn format_offset(offset_ms: i64) -> String {
    let sign = match offset_ms {
        0 => "",
        o if o > 0 => "+",
        _ => "−",
    };
    let tenths = (offset_ms.unsigned_abs() + 50) / 100;
    trf("{}{},{} с", &[&sign, &(tenths / 10), &(tenths % 10)])
}

/// Пункт меню текста. `Search` — только при включённой сети (как и автопоиск).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LyricsMenuAction {
    Search(LyricsProvider),
    Translit,
    PasteOwn,
    Reset,
}

/// Пункты меню «⋯» на экране текста: подпись и действие, по порядку показа.
pub fn menu_entries(online: bool, translit: bool) -> Vec<(String, LyricsMenuAction)> {
    let mut items = Vec::new();
    if online {
        for (provider, name) in [
            (LyricsProvider::LrcLib, "LRCLIB"),
            (LyricsProvider::NetEase, "NetEase"),
            (LyricsProvider::LyricsOvh, "lyrics.ovh"),
            (LyricsProvider::Genius, "Genius"),
        ] {
            items.push((trf("Искать в {}", &[&name]), LyricsMenuAction::Search(provider)));
        }
    }
    let translit_label = if translit { tr("Латиница: выкл") } else { tr("Латиница: вкл") };
    items.push((translit_label, LyricsMenuAction::Translit));
    items.push((tr("Вставить свой текст…"), LyricsMenuAction::PasteOwn));
    if online {
        items.push((tr("Сбросить"), LyricsMenuAction::Reset));
    }
    items
}

/// Латинская запись буквы русского, украинского или белорусского алфавита (строчная).
fn latin_of(lower: char) -> Option<&'static str> {
    Some(match lower {
        'а' => "a",
        'б' => "b",
        'в' => "v",
        'г' | 'ґ' => "g",
        'д' => "d",
        'е' => "e",
        'є' => "ye",
        'ж' => "zh",
        'з' => "z",
        'и' | 'і' => "i",
        'ї' => "yi",
        'й' => "y",
        'к' => "k",
        'л' => "l",
        'м' => "m",
        'н' => "n",
        'о' => "o",
        'п' => "p",
        'р' => "r",
        'с' => "s",
        'т' => "t",
        'у' | 'ў' => "u",
        'ф' => "f",
        'х' => "kh",
        'ц' => "ts",
        'ч' => "ch",
        'ш' => "sh",
        'щ' => "shch",
        'ъ' | 'ь' => "",
        'ы' => "y",
        'э' => "e",
        'ю' => "yu",
        'я' => "ya",
        'ё' => "yo",
        _ => return None,
    })
}

/// Заглавная кириллическая буква (для выбора «ЖЖ» → «ZHZH» или «Жук» → «Zhuk»).
fn is_cyrillic_upper(c: char) -> bool {
    c.is_uppercase() && latin_of(lower(c)).is_some()
}

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// Кириллица → латиница (схема «ж→zh, щ→shch, ы→y»). Регистр сохраняется: первая буква слова
/// заглавная, а если следом идёт ещё заглавная кириллица — всё слово заглавными. Прочие символы
/// (латиница, цифры, знаки) не меняются. Перевод смысла не делает: только буквы.
pub fn transliterate(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    for (i, &c) in chars.iter().enumerate() {
        let Some(latin) = latin_of(lower(c)) else {
            out.push(c);
            continue;
        };
        if !c.is_uppercase() {
            out.push_str(latin);
            continue;
        }
        let in_caps_run = chars.get(i + 1).is_some_and(|&n| is_cyrillic_upper(n)) || (i > 0 && is_cyrillic_upper(chars[i - 1]));
        if in_caps_run {
            out.push_str(&latin.to_uppercase());
        } else {
            let mut letters = latin.chars();
            if let Some(first) = letters.next() {
                out.extend(first.to_uppercase());
                out.push_str(letters.as_str());
            }
        }
    }
    out
}

/// Подпись источника под текстом. Пустой источник — без подписи.
pub fn caption(source: &str) -> String {
    if source.trim().is_empty() { String::new() } else { trf("Текст: {}", &[&source]) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_model::LyricWord;

    fn line(time_ms: u64, text: &str) -> LyricLine {
        LyricLine { time_ms, text: text.into(), ..Default::default() }
    }

    fn starts(lines: &[ShownLine]) -> Vec<(u64, &str)> {
        lines.iter().map(|l| (l.start_ms, l.text.as_str())).collect()
    }

    #[test]
    fn breaks_become_dots() {
        let src = [
            line(12_000, "one two"),
            line(14_000, ""),
            line(24_000, "three four"),
            line(26_000, ""), // короткая пауза: точек нет
            line(28_000, "five six"),
            line(29_000, "seven"),
        ];
        let shown = timeline(&src, Some(60_000), str::to_owned);
        assert_eq!(
            starts(&shown)[..6],
            [(0, BREAK_TEXT), (12_000, "one two"), (14_000, BREAK_TEXT), (24_000, "three four"), (28_000, "five six"), (29_000, "seven")]
        );
        // после последней строки музыка играет до конца трека
        assert_eq!((shown.len(), shown[6].text.as_str()), (7, BREAK_TEXT));
        // точки заполняются по очереди: проигрыш 14–24 с
        let dots = &shown[2];
        assert_eq!(dots.fill(14_000, None), 0.0);
        assert!((dots.fill(19_000, None) - 0.5).abs() < 0.01);
        assert_eq!(dots.fill(24_000, None), 1.0);
        // без длительности трека концовку не показываем
        assert_eq!(timeline(&src, None, str::to_owned).len(), 6);
    }

    #[test]
    fn unmarked_hole_is_found_by_pace() {
        // строки по 2 с, затем дыра в 30 с без пустой строки
        let src = [line(1_000, "aaaa bbbb"), line(3_000, "cccc dddd"), line(5_000, "eeee ffff"), line(35_000, "gggg"), line(36_000, "hhhh")];
        let shown = timeline(&src, None, str::to_owned);
        assert_eq!(shown.len(), 6);
        assert_eq!(shown[3].text, BREAK_TEXT);
        assert!(shown[3].start_ms > 7_000 && shown[3].start_ms < 9_000, "{}", shown[3].start_ms);
        // заливка строки перед дырой не тянется до следующей
        assert_eq!(shown[2].fill(shown[3].start_ms, None), 1.0);
    }

    #[test]
    fn words_drive_the_fill() {
        let word = |start_ms, end_ms, text: &str| LyricWord { start_ms, end_ms, text: text.into() };
        let src = [LyricLine {
            time_ms: 1_000,
            text: "ab cd".into(),
            words: vec![word(1_000, Some(1_200), "ab "), word(3_000, None, "cd")],
        }, line(4_000, "x")];
        let l = &timeline(&src, None, str::to_owned)[0];
        assert_eq!(l.fill(500, None), 0.0);
        assert_eq!(l.fill(1_100, None), 0.25);
        assert_eq!(l.fill(2_500, None), 0.5, "пауза между словами: заливка стоит");
        assert_eq!(l.fill(4_000, None), 1.0);
        // «Латиница»: букв больше, но слова остаются на своих местах
        let src = [LyricLine { time_ms: 0, text: "щ а".into(), words: vec![word(0, Some(100), "щ "), word(200, Some(300), "а")] }];
        assert_eq!(timeline(&src, None, transliterate)[0].fill(150, None), 0.8);
    }

    #[test]
    fn broken_word_times_do_not_break_the_fill() {
        let word = |start_ms, end_ms, text: &str| LyricWord { start_ms, end_ms, text: text.into() };
        let src = [LyricLine { time_ms: 5_000, text: "a b".into(), words: vec![word(9_000, Some(1), "a "), word(2_000, Some(90_000), "b")] }, line(6_000, "x")];
        let l = &timeline(&src, None, str::to_owned)[1];
        let mut last = 0.0;
        for t in (4_000..8_000).step_by(100) {
            let f = l.fill(t, None);
            assert!(f >= last && f <= 1.0);
            last = f;
        }
        assert!(timeline(&[line(0, ""), line(9_000, " ")], Some(20_000), str::to_owned).is_empty());
    }

    fn synced(times: &[u64]) -> LyricsData {
        LyricsData {
            synced: times.iter().map(|&t| line(t, &format!("л{t}"))).collect(),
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

    #[test]
    fn offset_shifts_the_current_line() {
        let times = [1000, 2000, 5000];
        // текст отстаёт на 600 мс: при звуке 1500 уже должна звучать строка 2000
        assert_eq!(current_line_index(&times, shifted_position(1500, 0)), Some(0));
        assert_eq!(current_line_index(&times, shifted_position(1500, 600)), Some(1));
        // отрицательное смещение задерживает строки
        assert_eq!(current_line_index(&times, shifted_position(5100, -200)), Some(1));
        // у нуля позиция не уходит
        assert_eq!(shifted_position(100, -500), 0);
        assert_eq!(shifted_position(0, -1), 0);
    }

    #[test]
    fn offset_text() {
        assert_eq!(format_offset(0), "0,0 с");
        assert_eq!(format_offset(1000), "+1,0 с");
        assert_eq!(format_offset(-500), "−0,5 с");
        assert_eq!(format_offset(500), "+0,5 с");
        assert_eq!(format_offset(1250), "+1,3 с");
        assert_eq!(format_offset(-2400), "−2,4 с");
    }

    #[test]
    fn transliteration_scheme() {
        assert_eq!(transliterate("Привет, мир!"), "Privet, mir!");
        assert_eq!(transliterate("ж ш щ ч ц х ю я ё"), "zh sh shch ch ts kh yu ya yo");
        assert_eq!(transliterate("Щука"), "Shchuka");
        assert_eq!(transliterate("Ёж"), "Yozh");
        assert_eq!(transliterate("Объект"), "Obekt");
        assert_eq!(transliterate("Съезд, мягкий знак ь"), "Sezd, myagkiy znak ");
        // все буквы заглавными, если рядом заглавные
        assert_eq!(transliterate("ЖЖ СССР Жук"), "ZHZH SSSR Zhuk");
        // украинские и белорусские буквы
        assert_eq!(transliterate("Їжак і Єва ґанок ў"), "Yizhak i Yeva ganok u");
        // латиница, цифры и знаки не меняются
        assert_eq!(transliterate("Hello 2024 — ok"), "Hello 2024 — ok");
        assert_eq!(transliterate(""), "");
    }

    #[test]
    fn menu_depends_on_network_and_translit() {
        let online = menu_entries(true, false);
        assert_eq!(online.first().map(|(s, _)| s.as_str()), Some("Искать в LRCLIB"));
        assert!(online.iter().any(|(s, a)| s == "Искать в Genius" && *a == LyricsMenuAction::Search(LyricsProvider::Genius)));
        assert!(online.iter().any(|(s, a)| s == "Латиница: вкл" && *a == LyricsMenuAction::Translit));
        assert!(online.iter().any(|(_, a)| *a == LyricsMenuAction::PasteOwn));
        assert!(online.iter().any(|(s, a)| s == "Сбросить" && *a == LyricsMenuAction::Reset));

        let offline = menu_entries(false, true);
        assert!(offline.iter().all(|(_, a)| !matches!(a, LyricsMenuAction::Search(_) | LyricsMenuAction::Reset)));
        assert!(offline.iter().any(|(s, _)| s == "Латиница: выкл"));
        assert!(offline.iter().any(|(s, _)| s == "Вставить свой текст…"));
    }
}
