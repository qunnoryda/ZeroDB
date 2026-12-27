//! Работа в фоне: значок в трее, закрытие окна без остановки музыки и плеер у значка (ПКМ).
//!
//! Пока главное окно скрыто и плеер у значка закрыт, ядро не шлёт снимки, а обложки
//! освобождаются — как у свёрнутого окна.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use core_model::i18n::tr;
use core_model::UiCommand;
use phono_core::CoreHandle;
use slint::ComponentHandle;
use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};

use crate::tray::{self, Tray, TrayEvent};
use crate::{AppWindow, CoverSync, TrayPlayer, media_controls, with_presenter};

/// Владелец следующего создаваемого окна — плеера у значка (окно с владельцем не попадает на
/// панель задач, см. `main`). 0 — обычное окно.
static TRAY_WINDOW_OWNER: AtomicIsize = AtomicIsize::new(0);

/// Владелец для создаваемого окна, если это плеер у значка (берётся один раз).
pub fn take_tray_window_owner() -> Option<isize> {
    Some(TRAY_WINDOW_OWNER.swap(0, Ordering::Relaxed)).filter(|h| *h != 0)
}
/// Размер плеера у значка, логические пиксели (как в tray.slint).
const POPUP_SIZE: (f32, f32) = (320.0, 164.0);
/// Отступ плеера от края рабочей области и от значка, логические пиксели.
const POPUP_GAP: f32 = 12.0;
/// Щелчок по значку сразу после закрытия плеера (он закрылся, потеряв фокус от этого же
/// щелчка) не открывает его снова — значок работает как переключатель.
const REOPEN_GUARD: Duration = Duration::from_millis(300);

pub struct Background {
    ui: slint::Weak<AppWindow>,
    popup: TrayPlayer,
    core: CoreHandle,
    tray: RefCell<Option<Tray>>,
    main_hidden: Cell<bool>,
    popup_open: Cell<bool>,
    popup_closed_at: Cell<Option<Instant>>,
    notified: Cell<bool>,
    sync_timer: slint::Timer,
    tip_timer: slint::Timer,
    tip: RefCell<String>,
    cover_key: Rc<RefCell<Option<(i32, i32)>>>,
}

impl Background {
    /// Создаёт значок и плеер. `None` — значок не создан (тогда закрытие окна завершает программу).
    pub fn install(ui: &AppWindow, core: CoreHandle, instance_key: &str) -> Option<Rc<Self>> {
        if let Some(owner) = tray::popup_owner() {
            TRAY_WINDOW_OWNER.store(owner as isize, Ordering::Relaxed);
        }
        let popup = match TrayPlayer::new() {
            Ok(p) => p,
            Err(e) => {
                log::warn!("плеер у значка не создан: {e}");
                return None;
            }
        };
        let bg = Rc::new(Self {
            ui: ui.as_weak(),
            popup,
            core,
            tray: RefCell::new(None),
            main_hidden: Cell::new(false),
            popup_open: Cell::new(false),
            popup_closed_at: Cell::new(None),
            notified: Cell::new(false),
            sync_timer: slint::Timer::default(),
            tip_timer: slint::Timer::default(),
            tip: RefCell::new(String::new()),
            cover_key: Rc::new(RefCell::new(None)),
        });
        let weak = Rc::downgrade(&bg);
        let tray = Tray::new("ZeroDB", instance_key, move |event| {
            let Some(bg) = weak.upgrade() else { return };
            match event {
                TrayEvent::Activate => {
                    bg.hide_popup();
                    bg.show_main();
                }
                TrayEvent::Menu { x, y } => bg.toggle_popup((x, y)),
            }
        });
        match tray {
            Ok(t) => *bg.tray.borrow_mut() = Some(t),
            Err(e) => {
                log::warn!("значок в трее не создан: {e}");
                return None;
            }
        }
        bg.wire_popup();
        bg.wire_close(ui);
        let weak = Rc::downgrade(&bg);
        bg.tip_timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), move || {
            if let Some(bg) = weak.upgrade() {
                bg.update_tip();
            }
        });
        Some(bg)
    }

    fn wire_close(self: &Rc<Self>, ui: &AppWindow) {
        let weak = Rc::downgrade(self);
        ui.window().on_close_requested(move || {
            if let Some(bg) = weak.upgrade() {
                bg.main_closed();
            }
            slint::CloseRequestResponse::HideWindow
        });
    }

    fn wire_popup(self: &Rc<Self>) {
        let p = &self.popup;
        let ui = self.ui.clone();
        let call = move |f: fn(&AppWindow)| {
            let ui = ui.clone();
            move || {
                if let Some(ui) = ui.upgrade() {
                    f(&ui);
                }
            }
        };
        p.on_toggle_play(call(|ui| ui.invoke_toggle_play()));
        p.on_next(call(|ui| ui.invoke_next()));
        p.on_previous(call(|ui| ui.invoke_previous()));
        p.on_toggle_mute(call(|ui| ui.invoke_toggle_mute()));
        p.on_toggle_shuffle(call(|ui| ui.invoke_toggle_shuffle()));
        p.on_cycle_repeat(call(|ui| ui.invoke_cycle_repeat()));
        let ui = self.ui.clone();
        p.on_seek(move |ms| {
            if let Some(ui) = ui.upgrade() {
                ui.invoke_seek(ms);
            }
        });
        let ui = self.ui.clone();
        p.on_set_volume(move |v| {
            if let Some(ui) = ui.upgrade() {
                ui.invoke_set_volume(v);
            }
        });
        let weak = Rc::downgrade(self);
        p.on_open_main(move || {
            if let Some(bg) = weak.upgrade() {
                bg.hide_popup();
                bg.show_main();
            }
        });
        p.on_quit(|| {
            let _ = slint::quit_event_loop();
        });
        // Щелчок мимо плеера: окно теряет фокус и закрывается.
        let weak = Rc::downgrade(self);
        p.window().on_winit_window_event(move |_, event| {
            if matches!(event, WindowEvent::Focused(false)) {
                let weak = weak.clone();
                slint::Timer::single_shot(Duration::ZERO, move || {
                    if let Some(bg) = weak.upgrade() {
                        bg.hide_popup();
                    }
                });
            }
            EventResult::Propagate
        });
    }

    /// Главное окно закрыто крестиком: музыка продолжает играть, программа остаётся в трее.
    fn main_closed(self: &Rc<Self>) {
        self.main_hidden.set(true);
        let weak = Rc::downgrade(self);
        crate::memory::trim_later(move || weak.upgrade().is_some_and(|bg| bg.main_hidden.get()));
        if !self.popup_open.get() {
            self.go_quiet();
        }
        if !self.notified.replace(true)
            && let Some(t) = self.tray.borrow().as_ref()
        {
            t.notify(
                &tr("ZeroDB работает в фоне"),
                &tr("Музыка продолжает играть. Щелчок по значку — открыть окно, правая кнопка — плеер, «Выйти» — в меню «⋯»."),
            );
        }
    }

    pub fn show_main(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let was_hidden = self.main_hidden.replace(false);
        if was_hidden {
            if let Err(e) = ui.show() {
                log::warn!("окно не показано: {e}");
                return;
            }
            if !self.popup_open.get() {
                self.wake();
            }
        }
        let w = ui.window();
        if w.is_minimized() {
            w.set_minimized(false);
        }
        crate::force_full_repaint(&self.ui);
        if let Some(hwnd) = media_controls::hwnd(w) {
            tray::bring_to_front(hwnd);
        }
    }

    fn toggle_popup(&self, click: (i32, i32)) {
        if self.popup_open.get() {
            self.hide_popup();
            return;
        }
        if self.popup_closed_at.get().is_some_and(|t| t.elapsed() < REOPEN_GUARD) {
            return;
        }
        self.show_popup(click);
    }

    fn show_popup(&self, click: (i32, i32)) {
        self.sync();
        let click = if click == (0, 0) { tray::cursor_pos() } else { click };
        let (work, scale) = tray::work_area_at(click.0, click.1);
        let size = ((POPUP_SIZE.0 * scale).round() as i32, (POPUP_SIZE.1 * scale).round() as i32);
        let (x, y) = tray::popup_origin(click, size, &work, (POPUP_GAP * scale).round() as i32);
        self.popup.set_menu_open(false);
        self.popup.window().set_position(slint::PhysicalPosition::new(x, y));
        if let Err(e) = self.popup.show() {
            log::warn!("плеер у значка не показан: {e}");
            return;
        }
        self.popup.invoke_appear();
        self.popup_open.set(true);
        if self.main_hidden.get() {
            self.wake();
        }
        if let Some(hwnd) = media_controls::hwnd(self.popup.window()) {
            tray::round_corners(hwnd);
            tray::bring_to_front(hwnd);
        }
        let popup = self.popup.as_weak();
        let ui = self.ui.clone();
        let cover_key = self.cover_key.clone();
        self.sync_timer.start(slint::TimerMode::Repeated, Duration::from_millis(200), move || {
            if let (Some(popup), Some(ui)) = (popup.upgrade(), ui.upgrade()) {
                copy_state(&ui, &popup, &mut cover_key.borrow_mut());
            }
        });
    }

    fn hide_popup(&self) {
        if !self.popup_open.replace(false) {
            return;
        }
        self.sync_timer.stop();
        self.popup.set_menu_open(false);
        let _ = self.popup.hide();
        self.popup_closed_at.set(Some(Instant::now()));
        if self.main_hidden.get() {
            self.go_quiet();
        }
    }

    fn sync(&self) {
        if let Some(ui) = self.ui.upgrade() {
            copy_state(&ui, &self.popup, &mut self.cover_key.borrow_mut());
        }
    }

    /// Никто не смотрит: ядро не шлёт снимки, обложки освобождаются.
    fn go_quiet(&self) {
        self.core.send(UiCommand::SetWindowState { visible: false, minimized: false });
        with_presenter(|p| p.release_artwork());
    }

    /// Окно или плеер снова на экране: свежий снимок и обложки.
    fn wake(&self) {
        self.core.send(UiCommand::RequestFreshSnapshot);
        with_presenter(|p| p.restore_artwork());
    }

    fn update_tip(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let tip = tip_text(ui.get_has_track(), &ui.get_now_title(), &ui.get_now_artist());
        if *self.tip.borrow() != tip {
            if let Some(t) = self.tray.borrow_mut().as_mut() {
                t.set_tip(&tip);
            }
            *self.tip.borrow_mut() = tip;
        }
    }
}

/// Подсказка значка: «ZeroDB», а при треке — «Название — Исполнитель».
fn tip_text(has_track: bool, title: &str, artist: &str) -> String {
    if !has_track || title.is_empty() {
        return "ZeroDB".into();
    }
    if artist.is_empty() { format!("{title} · ZeroDB") } else { format!("{title} — {artist}") }
}

/// Обновляет свойство окна трея только при изменении значения (иначе лишние уведомления в Slint).
fn set_if_changed<T: PartialEq>(current: T, next: T, set: impl FnOnce(T)) {
    if current != next {
        set(next);
    }
}

fn copy_state(ui: &AppWindow, p: &TrayPlayer, last_cover_key: &mut Option<(i32, i32)>) {
    set_if_changed(p.get_theme_mode(), ui.get_theme_mode(), |v| p.set_theme_mode(v));
    set_if_changed(p.get_has_track(), ui.get_has_track(), |v| p.set_has_track(v));
    set_if_changed(p.get_is_playing(), ui.get_is_playing(), |v| p.set_is_playing(v));
    set_if_changed(p.get_now_title(), ui.get_now_title(), |v| p.set_now_title(v));
    set_if_changed(p.get_now_artist(), ui.get_now_artist(), |v| p.set_now_artist(v));
    // У обложки нет публичного ключа в Presenter; ориентируемся на id трека и эпоху обложек.
    let has_cover = ui.get_now_has_cover();
    let cover_key = has_cover.then(|| (ui.get_now_recording_id(), ui.global::<CoverSync>().get_epoch()));
    if *last_cover_key != cover_key {
        p.set_now_cover(if has_cover { ui.get_now_cover() } else { slint::Image::default() });
        *last_cover_key = cover_key;
    }
    set_if_changed(p.get_now_has_cover(), has_cover, |v| p.set_now_has_cover(v));
    set_if_changed(p.get_position_ms(), ui.get_position_ms(), |v| p.set_position_ms(v));
    set_if_changed(p.get_duration_ms(), ui.get_duration_ms(), |v| p.set_duration_ms(v));
    set_if_changed(p.get_volume(), ui.get_volume(), |v| p.set_volume(v));
    set_if_changed(p.get_muted(), ui.get_muted(), |v| p.set_muted(v));
    set_if_changed(p.get_shuffle(), ui.get_shuffle(), |v| p.set_shuffle(v));
    set_if_changed(p.get_repeat_mode(), ui.get_repeat_mode(), |v| p.set_repeat_mode(v));
    set_if_changed(p.get_wait_text(), ui.get_wait_text(), |v| p.set_wait_text(v));
    set_if_changed(p.get_waiting(), ui.get_wait_pending(), |v| p.set_waiting(v));
}

#[cfg(test)]
mod tests {
    use super::tip_text;

    #[test]
    fn tip_shows_track() {
        assert_eq!(tip_text(false, "x", "y"), "ZeroDB");
        assert_eq!(tip_text(true, "Песня", "Группа"), "Песня — Группа");
        assert_eq!(tip_text(true, "Песня", ""), "Песня · ZeroDB");
    }
}
