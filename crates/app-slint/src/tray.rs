//! Значок в области уведомлений Windows (Shell_NotifyIcon) без сторонних библиотек.
//!
//! Скрытое окно-приёмник получает сообщения значка в UI-потоке (цикл событий winit разбирает
//! все сообщения потока). Обработчик вызывается через очередь Slint, а не прямо из оконной
//! процедуры: так действия с окнами Slint не выполняются внутри обработки сообщения winit.

use std::cell::{Cell, RefCell};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_NOSOUND, NIIF_USER, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NIM_SETVERSION, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, DestroyWindow, FindWindowW, GetCursorPos, PostMessageW, GetSystemMetrics, IMAGE_ICON, LR_DEFAULTCOLOR,
    LoadImageW, RegisterClassW, RegisterWindowMessageW, SM_CXSMICON, SM_CYSMICON, SetForegroundWindow, WM_APP,
    WM_CONTEXTMENU, WM_LBUTTONDBLCLK, WM_USER, WNDCLASSW, WS_OVERLAPPED, SendMessageW, WM_COPYDATA,
};
use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;

/// Ставит окну значки из ресурсов exe — для каждого размера свой кадр `icon.ico`
/// (на 16 px — отдельный чёткий рисунок). Иначе Windows сама ужимает картинку 256 px,
/// которую окну отдаёт Slint, и на панели задач получается мутное пятно.
pub fn set_window_icons(hwnd: *mut std::ffi::c_void) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GCLP_HICON, GCLP_HICONSM, ICON_BIG, ICON_SMALL, SM_CXICON, SM_CYICON, SetClassLongPtrW, WM_SETICON,
    };
    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        for (kind, cx, cy) in [(ICON_SMALL, SM_CXSMICON, SM_CYSMICON), (ICON_BIG, SM_CXICON, SM_CYICON)] {
            let icon = LoadImageW(
                hinstance,
                ICON_RESOURCE as usize as *const u16,
                IMAGE_ICON,
                GetSystemMetrics(cx),
                GetSystemMetrics(cy),
                LR_DEFAULTCOLOR,
            );
            if !icon.is_null() {
                SendMessageW(hwnd as HWND, WM_SETICON, kind as WPARAM, icon as LPARAM);
                // и классу окна: окну без рамки (Liquid Glass) панель задач берёт значок класса,
                // а без него — значок exe из кеша Windows, где может остаться прежняя иконка
                let slot = if kind == ICON_SMALL { GCLP_HICONSM } else { GCLP_HICON };
                SetClassLongPtrW(hwnd as HWND, slot, icon as isize);
            }
        }
    }
}

/// Сообщение значка окну-приёмнику.
const WM_TRAY: u32 = WM_APP + 1;
/// Просьба второго запуска показать окно уже работающей копии.
const WM_SHOW_MAIN: u32 = WM_APP + 2;
/// Класс окна-приёмника; заголовок — ключ копии (папка данных), см. [`receiver_title`].
const RECEIVER_CLASS: &str = "ZeroDBTrayReceiver";
/// Левый щелчок по значку (NOTIFYICON_VERSION_4).
const NIN_SELECT: u32 = WM_USER;
/// Enter / пробел на значке, выбранном с клавиатуры.
const NIN_KEYSELECT: u32 = WM_USER + 1;
/// Метка WM_COPYDATA со списком путей от второго запуска («ZD»).
const COPYDATA_PATHS: usize = 0x5A44;
/// Предел размера данных WM_COPYDATA (байты): длиннее — не читаем. 1 МиБ — тысячи путей
/// (открытие большой папки из Проводника), но не произвольный объём от чужого процесса.
const COPYDATA_MAX_BYTES: usize = 1024 * 1024;
/// Номер значка приложения в ресурсах exe (assets/app-icon/app.rc).
const ICON_RESOURCE: u16 = 1;

/// Событие значка; координаты — физические пиксели экрана.
#[derive(Clone, Copy, Debug)]
pub enum TrayEvent {
    /// Левый щелчок или выбор с клавиатуры.
    Activate,
    /// Правый щелчок (контекстное меню) в точке `(x, y)`.
    Menu { x: i32, y: i32 },
}

type Handler = Box<dyn Fn(TrayEvent)>;
/// Получатель путей от второго запуска.
type OpenHandler = fn(Vec<String>);

thread_local! {
    /// Пути, которые второй запуск передал этой копии (Проводник → «Открыть с помощью»).
    static OPEN_HANDLER: Cell<Option<OpenHandler>> = const { Cell::new(None) };
    static HANDLER: RefCell<Option<Handler>> = const { RefCell::new(None) };
    /// Данные значка — чтобы вернуть его после перезапуска Проводника («TaskbarCreated»).
    static ICON_DATA: Cell<Option<NOTIFYICONDATAW>> = const { Cell::new(None) };
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Копирует строку в поле фиксированной длины с нулём на конце (обрезая лишнее).
fn fill(dst: &mut [u16], s: &str) {
    let max = dst.len().saturating_sub(1);
    let mut n = 0;
    for (d, c) in dst.iter_mut().zip(s.encode_utf16().take(max)) {
        *d = c;
        n += 1;
    }
    dst[n..].iter_mut().for_each(|d| *d = 0);
}

/// Значок в трее. Удаляется при уничтожении.
pub struct Tray {
    hwnd: HWND,
    data: NOTIFYICONDATAW,
}

impl Tray {
    /// Создаёт значок с подсказкой `tip`. `handler` вызывается в UI-потоке.
    /// `instance_key` отличает копии с разными папками данных (см. [`signal_running_instance`]).
    pub fn new(tip: &str, instance_key: &str, handler: impl Fn(TrayEvent) + 'static) -> anyhow::Result<Self> {
        unsafe {
            let hinstance = GetModuleHandleW(std::ptr::null());
            let class = wide(RECEIVER_CLASS);
            let title = wide(&receiver_title(instance_key));
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: hinstance,
                lpszClassName: class.as_ptr(),
                ..std::mem::zeroed()
            };
            // Повторная регистрация (второй значок) вернёт 0 — окно всё равно создаётся.
            RegisterClassW(&wc);
            // Обычное скрытое окно, а не «только для сообщений»: широковещательное
            // «TaskbarCreated» доходит лишь до окон верхнего уровня.
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinstance,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                anyhow::bail!("окно значка в трее не создано");
            }
            TASKBAR_CREATED.with(|m| m.set(RegisterWindowMessageW(wide("TaskbarCreated").as_ptr())));

            let icon = LoadImageW(
                hinstance,
                ICON_RESOURCE as usize as *const u16,
                IMAGE_ICON,
                GetSystemMetrics(SM_CXSMICON),
                GetSystemMetrics(SM_CYSMICON),
                LR_DEFAULTCOLOR,
            );
            let mut data: NOTIFYICONDATAW = std::mem::zeroed();
            data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            data.hWnd = hwnd;
            data.uID = 1;
            data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
            data.uCallbackMessage = WM_TRAY;
            data.hIcon = icon;
            fill(&mut data.szTip, tip);
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            HANDLER.with(|h| *h.borrow_mut() = Some(Box::new(handler)));
            if !add_icon(&data) {
                DestroyWindow(hwnd);
                HANDLER.with(|h| h.borrow_mut().take());
                anyhow::bail!("Shell_NotifyIcon(NIM_ADD) не сработал");
            }
            ICON_DATA.with(|d| d.set(Some(data)));
            Ok(Self { hwnd, data })
        }
    }

    /// Подсказка при наведении (до 127 символов).
    pub fn set_tip(&mut self, tip: &str) {
        fill(&mut self.data.szTip, tip);
        self.data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &self.data) };
        ICON_DATA.with(|d| d.set(Some(self.data)));
    }

    /// Всплывающее уведомление у значка (без звука).
    pub fn notify(&self, title: &str, text: &str) {
        let mut data = self.data;
        data.uFlags = NIF_INFO;
        fill(&mut data.szInfoTitle, title);
        fill(&mut data.szInfo, text);
        data.dwInfoFlags = NIIF_USER | NIIF_NOSOUND;
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &self.data);
            DestroyWindow(self.hwnd);
        }
        ICON_DATA.with(|d| d.set(None));
        HANDLER.with(|h| h.borrow_mut().take());
    }
}

/// Добавляет значок и ставит ему версию 4 (новые коды событий). Если версия не встала, значок
/// убираем: иначе он остался бы в трее, а окно, которому он отвечает, уже уничтожено.
unsafe fn add_icon(data: &NOTIFYICONDATAW) -> bool {
    unsafe {
        if Shell_NotifyIconW(NIM_ADD, data) == 0 {
            return false;
        }
        if Shell_NotifyIconW(NIM_SETVERSION, data) == 0 {
            Shell_NotifyIconW(NIM_DELETE, data);
            return false;
        }
        true
    }
}

/// Кто получает пути от второго запуска.
pub fn set_open_handler(f: OpenHandler) {
    OPEN_HANDLER.with(|h| h.set(Some(f)));
}

/// Разбор данных WM_COPYDATA: UTF-16LE, пути через перевод строки. `None` — данные некорректны
/// (пустые, нечётная длина, больше предела).
fn parse_paths(bytes: &[u8]) -> Option<Vec<String>> {
    if bytes.is_empty() || bytes.len() % 2 != 0 || bytes.len() > COPYDATA_MAX_BYTES {
        return None;
    }
    let units: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    Some(String::from_utf16_lossy(&units).split('\n').filter(|s| !s.is_empty()).map(str::to_owned).collect())
}

/// Пути из WM_COPYDATA. Любой процесс может прислать это сообщение, поэтому каждое поле проверяется.
unsafe fn copydata_paths(lparam: LPARAM) -> Option<Vec<String>> {
    if lparam == 0 {
        return None;
    }
    unsafe {
        // структура из чужого процесса может лежать не по выравниванию
        let data = std::ptr::read_unaligned(lparam as *const COPYDATASTRUCT);
        if data.dwData != COPYDATA_PATHS || data.lpData.is_null() {
            return None;
        }
        let len = data.cbData as usize;
        if len > COPYDATA_MAX_BYTES {
            return None;
        }
        let bytes = std::slice::from_raw_parts(data.lpData as *const u8, len);
        parse_paths(bytes)
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_COPYDATA {
        let Some(paths) = (unsafe { copydata_paths(lparam) }) else {
            return 0;
        };
        if let Some(f) = OPEN_HANDLER.with(Cell::get) {
            let _ = slint::invoke_from_event_loop(move || f(paths));
        }
        return 1;
    }
    if msg == WM_SHOW_MAIN {
        let _ = slint::invoke_from_event_loop(|| {
            HANDLER.with(|h| {
                if let Some(h) = h.borrow().as_ref() {
                    h(TrayEvent::Activate);
                }
            });
        });
        return 0;
    }
    if msg == WM_TRAY {
        // NOTIFYICON_VERSION_4: событие — младшее слово lParam, точка — wParam (x, y со знаком).
        let event = match (lparam as u32) & 0xFFFF {
            NIN_SELECT | NIN_KEYSELECT | WM_LBUTTONDBLCLK => Some(TrayEvent::Activate),
            WM_CONTEXTMENU => Some(TrayEvent::Menu {
                x: (wparam & 0xFFFF) as u16 as i16 as i32,
                y: ((wparam >> 16) & 0xFFFF) as u16 as i16 as i32,
            }),
            _ => None,
        };
        if let Some(event) = event {
            let _ = slint::invoke_from_event_loop(move || {
                HANDLER.with(|h| {
                    if let Some(h) = h.borrow().as_ref() {
                        h(event);
                    }
                });
            });
        }
        return 0;
    }
    if msg != 0 && msg == TASKBAR_CREATED.with(Cell::get) {
        if let Some(data) = ICON_DATA.with(Cell::get) {
            unsafe { add_icon(&data) };
        }
        return 0;
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn receiver_title(instance_key: &str) -> String {
    format!("ZeroDB:{instance_key}")
}

/// Если копия с той же папкой данных уже работает (возможно, свёрнута в трей), просит её
/// показать окно (и открыть `paths`) и возвращает `true` — тогда второй запуск должен завершиться.
pub fn signal_running_instance(instance_key: &str, paths: &[String]) -> bool {
    let class = wide(RECEIVER_CLASS);
    let title = wide(&receiver_title(instance_key));
    unsafe {
        let hwnd = FindWindowW(class.as_ptr(), title.as_ptr());
        if hwnd.is_null() {
            return false;
        }
        // Файлы из Проводника: передаём пути той копии (SendMessage ждёт, пока она их примет).
        if !paths.is_empty() {
            let mut units: Vec<u16> = paths.join("\n").encode_utf16().collect();
            let data = COPYDATASTRUCT {
                dwData: COPYDATA_PATHS,
                cbData: (units.len() * 2) as u32,
                lpData: units.as_mut_ptr().cast(),
            };
            SendMessageW(hwnd, WM_COPYDATA, 0, &data as *const COPYDATASTRUCT as LPARAM);
        }
        // Разрешаем той копии вывести окно на передний план (запуск ярлыком даёт это право нам).
        AllowSetForegroundWindow(ASFW_ANY);
        PostMessageW(hwnd, WM_SHOW_MAIN, 0, 0) != 0
    }
}

/// Рабочая область монитора с точкой `(x, y)` и его масштаб (1.0 = 96 dpi).
pub fn work_area_at(x: i32, y: i32) -> (RECT, f32) {
    unsafe {
        let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        GetMonitorInfoW(monitor, &mut info);
        let (mut dx, mut dy) = (96u32, 96u32);
        let scale = if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) == 0 {
            dx as f32 / 96.0
        } else {
            1.0
        };
        (info.rcWork, scale)
    }
}

/// Положение курсора (физические пиксели).
pub fn cursor_pos() -> (i32, i32) {
    let mut p = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut p) };
    (p.x, p.y)
}

/// Левый верхний угол окна `w×h` (физические пиксели) у точки щелчка по значку: над панелью
/// задач (или под ней, если она сверху), в пределах рабочей области, с отступом `gap`.
pub fn popup_origin(click: (i32, i32), size: (i32, i32), work: &RECT, gap: i32) -> (i32, i32) {
    let (cx, cy) = click;
    let (w, h) = size;
    let clamp = |v: i32, lo: i32, hi: i32| v.max(lo).min(hi.max(lo));
    let x = clamp(cx - w / 2, work.left + gap, work.right - w - gap);
    let y = if cy >= work.bottom {
        work.bottom - h - gap
    } else if cy < work.top {
        work.top + gap
    } else {
        clamp(cy - h - gap, work.top + gap, work.bottom - h - gap)
    };
    let x = if cx >= work.right {
        work.right - w - gap
    } else if cx < work.left {
        work.left + gap
    } else {
        x
    };
    (x, y)
}

/// Скруглённые углы окна без рамки (Windows 11; на Windows 10 вызов ничего не меняет).
pub fn round_corners(hwnd: *mut std::ffi::c_void) {
    let pref = DWMWCP_ROUND;
    unsafe {
        DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE as u32, (&raw const pref).cast(), size_of_val(&pref) as u32)
    };
}

/// Скрытое окно-владелец для плеера у значка: у окна с владельцем нет кнопки на панели задач.
/// Создаётся один раз; `None` — не удалось.
pub fn popup_owner() -> Option<HWND> {
    thread_local! {
        static OWNER: Cell<HWND> = const { Cell::new(std::ptr::null_mut()) };
    }
    let existing = OWNER.with(Cell::get);
    if !existing.is_null() {
        return Some(existing);
    }
    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let class = wide("ZeroDBPopupOwner");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(DefWindowProcW),
            hInstance: hinstance,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            class.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return None;
        }
        OWNER.with(|o| o.set(hwnd));
        Some(hwnd)
    }
}

/// Делает окно активным (иначе оно не получит фокус и не закроется по щелчку мимо).
pub fn bring_to_front(hwnd: *mut std::ffi::c_void) {
    unsafe { SetForegroundWindow(hwnd) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn work() -> RECT {
        RECT { left: 0, top: 0, right: 1920, bottom: 1040 }
    }

    #[test]
    fn popup_sits_above_bottom_taskbar() {
        // щелчок по значку на панели задач снизу (y ниже рабочей области)
        assert_eq!(popup_origin((1700, 1060), (320, 164), &work(), 12), (1540, 864));
        // у правого края окно не вылезает за экран
        assert_eq!(popup_origin((1900, 1060), (320, 164), &work(), 12), (1588, 864));
        assert_eq!(popup_origin((1500, 1060), (320, 164), &work(), 12), (1340, 864));
    }

    #[test]
    fn popup_below_top_taskbar_and_next_to_side_taskbar() {
        let top = RECT { left: 0, top: 40, right: 1920, bottom: 1080 };
        assert_eq!(popup_origin((300, 20), (320, 164), &top, 12), (140, 52));
        let right = RECT { left: 0, top: 0, right: 1860, bottom: 1080 };
        assert_eq!(popup_origin((1890, 900), (320, 164), &right, 12), (1860 - 320 - 12, 900 - 164 - 12));
    }

    #[test]
    fn tip_is_truncated_with_terminator() {
        let mut buf = [1u16; 8];
        fill(&mut buf, "очень длинная подсказка");
        assert_eq!(buf[7], 0);
        assert_eq!(String::from_utf16_lossy(&buf[..7]), "очень д");
        fill(&mut buf, "ab");
        assert_eq!(&buf[..3], &[b'a' as u16, b'b' as u16, 0]);
    }

    /// Байты UTF-16LE, как их отправляет `signal_running_instance`.
    fn utf16_bytes(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    #[test]
    fn copydata_paths_parsed_from_utf16() {
        let bytes = utf16_bytes("C:\\a.mp3\nD:\\b.flac\n");
        assert_eq!(parse_paths(&bytes), Some(vec!["C:\\a.mp3".to_owned(), "D:\\b.flac".to_owned()]));
    }

    #[test]
    fn copydata_rejects_bad_sizes() {
        // пусто, нечётная длина (обрезанный UTF-16) и больше предела — не читаем
        assert_eq!(parse_paths(&[]), None);
        assert_eq!(parse_paths(&[0x41, 0x00, 0x42]), None);
        let big = vec![0x41u8; COPYDATA_MAX_BYTES + 2];
        assert_eq!(parse_paths(&big), None);
    }

    #[test]
    fn copydata_null_lparam_is_ignored() {
        assert_eq!(unsafe { copydata_paths(0) }, None);
    }
}
