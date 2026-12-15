//! «Матовое стекло» под меню и окнами: снимок окна → размытие → глобальное `Frost` в Slint.
//!
//! Элемент `Glass` при появлении вызывает `Frost.capture()`. Снимок делаем не сразу, а на следующем
//! шаге цикла событий: внутри `init` идёт построение дерева, рисовать в этот момент нельзя. Сам
//! появляющийся элемент в этот момент ещё прозрачен (проявляется через кадр), в снимок он не попадает.
//! Готовый кадр публикуется с новым `Frost.serial`; ждущие стёкла забирают его себе.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::ComponentHandle;

use crate::{AppWindow, Frost};

/// Подключает обработчик `Frost.capture()`.
pub fn install(ui: &AppWindow) {
    let weak = ui.as_weak();
    // несколько стеклянных элементов, появившихся в одном кадре, — один снимок
    let pending = Rc::new(Cell::new(false));
    ui.global::<Frost>().on_capture(move || {
        if pending.replace(true) {
            return;
        }
        let weak = weak.clone();
        let pending = pending.clone();
        slint::Timer::single_shot(Duration::ZERO, move || {
            pending.set(false);
            if let Some(ui) = weak.upgrade() {
                capture(&ui);
            }
        });
    });
}

fn capture(ui: &AppWindow) {
    let started = Instant::now();
    let frost = ui.global::<Frost>();
    let shot = ui.window().take_snapshot();
    // снимок рисует сцену в свой буфер; окно перерисуем как обычно
    ui.window().request_redraw();
    let buf = match shot {
        Ok(buf) => buf,
        Err(e) => {
            log::warn!("frost: снимок окна не удался: {e}");
            return;
        }
    };
    let Some(img) = crate::backdrop::frosted_frame(&buf) else {
        return;
    };
    let scale = ui.window().scale_factor().max(0.1);
    frost.set_win_w(buf.width() as f32 / scale);
    frost.set_win_h(buf.height() as f32 / scale);
    frost.set_snap(img);
    frost.set_serial(frost.get_serial().wrapping_add(1));
    log::debug!("frost: снимок {}×{} за {:?}", buf.width(), buf.height(), started.elapsed());
}
