//! Сочетания с Ctrl в любой раскладке.
//!
//! В русской (и любой нелатинской) раскладке Windows на Ctrl+C присылает букву «с», и Slint не
//! узнаёт ни копирование в полях ввода, ни Ctrl+F / Ctrl+K для поиска. Здесь буква заменяется
//! на латинскую той же физической клавиши. Латинские раскладки (в том числе AZERTY, Dvorak) не
//! трогаем: там сочетания идут по буквам раскладки, как принято. Alt не трогаем: Ctrl+Alt в Windows —
//! это AltGr, им набирают символы.

use slint::winit_030::winit::keyboard::{Key, KeyCode, ModifiersState, NativeKey, PhysicalKey};

/// Латинская буква клавиши (нижний регистр), если это буквенная клавиша.
fn letter(code: KeyCode) -> Option<char> {
    use KeyCode::*;
    Some(match code {
        KeyA => 'a', KeyB => 'b', KeyC => 'c', KeyD => 'd', KeyE => 'e', KeyF => 'f', KeyG => 'g',
        KeyH => 'h', KeyI => 'i', KeyJ => 'j', KeyK => 'k', KeyL => 'l', KeyM => 'm', KeyN => 'n',
        KeyO => 'o', KeyP => 'p', KeyQ => 'q', KeyR => 'r', KeyS => 's', KeyT => 't', KeyU => 'u',
        KeyV => 'v', KeyW => 'w', KeyX => 'x', KeyY => 'y', KeyZ => 'z',
        // Ctrl+, — «Настройки»: в русской раскладке на этой клавише «б»
        Comma => ',',
        _ => return None,
    })
}

/// Текст, который нужно отдать Slint вместо пришедшего: латинская буква физической клавиши,
/// если зажат Ctrl (без Alt), а раскладка дала не латинскую букву. `None` — событие не трогаем.
pub fn latin_shortcut(physical: &PhysicalKey, logical: &Key, mods: ModifiersState) -> Option<String> {
    if !mods.control_key() || mods.alt_key() {
        return None;
    }
    let ch = match (physical, logical) {
        // Обычный случай: буква раскладки не латинская.
        (PhysicalKey::Code(code), Key::Character(text)) if !text.chars().all(|c| c.is_ascii()) => letter(*code)?,
        // Клавишу не опознали (так бывает с программным вводом): буква — из виртуального кода Windows.
        (_, Key::Unidentified(NativeKey::Windows(vk))) if (0x41..=0x5A).contains(vk) => {
            char::from(u8::try_from(*vk).ok()?).to_ascii_lowercase()
        }
        _ => return None,
    };
    Some(if mods.shift_key() { ch.to_ascii_uppercase() } else { ch }.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(s: &str) -> Key {
        Key::Character(s.into())
    }

    #[test]
    fn cyrillic_with_ctrl_becomes_latin() {
        let ctrl = ModifiersState::CONTROL;
        assert_eq!(latin_shortcut(&PhysicalKey::Code(KeyCode::KeyC), &ch("с"), ctrl).as_deref(), Some("c"));
        assert_eq!(latin_shortcut(&PhysicalKey::Code(KeyCode::KeyV), &ch("м"), ctrl).as_deref(), Some("v"));
        assert_eq!(latin_shortcut(&PhysicalKey::Code(KeyCode::KeyF), &ch("а"), ctrl).as_deref(), Some("f"));
        assert_eq!(
            latin_shortcut(&PhysicalKey::Code(KeyCode::KeyZ), &ch("Я"), ctrl | ModifiersState::SHIFT).as_deref(),
            Some("Z")
        );
    }

    #[test]
    fn other_cases_are_left_alone() {
        let ctrl = ModifiersState::CONTROL;
        // Латинская раскладка — как есть (и AZERTY: Ctrl+Z на месте W).
        assert_eq!(latin_shortcut(&PhysicalKey::Code(KeyCode::KeyC), &ch("c"), ctrl), None);
        assert_eq!(latin_shortcut(&PhysicalKey::Code(KeyCode::KeyW), &ch("z"), ctrl), None);
        // Без Ctrl — обычный набор русских букв.
        assert_eq!(latin_shortcut(&PhysicalKey::Code(KeyCode::KeyC), &ch("с"), ModifiersState::empty()), None);
        // AltGr (Ctrl+Alt) — набор символов.
        assert_eq!(latin_shortcut(&PhysicalKey::Code(KeyCode::KeyE), &ch("€"), ctrl | ModifiersState::ALT), None);
        // Не буквенная клавиша.
        assert_eq!(latin_shortcut(&PhysicalKey::Code(KeyCode::Digit1), &ch("1"), ctrl), None);
        // Запятая (Ctrl+, — «Настройки») в русской раскладке — «б»: становится запятой.
        assert_eq!(latin_shortcut(&PhysicalKey::Code(KeyCode::Comma), &ch("б"), ctrl).as_deref(), Some(","));
    }

    #[test]
    fn unidentified_key_uses_windows_virtual_key() {
        use slint::winit_030::winit::keyboard::NativeKeyCode;
        let physical = PhysicalKey::Unidentified(NativeKeyCode::Windows(0xE02D));
        let logical = Key::Unidentified(NativeKey::Windows(0x58));
        assert_eq!(latin_shortcut(&physical, &logical, ModifiersState::CONTROL).as_deref(), Some("x"));
        let digit = Key::Unidentified(NativeKey::Windows(0x31));
        assert_eq!(latin_shortcut(&physical, &digit, ModifiersState::CONTROL), None);
    }
}
