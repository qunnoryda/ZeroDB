//! Текст песни: режим показа и текущая строка по позиции. Чистые функции, без UI.

use core_model::i18n::{tr, trf};
use core_model::{LyricsData, LyricsProvider};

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
