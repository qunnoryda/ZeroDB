// PATCHED (ZeroDB): размытие «того, что под элементом» — приложение считает его посреди кадра,
// а рисует сам femtovg: так работают скругления, обрезка и прозрачность слоёв.

use std::cell::RefCell;
use std::num::NonZeroU32;

/// Ширина картинки-метки. Высота метки = 1 + радиус скругления (в логических пикселях).
pub const BACKDROP_MARKER_WIDTH: u32 = 4093;

/// Прямоугольник под стеклом на экране: физические пиксели, начало координат — слева сверху.
#[derive(Clone, Copy, Debug)]
pub struct BackdropRegion {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub surface_width: u32,
    pub surface_height: u32,
}

/// Готовая размытая картинка: GL-текстура (строка 0 — снизу) и место на экране, которое она покрывает.
#[derive(Clone, Copy, Debug)]
pub struct BackdropImage {
    pub texture: NonZeroU32,
    pub texture_width: u32,
    pub texture_height: u32,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

type Hook = Box<dyn FnMut(&BackdropRegion) -> Option<BackdropImage>>;

thread_local! {
    static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
}

/// Ставит обработчик для потока окна. GL-контекст во время вызова текущий; всё, что под стеклом,
/// уже выведено в экранный буфер.
pub fn set_backdrop_hook(hook: impl FnMut(&BackdropRegion) -> Option<BackdropImage> + 'static) {
    HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
}

pub(crate) fn has_hook() -> bool {
    HOOK.with(|h| h.borrow().is_some())
}

pub(crate) fn run_hook(region: &BackdropRegion) -> Option<BackdropImage> {
    HOOK.with(|h| h.borrow_mut().as_mut().and_then(|hook| hook(region)))
}
