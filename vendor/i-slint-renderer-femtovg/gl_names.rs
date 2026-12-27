// PATCHED (ZeroDB): новый файл, см. vendor/PATCHES.md
//! Имена текстур и буферов кадра — пачками.
//!
//! `glGen*` возвращает значение, поэтому драйвер, который выполняет команды в своём потоке (NVIDIA),
//! останавливает поток окна, пока не разберёт очередь: около 0,5–1 мс на каждый вызов. Femtovg просит
//! имена по одному, и первый показ экрана с тремя десятками слоёв стоил 40 мс. Здесь функции
//! подменяются на свои: одно ожидание на `BATCH` имён.

use std::cell::RefCell;
use std::ffi::{CStr, c_void};

const BATCH: usize = 64;
const COMPLETE: u32 = 0x8CD5;

type Gen = unsafe extern "system" fn(i32, *mut u32);
type Check = unsafe extern "system" fn(u32) -> u32;

#[derive(Default)]
struct Reserve {
    real: Option<Gen>,
    names: Vec<u32>,
}

struct Context {
    handle: usize,
    /// Текстуры, буферы кадра, буферы трафарета.
    reserves: [Reserve; 3],
    check: Option<Check>,
    checked: bool,
}

thread_local! {
    static CONTEXTS: RefCell<Vec<Context>> = const { RefCell::new(Vec::new()) };
}

#[link(name = "opengl32")]
unsafe extern "system" {
    fn wglGetCurrentContext() -> *mut c_void;
}

fn with_context<T>(f: impl FnOnce(&mut Context) -> T) -> T {
    // SAFETY: без аргументов, только читает состояние потока
    let handle = unsafe { wglGetCurrentContext() } as usize;
    CONTEXTS.with_borrow_mut(|all| {
        let i = all.iter().position(|c| c.handle == handle).unwrap_or_else(|| {
            all.push(Context { handle, reserves: Default::default(), check: None, checked: false });
            all.len() - 1
        });
        f(&mut all[i])
    })
}

/// Создан новый контекст: система могла дать ему номер закрытого.
pub fn reset() {
    // SAFETY: см. `with_context`
    let handle = unsafe { wglGetCurrentContext() } as usize;
    CONTEXTS.with_borrow_mut(|all| all.retain(|c| c.handle != handle));
}

/// Адрес функции OpenGL: свой вместо настоящего там, где драйвер заставлял бы ждать.
pub fn address(name: &CStr, real: impl FnOnce(&CStr) -> *const c_void) -> *const c_void {
    let found = real(name);
    if found.is_null() {
        return found;
    }
    let kind = match name.to_bytes() {
        b"glGenTextures" => 0,
        b"glGenFramebuffers" => 1,
        b"glGenRenderbuffers" => 2,
        b"glCheckFramebufferStatus" => {
            // SAFETY: у функции с этим именем такая подпись
            with_context(|c| c.check = Some(unsafe { std::mem::transmute::<*const c_void, Check>(found) }));
            return check as Check as *const c_void;
        }
        _ => return found,
    };
    // SAFETY: у `glGen*` такая подпись
    with_context(|c| {
        c.reserves[kind].real = Some(unsafe { std::mem::transmute::<*const c_void, Gen>(found) })
    });
    [generate::<0> as Gen, generate::<1>, generate::<2>][kind] as *const c_void
}

unsafe extern "system" fn generate<const KIND: usize>(count: i32, out: *mut u32) {
    let count = usize::try_from(count).unwrap_or(0);
    with_context(|c| {
        let reserve = &mut c.reserves[KIND];
        let Some(real) = reserve.real else { return };
        if reserve.names.len() < count {
            let mut fresh = vec![0u32; count.max(BATCH)];
            // SAFETY: место под столько имён выделено; контекст текущий — его проверяет рендерер
            unsafe { real(fresh.len() as i32, fresh.as_mut_ptr()) };
            reserve.names.append(&mut fresh);
        }
        for i in 0..count {
            // SAFETY: вызывающий дал место под `count` имён
            unsafe { *out.add(i) = reserve.names.pop().unwrap_or(0) };
        }
    });
}

/// Все буферы кадра femtovg одного вида (RGBA8 + трафарет): хватает проверить первый.
unsafe extern "system" fn check(target: u32) -> u32 {
    with_context(|c| match c.check {
        Some(real) if !c.checked => {
            // SAFETY: настоящая функция с теми же аргументами
            let status = unsafe { real(target) };
            c.checked = status == COMPLETE;
            status
        }
        _ => COMPLETE,
    })
}
