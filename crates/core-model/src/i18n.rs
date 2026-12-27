//! Перевод строк Rust-кода (ядро, презентер). Исходный язык — русский: ключ перевода — русский
//! текст. Перевод берётся из того же `.po`, что и строки Slint
//! (`crates/app-slint/translations/en/LC_MESSAGES/app-slint.po`); собирает строки
//! `tools/i18n_extract.py`. Язык выбирает приложение через [`set_current`].

use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

/// Языки интерфейса. Код совпадает с индексом в списке выбора в настройках.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    Ru,
    En,
}

impl Lang {
    pub const ALL: [Lang; 2] = [Lang::Ru, Lang::En];

    /// Код языка — имя папки в `translations/` и значение настройки `ui.language`.
    pub fn code(self) -> &'static str {
        match self {
            Lang::Ru => "ru",
            Lang::En => "en",
        }
    }

    /// Название языка на нём самом (для списка выбора).
    pub fn native_name(self) -> &'static str {
        match self {
            Lang::Ru => "Русский",
            Lang::En => "English",
        }
    }

    pub fn from_code(code: &str) -> Option<Lang> {
        let base = code.split(['-', '_', '@', '.']).next().unwrap_or("").to_ascii_lowercase();
        Lang::ALL.into_iter().find(|l| l.code() == base)
    }

}

static CURRENT: AtomicU8 = AtomicU8::new(0);

/// Текущий язык строк Rust-кода.
pub fn current() -> Lang {
    match CURRENT.load(Ordering::Relaxed) {
        1 => Lang::En,
        _ => Lang::Ru,
    }
}

pub fn set_current(lang: Lang) {
    CURRENT.store(if lang == Lang::En { 1 } else { 0 }, Ordering::Relaxed);
}

/// Запись `.po`: обычная строка или формы множественного числа.
#[derive(Debug, Default)]
struct Catalog {
    strings: HashMap<String, String>,
    plurals: HashMap<String, Vec<String>>,
}

const EN_PO: &str = include_str!("../../app-slint/translations/en/LC_MESSAGES/app-slint.po");

fn en_catalog() -> &'static Catalog {
    static CAT: OnceLock<Catalog> = OnceLock::new();
    CAT.get_or_init(|| parse_po(EN_PO))
}

/// Перевод строки из Rust-кода. Для русского и для строк без перевода возвращает исходную.
/// Подстановки делаются после перевода: `tr("Найдено: {}").replace("{}", ...)`.
pub fn tr(s: &str) -> String {
    match current() {
        Lang::Ru => s.to_string(),
        Lang::En => en_catalog().strings.get(s).filter(|t| !t.is_empty()).cloned().unwrap_or_else(|| s.to_string()),
    }
}

/// Перевод с подстановкой: каждое `{}` по порядку заменяется очередным аргументом.
/// `trf("Найдено треков: {}", &[&n])`.
pub fn trf(s: &str, args: &[&dyn std::fmt::Display]) -> String {
    let template = tr(s);
    let mut out = String::with_capacity(template.len() + 16);
    let mut args = args.iter();
    let mut rest = template.as_str();
    while let Some(i) = rest.find("{}") {
        out.push_str(&rest[..i]);
        match args.next() {
            Some(a) => out.push_str(&a.to_string()),
            None => out.push_str("{}"),
        }
        rest = &rest[i + 2..];
    }
    out.push_str(rest);
    out
}

/// Число со словом в нужной форме: `trn(n, "{n} трек", "{n} трека", "{n} треков")`.
/// Для перевода ключ — первая (единственная) форма; в `.po` у неё `msgid_plural` = последняя форма.
pub fn trn(n: i64, one: &str, few: &str, many: &str) -> String {
    let form = match current() {
        Lang::Ru => ru_form(n, one, few, many).to_string(),
        Lang::En => match en_catalog().plurals.get(one) {
            Some(forms) if forms.len() >= 2 => if n == 1 { forms[0].clone() } else { forms[1].clone() },
            _ => ru_form(n, one, few, many).to_string(),
        },
    };
    form.replace("{n}", &n.to_string())
}

/// Русская форма множественного числа: 1 трек, 2 трека, 5 треков, 11 треков, 21 трек.
pub fn ru_form<'a>(n: i64, one: &'a str, few: &'a str, many: &'a str) -> &'a str {
    let n = n.unsigned_abs();
    let (m10, m100) = (n % 10, n % 100);
    if m10 == 1 && m100 != 11 {
        one
    } else if (2..=4).contains(&m10) && !(12..=14).contains(&m100) {
        few
    } else {
        many
    }
}

/// Простой разбор `.po`: msgctxt (перевод с контекстом нужен Slint и обычный с тем же ключом не заменяет), msgid, msgid_plural, msgstr, msgstr[N],
/// многострочные строки и экранирование `\n \t \" \\`.
fn parse_po(text: &str) -> Catalog {
    #[derive(Default)]
    struct Entry {
        context: bool,
        id: String,
        plural: Option<String>,
        strs: Vec<String>,
    }
    enum Field {
        None,
        Ctx,
        Id,
        Plural,
        Str(usize),
    }
    let mut cat = Catalog::default();
    let mut e = Entry::default();
    let mut field = Field::None;
    let flush = |e: &mut Entry, cat: &mut Catalog| {
        let entry = std::mem::take(e);
        if entry.id.is_empty() {
            return;
        }
        match entry.plural {
            Some(_) => {
                cat.plurals.insert(entry.id, entry.strs);
            }
            None if entry.context => {
                cat.strings.entry(entry.id).or_insert(entry.strs.into_iter().next().unwrap_or_default());
            }
            None => {
                cat.strings.insert(entry.id, entry.strs.into_iter().next().unwrap_or_default());
            }
        }
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, rest) = match line.split_once(' ') {
            Some((k, r)) if !line.starts_with('"') => (k, r.trim()),
            _ => ("", line),
        };
        let value = unquote(rest);
        match key {
            "msgctxt" => {
                flush(&mut e, &mut cat);
                e.context = true;
                field = Field::Ctx;
            }
            "msgid" => {
                if !matches!(field, Field::Ctx) {
                    flush(&mut e, &mut cat);
                }
                e.id = value;
                field = Field::Id;
            }
            "msgid_plural" => {
                e.plural = Some(value);
                field = Field::Plural;
            }
            k if k.starts_with("msgstr") => {
                let idx = k.strip_prefix("msgstr[").and_then(|r| r.strip_suffix(']')).and_then(|n| n.parse().ok()).unwrap_or(0);
                if e.strs.len() <= idx {
                    e.strs.resize(idx + 1, String::new());
                }
                e.strs[idx] = value;
                field = Field::Str(idx);
            }
            "" => match field {
                Field::Id => e.id.push_str(&value),
                Field::Plural => e.plural.get_or_insert_with(String::new).push_str(&value),
                Field::Str(i) => e.strs[i].push_str(&value),
                Field::Ctx | Field::None => {}
            },
            _ => {}
        }
    }
    flush(&mut e, &mut cat);
    cat
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    let s = s.strip_prefix('"').and_then(|r| r.strip_suffix('"')).unwrap_or(s);
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const PO: &str = r#"
msgid ""
msgstr ""
"Plural-Forms: nplurals=2; plural=(n != 1);\n"

#: ui/app.slint:1
msgid "Настройки"
msgstr "Settings"

msgctxt "Menu"
msgid "Открыть"
msgstr "Open"

msgctxt "Menu"
msgid "Настройки"
msgstr "Preferences"

msgid "Строка с \"кавычками\""
msgstr ""
"Line with "
"\"quotes\""

msgid "{n} трек"
msgid_plural "{n} треков"
msgstr[0] "{n} track"
msgstr[1] "{n} tracks"
"#;

    #[test]
    fn parses_po_entries() {
        let c = parse_po(PO);
        assert_eq!(c.strings.get("Настройки").map(String::as_str), Some("Settings"));
        assert_eq!(c.strings.get("Открыть").map(String::as_str), Some("Open"));
        assert_eq!(c.strings.get("Строка с \"кавычками\"").map(String::as_str), Some("Line with \"quotes\""));
        assert_eq!(c.plurals.get("{n} трек").unwrap(), &vec!["{n} track".to_string(), "{n} tracks".to_string()]);
        assert!(!c.strings.contains_key(""));
    }

    #[test]
    fn substitutes_args() {
        assert_eq!(trf("{} из {}", &[&1, &"двух"]), "1 из двух");
        assert_eq!(trf("без аргументов {}", &[]), "без аргументов {}");
    }

    #[test]
    fn russian_plural_forms() {
        let f = |n| ru_form(n, "трек", "трека", "треков");
        assert_eq!([f(1), f(2), f(5), f(11), f(12), f(21), f(22), f(25), f(111)], ["трек", "трека", "треков", "треков", "треков", "трек", "трека", "треков", "треков"]);
    }

    #[test]
    fn language_codes() {
        assert_eq!(Lang::from_code("ru-RU"), Some(Lang::Ru));
        assert_eq!(Lang::from_code("en_US.UTF-8"), Some(Lang::En));
        assert_eq!(Lang::from_code("de-DE"), None);
    }

    #[test]
    fn bundled_po_parses() {
        // Файл перевода должен разбираться без паники.
        let _ = en_catalog();
    }
}
