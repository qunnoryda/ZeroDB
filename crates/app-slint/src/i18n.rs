//! Выбор языка интерфейса. Строки Slint переводит сам Slint (`@tr`, переводы вшиты при сборке из
//! `translations/<язык>/LC_MESSAGES/app-slint.po`), строки Rust — `core_model::i18n::tr`.

#[allow(unused_imports)]
pub use core_model::i18n::{Lang, current, tr, trf, trn};

/// Язык системы; если он не поддержан — английский (русский — также для украинской,
/// белорусской и казахской систем).
pub fn system_language() -> Lang {
    let loc = sys_locale().unwrap_or_default();
    match Lang::from_code(&loc) {
        Some(l) => l,
        None if ["uk", "be", "kk"].iter().any(|p| loc.to_ascii_lowercase().starts_with(p)) => Lang::Ru,
        None => Lang::En,
    }
}

/// Язык по настройке `ui.language`: `auto` (или пусто) — язык системы.
pub fn language_from_setting(value: &str) -> Lang {
    if value.is_empty() || value == "auto" { system_language() } else { Lang::from_code(value).unwrap_or_else(system_language) }
}

/// Выбирает язык для строк Rust и для Slint. Вызывать после создания окна.
pub fn set_language(lang: Lang) {
    core_model::i18n::set_current(lang);
    if let Err(e) = slint::select_bundled_translation(lang.code()) {
        log::warn!("перевод {}: {e}", lang.code());
    }
}

#[cfg(windows)]
fn sys_locale() -> Option<String> {
    use windows_sys::Win32::Globalization::GetUserDefaultLocaleName;
    let mut buf = [0u16; 85];
    // SAFETY: буфер на LOCALE_NAME_MAX_LENGTH (85) символов, функция пишет не больше.
    let n = unsafe { GetUserDefaultLocaleName(buf.as_mut_ptr(), buf.len() as i32) };
    (n > 1).then(|| String::from_utf16_lossy(&buf[..(n as usize - 1)]))
}

#[cfg(not(windows))]
fn sys_locale() -> Option<String> {
    std::env::var("LC_ALL").or_else(|_| std::env::var("LANG")).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setting_values() {
        assert_eq!(language_from_setting("en"), Lang::En);
        assert_eq!(language_from_setting("ru"), Lang::Ru);
    }
}
