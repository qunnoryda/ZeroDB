//! Предел частоты кадров анимаций («Настройки → Оформление → Частота кадров анимаций») и замер плавности.
//!
//! Когда рисовать, решает метроном в `vendor/i-slint-backend-winit` (`frame_throttle/vblank.rs`): кадры идут
//! по обновлениям того монитора, на котором окно, и часы анимаций двигаются вместе с кадром. Здесь — только
//! настройка: предел, выше которого кадры не нужны.
//!
//! Значение (30–240) хранится в `fps.txt` папки данных, только на этом устройстве. Режим «как у
//! основного монитора» записывается как `monitor:120` (число — положение ползунка на случай выключения).
//!
//! Замер: `RUST_LOG=phonotheque::frames=debug` — строка на каждую анимацию.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use i_slint_backend_winit::{FrameInfo, set_frame_rate_limit};
use i_slint_renderer_femtovg::{FrameParts, last_frame_parts};
use slint::ComponentHandle;
use slint::winit_030::WinitWindowAccessor;

use crate::AppWindow;

pub const MIN_FPS: i32 = 30;
pub const MAX_FPS: i32 = 240;
pub const DEFAULT_FPS: i32 = 120;
const LOG_TARGET: &str = "phonotheque::frames";

/// Настройка из `fps.txt`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setting {
    /// Предел с ползунка.
    pub fps: i32,
    /// Брать частоту основного монитора вместо ползунка.
    pub match_monitor: bool,
}

impl Setting {
    /// Без файла или с мусором — значения по умолчанию.
    pub fn parse(value: &str) -> Self {
        let value = value.trim();
        let (match_monitor, number) = match value.strip_prefix("monitor") {
            Some(rest) => (true, rest.trim_start_matches(':')),
            None => (false, value),
        };
        let fps = number.parse::<i32>().map(|v| v.clamp(MIN_FPS, MAX_FPS)).unwrap_or(DEFAULT_FPS);
        Self { fps, match_monitor }
    }

    fn to_text(self) -> String {
        if self.match_monitor { format!("monitor:{}", self.fps) } else { self.fps.to_string() }
    }

    /// Предел для метронома: 0 — сколько показывает монитор.
    fn limit(self) -> u32 {
        if self.match_monitor { 0 } else { self.fps as u32 }
    }
}

/// Частота основного монитора — для подписи в настройках.
pub struct MonitorRate {
    ui: slint::Weak<AppWindow>,
    hz: Cell<i32>,
}

impl MonitorRate {
    /// Перечитывает частоту (окно уже должно быть создано). Вызывается, когда окно получает фокус:
    /// пользователь мог сменить частоту в настройках Windows.
    pub fn update(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let millihertz = ui
            .window()
            .with_winit_window(|w| w.primary_monitor().and_then(|m| m.refresh_rate_millihertz()))
            .flatten();
        let Some(millihertz) = millihertz else { return };
        // 143 981 мГц — это 144 Гц
        let hz = ((millihertz + 500) / 1000) as i32;
        if self.hz.replace(hz) != hz {
            ui.set_monitor_hz(hz);
        }
    }
}

/// Читает `fps.txt`, ставит значения в настройки и сохраняет их при изменении.
pub fn install(ui: &AppWindow, file: PathBuf) -> Rc<MonitorRate> {
    let setting = Setting::parse(&std::fs::read_to_string(&file).unwrap_or_default());
    ui.set_frame_rate(setting.fps);
    ui.set_frame_rate_match(setting.match_monitor);
    set_frame_rate_limit(setting.limit());
    let current = Rc::new(Cell::new(setting));
    let change = Rc::new(move |change: &dyn Fn(Setting) -> Setting| {
        let setting = change(current.get());
        current.set(setting);
        set_frame_rate_limit(setting.limit());
        if let Err(e) = crate::atomic_file::write(&file, setting.to_text()) {
            log::warn!("частота кадров не сохранена: {e}");
        }
    });
    let monitor = Rc::new(MonitorRate { ui: ui.as_weak(), hz: Cell::new(0) });
    let for_fps = Rc::clone(&change);
    ui.on_frame_rate_changed(move |fps| for_fps(&|s| Setting { fps: fps.clamp(MIN_FPS, MAX_FPS), ..s }));
    let for_match = Rc::clone(&monitor);
    ui.on_frame_rate_match_changed(move |match_monitor| {
        change(&|s| Setting { match_monitor, ..s });
        for_match.update();
    });
    monitor
}

/// Обработчик после каждого кадра: `first` — один раз, дальше — замер, если он включён в журнале.
pub fn observe(first: impl FnOnce() + 'static) {
    let first = Cell::new(Some(first));
    let measure = log::log_enabled!(target: LOG_TARGET, log::Level::Debug);
    let sequence: Rc<RefCell<Sequence>> = Rc::default();
    if measure {
        // последняя серия печатается сама, не дожидаясь следующего кадра
        let sequence = Rc::clone(&sequence);
        let timer = slint::Timer::default();
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || {
            sequence.borrow_mut().finish_if_idle(Instant::now());
        });
        std::mem::forget(timer);
    }
    i_slint_backend_winit::set_frame_observer(move |frame| {
        if let Some(first) = first.take() {
            first();
        }
        if measure {
            sequence.borrow_mut().add(frame);
        }
    });
}

/// Кадры одной анимации: без пауз длиннее 100 мс.
#[derive(Default)]
struct Sequence {
    frames: Vec<(FrameInfo, FrameParts)>,
    last: Option<Instant>,
}

impl Sequence {
    fn add(&mut self, frame: &FrameInfo) {
        self.finish_if_idle(frame.began);
        self.last = Some(Instant::now());
        self.frames.push((*frame, last_frame_parts()));
    }

    fn finish_if_idle(&mut self, now: Instant) {
        if self.last.is_some_and(|t| now.saturating_duration_since(t) > Duration::from_millis(100)) {
            if self.frames.len() >= 5 {
                log::debug!(target: LOG_TARGET, "{}", summary(&self.frames));
            }
            self.frames.clear();
            self.last = None;
        }
    }
}

/// Одна строка: частота, шаг между кадрами по часам анимаций (обычный, 95 %, худший), сколько кадров
/// опоздало больше чем на полшага, цена пересчёта и отрисовки.
fn summary(frames: &[(FrameInfo, FrameParts)]) -> String {
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let sorted = |values: Vec<f64>| {
        let mut values = values;
        values.sort_by(f64::total_cmp);
        values
    };
    let at = |v: &[f64], q: f64| v.get(((v.len() - 1) as f64 * q).round() as usize).copied().unwrap_or(0.0);
    let gaps = sorted(frames.windows(2).map(|w| ms(w[1].0.clock.saturating_duration_since(w[0].0.clock))).collect());
    let update = sorted(frames.iter().map(|f| ms(f.0.update)).collect());
    let draw = sorted(frames.iter().map(|f| ms(f.0.draw)).collect());
    let part = |f: fn(&FrameParts) -> Duration| at(&sorted(frames.iter().map(|x| ms(f(&x.1))).collect()), 0.5);
    let most = |f: fn(&FrameParts) -> usize| frames.iter().map(|x| f(&x.1)).max().unwrap_or(0);
    let usual = at(&gaps, 0.5);
    let late = gaps.iter().filter(|g| **g > usual * 1.5).count();
    let span: f64 = gaps.iter().sum();
    format!(
        "{} кадров за {span:.0} мс = {:.0}/с; шаг {usual:.2} / 95% {:.2} / худший {:.1}; опоздало {late}; \
         пересчёт {:.2} / {:.2} / {:.1}; отрисовка {:.2} / {:.2} / {:.1} \
         (сцена {:.2}, из неё стекло {:.2}, сброс {:.2}; стёкол {}, слоёв {})",
        frames.len(),
        gaps.len() as f64 * 1000.0 / span.max(0.001),
        at(&gaps, 0.95),
        at(&gaps, 1.0),
        at(&update, 0.5),
        at(&update, 0.95),
        at(&update, 1.0),
        at(&draw, 0.5),
        at(&draw, 0.95),
        at(&draw, 1.0),
        part(|p| p.traversal),
        part(|p| p.glass),
        part(|p| p.flush),
        most(|p| p.glasses as usize),
        most(|p| p.layers),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setting_is_parsed_and_clamped() {
        let manual = |fps| Setting { fps, match_monitor: false };
        assert_eq!(Setting::parse(""), manual(DEFAULT_FPS));
        assert_eq!(Setting::parse("abc"), manual(DEFAULT_FPS));
        assert_eq!(Setting::parse(" 60\n"), manual(60));
        assert_eq!(Setting::parse("10"), manual(MIN_FPS));
        assert_eq!(Setting::parse("500"), manual(MAX_FPS));
        assert_eq!(Setting::parse("monitor:200"), Setting { fps: 200, match_monitor: true });
        assert_eq!(Setting::parse("monitor"), Setting { fps: DEFAULT_FPS, match_monitor: true });
    }

    #[test]
    fn monitor_mode_has_no_limit() {
        let setting = Setting { fps: 150, match_monitor: true };
        assert_eq!(setting.limit(), 0);
        assert_eq!(Setting { match_monitor: false, ..setting }.limit(), 150);
        assert_eq!(Setting::parse(&setting.to_text()), setting);
    }

    #[test]
    fn summary_counts_late_frames() {
        let start = Instant::now();
        let frame = |ms: u64| (FrameInfo {
            began: start + Duration::from_millis(ms),
            clock: start + Duration::from_millis(ms),
            update: Duration::from_millis(1),
            draw: Duration::from_millis(2),
            interval: Duration::ZERO,
        }, FrameParts::default());
        let line = summary(&[0, 10, 20, 50, 60].map(frame));
        assert!(line.contains("худший 30.0; опоздало 1;"), "{line}");
    }
}
