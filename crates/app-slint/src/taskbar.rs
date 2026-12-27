//! Кнопки на миниатюре окна в панели задач: избранное, назад, играть/пауза, вперёд.
//!
//! Кнопки живут у Проводника: их один раз добавляют к кнопке окна в панели задач, дальше только меняют.
//! Кнопка окна создаётся заново после ухода в трей и перезапуска Проводника — об этом приходит
//! сообщение «TaskbarButtonCreated», и миниатюра собирается снова. Нажатие приходит окну как `WM_COMMAND`.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::rc::Rc;

use core_model::i18n::tr;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
use windows_sys::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::Shell::{
    DefSubclassProc, SetWindowSubclass, THB_FLAGS, THB_ICON, THB_TOOLTIP, THBF_DISABLED, THBF_ENABLED, THBN_CLICKED, THUMBBUTTON,
    TaskbarList,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, DestroyIcon, HICON, ICONINFO, RegisterWindowMessageW, SM_CXSMICON, WM_COMMAND, WM_DPICHANGED, WM_SETTINGCHANGE,
};
use windows_sys::core::{GUID, HRESULT, w};

/// Нажатая кнопка.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Favorite,
    Previous,
    PlayPause,
    Next,
}

/// Порядок на миниатюре; номер кнопки для Windows — её место здесь плюс [`FIRST_ID`].
const BUTTONS: [Button; 4] = [Button::Favorite, Button::Previous, Button::PlayPause, Button::Next];
const FIRST_ID: u32 = 0x5A00;
const SUBCLASS_ID: usize = 0x5A45;

/// Что показывают кнопки.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub has_track: bool,
    pub playing: bool,
    pub favorite: bool,
    /// Трек можно отметить: на чужом устройстве он бывает неизвестен этой фонотеке.
    pub can_favorite: bool,
}

const HEART: &str = include_str!("../assets/icons/heart.svg");
const HEART_FILLED: &str = include_str!("../assets/icons/heart-filled.svg");
const PREVIOUS: &str = include_str!("../assets/icons/skip-back.svg");
const PLAY: &str = include_str!("../assets/icons/play.svg");
const PAUSE: &str = include_str!("../assets/icons/pause.svg");
const NEXT: &str = include_str!("../assets/icons/skip-forward.svg");

impl Button {
    fn icon(self, s: State) -> &'static str {
        match self {
            Self::Favorite if s.favorite => HEART_FILLED,
            Self::Favorite => HEART,
            Self::Previous => PREVIOUS,
            Self::PlayPause if s.playing => PAUSE,
            Self::PlayPause => PLAY,
            Self::Next => NEXT,
        }
    }

    fn tip(self, s: State) -> String {
        match self {
            Self::Favorite if s.favorite => tr("Убрать из избранного"),
            Self::Favorite => tr("В избранное"),
            Self::Previous => tr("Предыдущий трек"),
            Self::PlayPause if s.playing => tr("Пауза"),
            Self::PlayPause => tr("Играть"),
            Self::Next => tr("Следующий трек"),
        }
    }
}

fn button_by_id(id: u32) -> Option<Button> {
    BUTTONS.get(id.checked_sub(FIRST_ID)? as usize).copied()
}

thread_local! {
    static BAR: RefCell<Option<Bar>> = const { RefCell::new(None) };
    static HANDLER: RefCell<Option<Rc<dyn Fn(Button)>>> = const { RefCell::new(None) };
    static BUTTON_CREATED: Cell<u32> = const { Cell::new(0) };
}

/// Подключает кнопки к окну. Вызывать из потока окна; `handler` приходит через очередь Slint.
/// Повторный вызов ничего не делает.
pub fn attach(hwnd: *mut c_void, state: State, handler: impl Fn(Button) + 'static) {
    if BAR.with_borrow(Option::is_some) {
        return;
    }
    let Some(list) = TaskbarApi::new() else {
        log::warn!("кнопки на миниатюре: панель задач недоступна");
        return;
    };
    let hwnd = hwnd as HWND;
    // SAFETY: своё живое окно, вызов из его потока.
    unsafe {
        BUTTON_CREATED.set(RegisterWindowMessageW(w!("TaskbarButtonCreated")));
        if SetWindowSubclass(hwnd, Some(window_proc), SUBCLASS_ID, 0) == 0 {
            log::warn!("кнопки на миниатюре: обработчик окна не поставлен");
            return;
        }
    }
    HANDLER.set(Some(Rc::new(handler)));
    BAR.set(Some(Bar { hwnd, list, state, added: false }));
    // Кнопка окна могла появиться раньше обработчика; если её ещё нет, сработает сообщение.
    with_bar(Bar::add);
}

/// Новое состояние плеера.
pub fn update(state: State) {
    with_bar(|b| {
        if b.state != state {
            b.state = state;
            b.refresh();
        }
    });
}

/// Вызовы COM могут разобрать очередь сообщений и вернуться сюда же: занятую миниатюру пропускаем.
fn with_bar(f: impl FnOnce(&mut Bar)) {
    BAR.with(|b| {
        if let Ok(mut b) = b.try_borrow_mut()
            && let Some(bar) = b.as_mut()
        {
            f(bar);
        }
    });
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, _id: usize, _data: usize) -> LRESULT {
    if msg == WM_COMMAND && (wp >> 16) as u32 & 0xFFFF == THBN_CLICKED {
        if let Some(button) = button_by_id(wp as u32 & 0xFFFF) {
            // Не внутри обработки сообщения winit (как в tray.rs).
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(handler) = HANDLER.with_borrow(Clone::clone) {
                    handler(button);
                }
            });
            return 0;
        }
    } else if msg != 0 && msg == BUTTON_CREATED.get() {
        with_bar(Bar::add);
    } else if msg == WM_SETTINGCHANGE || msg == WM_DPICHANGED {
        // Сменилась тема Windows или масштаб: значки другого цвета или размера.
        with_bar(Bar::refresh);
    }
    // SAFETY: параметры пришли от Windows без изменений.
    unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
}

struct Bar {
    hwnd: HWND,
    list: TaskbarApi,
    state: State,
    added: bool,
}

impl Bar {
    fn add(&mut self) {
        self.added = self.send(true);
    }

    fn refresh(&mut self) {
        if self.added {
            self.send(false);
        }
    }

    fn send(&self, add: bool) -> bool {
        // SAFETY: hwnd — своё живое окно.
        let size = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForWindow(self.hwnd).max(96)) }.max(16) as u32;
        let ink = if light_taskbar() { [0x1A; 3] } else { [0xFF; 3] };
        let mut buttons = [THUMBBUTTON::default(); BUTTONS.len()];
        for (i, (out, button)) in buttons.iter_mut().zip(BUTTONS).enumerate() {
            out.dwMask = THB_ICON | THB_TOOLTIP | THB_FLAGS;
            out.iId = FIRST_ID + i as u32;
            out.hIcon = svg_pixels(button.icon(self.state), size, ink).map_or(std::ptr::null_mut(), |px| make_icon(&px, size));
            let enabled = self.state.has_track && (button != Button::Favorite || self.state.can_favorite);
            out.dwFlags = if enabled { THBF_ENABLED } else { THBF_DISABLED };
            // Последняя ячейка остаётся нулём.
            let end = out.szTip.len() - 1;
            out.szTip[..end].iter_mut().zip(button.tip(self.state).encode_utf16()).for_each(|(d, c)| *d = c);
        }
        let done = self.list.set_buttons(self.hwnd, &buttons, add);
        // Проводник делает себе копии значков.
        for b in buttons.iter().filter(|b| !b.hIcon.is_null()) {
            // SAFETY: значок создан выше и больше не нужен.
            unsafe { DestroyIcon(b.hIcon) };
        }
        done
    }
}

/// Светлая ли панель задач (тема Windows, а не программы).
fn light_taskbar() -> bool {
    let (mut value, mut size) = (0u32, 4u32);
    // SAFETY: буфер на 4 байта, тип ограничен DWORD.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("SystemUsesLightTheme"),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&raw mut value).cast(),
            &mut size,
        )
    };
    status == 0 && value != 0
}

/// Рисует значок цветом `ink` в квадрате `size`: пиксели BGRA без умножения на альфу, как ждёт Windows.
fn svg_pixels(svg: &str, size: u32, ink: [u8; 3]) -> Option<Vec<u8>> {
    let sized = svg.replacen(r#"width="24" height="24""#, &format!(r#"width="{size}" height="{size}""#), 1);
    let image = slint::Image::load_from_svg_data(sized.as_bytes()).ok()?.to_rgba8()?;
    if (image.width(), image.height()) != (size, size) {
        return None;
    }
    Some(image.as_slice().iter().flat_map(|p| [ink[2], ink[1], ink[0], p.a]).collect())
}

fn make_icon(bgra: &[u8], size: u32) -> HICON {
    let side = size as i32;
    // Маска пустая: прозрачность берётся из альфы. Строка маски выровнена по 2 байта.
    let mask = vec![0u8; size.div_ceil(16) as usize * 2 * size as usize];
    // SAFETY: размеры буферов соответствуют картинкам; картинки копируются в значок и освобождаются.
    unsafe {
        let color = CreateBitmap(side, side, 1, 32, bgra.as_ptr().cast());
        let mask = CreateBitmap(side, side, 1, 1, mask.as_ptr().cast());
        let icon = CreateIconIndirect(&ICONINFO { fIcon: 1, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color });
        DeleteObject(color);
        DeleteObject(mask);
        icon
    }
}

// ------------------------------------------------------------------ ITaskbarList3

const IID_ITASKBARLIST3: GUID = GUID::from_u128(0xea1afb91_9e28_4b86_90e9_9e9f8a5eefaf);

type SetButtons = unsafe extern "system" fn(*mut c_void, HWND, u32, *const THUMBBUTTON) -> HRESULT;

/// Таблица методов ITaskbarList3 (shobjidl_core.h); ненужные методы — просто место.
#[repr(C)]
struct Vtable {
    query_interface: *const c_void,
    add_ref: *const c_void,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    hr_init: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    // AddTab, DeleteTab, ActivateTab, SetActiveAlt, MarkFullscreenWindow, SetProgressValue, SetProgressState,
    // RegisterTab, UnregisterTab, SetTabOrder, SetTabActive
    skipped: [*const c_void; 11],
    add_buttons: SetButtons,
    update_buttons: SetButtons,
}

struct TaskbarApi(*mut c_void);

impl TaskbarApi {
    fn new() -> Option<Self> {
        let mut ptr = std::ptr::null_mut();
        // SAFETY: COM в потоке окна уже запустил winit; при успехе ptr — ITaskbarList3.
        unsafe {
            let hr = CoCreateInstance(&TaskbarList, std::ptr::null_mut(), CLSCTX_INPROC_SERVER, &IID_ITASKBARLIST3, &mut ptr);
            if hr < 0 || ptr.is_null() {
                return None;
            }
            let api = Self(ptr);
            (((*api.vtable()).hr_init)(ptr) >= 0).then_some(api)
        }
    }

    fn vtable(&self) -> *const Vtable {
        // SAFETY: объект COM начинается с указателя на таблицу методов.
        unsafe { *self.0.cast::<*const Vtable>() }
    }

    fn set_buttons(&self, hwnd: HWND, buttons: &[THUMBBUTTON], add: bool) -> bool {
        // SAFETY: объект жив, пока жив self; срез передаётся с его длиной.
        let hr = unsafe {
            let table = &*self.vtable();
            let call = if add { table.add_buttons } else { table.update_buttons };
            call(self.0, hwnd, buttons.len() as u32, buttons.as_ptr())
        };
        if hr < 0 {
            log::debug!("кнопки на миниатюре (добавить: {add}): {hr:#x}");
        }
        hr >= 0
    }
}

impl Drop for TaskbarApi {
    fn drop(&mut self) {
        // SAFETY: своя ссылка на объект, больше не используется.
        unsafe { ((*self.vtable()).release)(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_match_buttons() {
        for (i, b) in BUTTONS.into_iter().enumerate() {
            assert_eq!(button_by_id(FIRST_ID + i as u32), Some(b));
        }
        assert_eq!(button_by_id(FIRST_ID + 4), None);
        assert_eq!(button_by_id(3), None);
    }

    #[test]
    fn icons_are_drawn_at_any_size() {
        for svg in [HEART, HEART_FILLED, PREVIOUS, PLAY, PAUSE, NEXT] {
            for size in [16, 20, 24, 32] {
                let px = svg_pixels(svg, size, [255; 3]).expect("значок нарисован");
                assert_eq!(px.len(), (size * size * 4) as usize);
                assert!(px.chunks(4).any(|p| p[3] > 200) && px.chunks(4).any(|p| p[3] == 0));
            }
        }
    }

    #[test]
    fn icons_and_tips_follow_the_state() {
        let on = State { has_track: true, playing: true, favorite: true, can_favorite: true };
        let off = State::default();
        assert_eq!((Button::PlayPause.icon(on), Button::PlayPause.icon(off)), (PAUSE, PLAY));
        assert_eq!((Button::Favorite.icon(on), Button::Favorite.icon(off)), (HEART_FILLED, HEART));
        assert_ne!(Button::Favorite.tip(on), Button::Favorite.tip(off));
    }
}
