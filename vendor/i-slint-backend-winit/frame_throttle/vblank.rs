// PATCHED (ZeroDB): новый файл, см. vendor/PATCHES.md
//! Кадры по обновлению монитора (Windows).
//!
//! Штатный `TimerBasedFrameThrottle` тикает таймером с целым числом миллисекунд (360 Гц → 2 мс вместо
//! 2,78) и отсчитывает анимации от момента, когда поток окна добрался до события. Здесь отдельный поток
//! ждёт VBlank того монитора, на котором окно, и будит цикл событий; часы анимаций берут время этого
//! VBlank — шаг движения между кадрами всегда кратен обновлению экрана. Нечего рисовать — поток спит.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::rc::Weak;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::event_loop::CustomEvent;
use crate::winitwindowadapter::WinitWindowAdapter;

/// Сведения о нарисованном кадре — для журнала программы.
#[derive(Clone, Copy, Debug)]
pub struct FrameInfo {
    /// Когда началась подготовка кадра.
    pub began: Instant,
    /// Часы анимаций этого кадра (VBlank).
    pub clock: Instant,
    /// Пересчёт анимаций, таймеры и обработчики `changed`.
    pub update: Duration,
    /// Отрисовка вместе с выдачей на экран.
    pub draw: Duration,
    /// Шаг, с которым кадры должны идти; 0 — неизвестен (кадр вне расписания).
    pub interval: Duration,
}

thread_local! {
    static OBSERVER: RefCell<Option<Box<dyn Fn(&FrameInfo)>>> = RefCell::new(None);
    /// Когда последний раз рисовали по расписанию.
    static LAST_FRAME: Cell<Option<Instant>> = const { Cell::new(None) };
    /// Предел частоты кадров, 0 — частота монитора.
    static LIMIT: Cell<u32> = const { Cell::new(0) };
    static CURRENT: Cell<Option<FrameInfo>> = const { Cell::new(None) };
}

/// Кадры идут подряд: на экране что-то движется.
fn in_motion() -> bool {
    drawn_within(Duration::from_millis(50))
}

/// За это время был хоть один кадр по расписанию.
pub(crate) fn drawn_within(time: Duration) -> bool {
    LAST_FRAME.get().is_some_and(|t| t.elapsed() < time)
}

/// Вызывать обработчик после каждого нарисованного кадра (поток окна).
pub fn set_frame_observer(observer: impl Fn(&FrameInfo) + 'static) {
    OBSERVER.with(|o| *o.borrow_mut() = Some(Box::new(observer)));
}

/// Предел частоты кадров; 0 — столько, сколько показывает монитор.
pub fn set_frame_rate_limit(fps: u32) {
    LIMIT.set(fps);
}

/// Прежний способ — таймером (`ZERODB_PACING=timer`), для сравнения.
pub fn enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("ZERODB_PACING").map_or(true, |v| v != "timer"))
}

pub(crate) fn frame_drawn(began: Instant) {
    let mut info = CURRENT.take().unwrap_or(FrameInfo {
        began,
        clock: began,
        update: Duration::ZERO,
        draw: Duration::ZERO,
        interval: Duration::ZERO,
    });
    info.draw = began.elapsed();
    OBSERVER.with(|o| {
        if let Some(observer) = &*o.borrow() {
            observer(&info);
        }
    });
}

/// Начало итерации цикла событий. Пока идут кадры, часы анимаций двигает только кадр: иначе каждое
/// движение мыши пересчитывало бы все анимации, а их положение зависело бы от момента события.
pub(crate) fn begin_iteration(context: &i_slint_core::SlintContext, animating: bool) {
    let in_sequence = enabled() && animating && in_motion();
    if in_sequence {
        context.maybe_activate_timers(i_slint_core::animations::Instant::now(context));
        i_slint_core::properties::ChangeTracker::run_change_handlers();
    } else {
        context.update_timers_and_animations();
    }
}

struct Shared {
    wanted: Mutex<bool>,
    wake: Condvar,
    quit: AtomicBool,
    /// Кадр уже запрошен у потока окна и ещё не обработан.
    in_flight: AtomicBool,
    /// Рисовать каждое n-е обновление экрана.
    divisor: AtomicU32,
    /// Период обновления монитора, нс.
    period: AtomicU64,
}

pub(crate) struct VBlankFrameThrottle {
    shared: Arc<Shared>,
    pace: Cell<Pace>,
}

/// Сколько обновлений экрана занимает кадр: выбирается так, чтобы кадры шли ровно. Ровные 180 кадров
/// из 360 выглядят плавнее, чем «сколько успеется».
#[derive(Clone, Copy)]
struct Pace {
    /// Сглаженная цена кадра, с.
    cost: f64,
    divisor: u32,
    changed: Option<Instant>,
}

impl Pace {
    fn next(mut self, cost: Duration, period: f64, limit: u32, now: Instant) -> Self {
        // предел чуть ниже частоты монитора не должен резать её вдвое (120 на 144 Гц)
        let base = if limit == 0 { 1 } else { ((1.0 / period) / (f64::from(limit) * 1.25)).ceil().max(1.0) as u32 };
        // одиночный рывок не меняет шаг: в среднее идёт не больше полутора интервалов
        let sample = cost.as_secs_f64().min(period * f64::from(self.divisor) * 1.5);
        self.cost += (sample - self.cost) * 0.08;
        let slowest = ((1.0 / 55.0) / period).floor().max(1.0) as u32;
        let since = self.changed.map_or(Duration::MAX, |t| now.saturating_duration_since(t));
        let old = self.divisor;
        self.divisor = self.divisor.max(base);
        if self.cost > 0.85 * period * f64::from(self.divisor) && self.divisor < slowest {
            if since > Duration::from_millis(250) {
                self.divisor += 1;
            }
        } else if self.divisor > base
            && self.cost < 0.65 * period * f64::from(self.divisor - 1)
            && since > Duration::from_millis(500)
        {
            self.divisor -= 1;
        }
        if self.divisor != old {
            self.changed = Some(now);
        }
        self
    }
}

impl VBlankFrameThrottle {
    pub(crate) fn create(
        window_adapter: Weak<WinitWindowAdapter>,
        window: &winit::window::Window,
    ) -> Option<Box<dyn super::FrameThrottle>> {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let RawWindowHandle::Win32(handle) = window.window_handle().ok()?.as_raw() else { return None };
        let hwnd = handle.hwnd.get();
        let proxy = window_adapter.upgrade()?.event_loop_proxy().clone();
        let id = window.id();
        let shared = Arc::new(Shared {
            wanted: Mutex::new(false),
            wake: Condvar::new(),
            quit: AtomicBool::new(false),
            in_flight: AtomicBool::new(false),
            divisor: AtomicU32::new(1),
            period: AtomicU64::new(16_666_667),
        });
        let for_thread = shared.clone();
        std::thread::Builder::new()
            .name("vblank".into())
            .stack_size(64 * 1024)
            .spawn(move || run(&for_thread, hwnd, |clock| {
                proxy.send_event(crate::SlintEvent(CustomEvent::FrameTick(id, clock))).is_ok()
            }))
            .ok()?;
        Some(Box::new(Self {
            shared,
            pace: Cell::new(Pace { cost: 0.0, divisor: 1, changed: None }),
        }))
    }
}

impl Drop for VBlankFrameThrottle {
    fn drop(&mut self) {
        self.shared.quit.store(true, Ordering::Release);
        *self.shared.wanted.lock().unwrap() = true;
        self.shared.wake.notify_one();
    }
}

impl super::FrameThrottle for VBlankFrameThrottle {
    fn request_throttled_redraw(&self, _window: &winit::window::Window) {
        let mut wanted = self.shared.wanted.lock().unwrap();
        if !std::mem::replace(&mut *wanted, true) {
            self.shared.wake.notify_one();
        }
    }

    fn tick_received(&self) {
        self.shared.in_flight.store(false, Ordering::Release);
    }

    fn sleep(&self) {
        *self.shared.wanted.lock().unwrap() = false;
    }

    fn interval(&self) -> Duration {
        Duration::from_nanos(self.shared.period.load(Ordering::Relaxed)) * self.pace.get().divisor
    }

    fn frame_done(&self, cost: Duration) {
        let period = self.shared.period.load(Ordering::Relaxed) as f64 / 1e9;
        let pace = self.pace.get().next(cost, period, LIMIT.get(), Instant::now());
        self.shared.divisor.store(pace.divisor, Ordering::Relaxed);
        self.pace.set(pace);
    }
}

impl WinitWindowAdapter {
    /// Обновление экрана: часы анимаций — на него, и сразу кадр (не через WM_PAINT: у него самый
    /// низкий приоритет, при движении мыши он ждал бы очереди).
    pub(crate) fn frame_tick(&self, clock: Instant) -> Result<(), i_slint_core::platform::PlatformError> {
        let ready = self.pending_redraw()
            && self.visibility() != crate::winitwindowadapter::WindowVisibility::Hidden
            && !self.is_minimized_on_screen();
        let interval = self.with_frame_throttle(|t| {
            t.tick_received();
            if !ready {
                t.sleep();
            }
            t.interval()
        });
        if !ready {
            self.cancel_pending_redraw();
            return Ok(());
        }
        let began = Instant::now();
        LAST_FRAME.set(Some(began));
        let context = i_slint_core::window::WindowInner::from_pub(i_slint_core::window::WindowAdapter::window(self)).context().clone();
        let now = i_slint_core::animations::Instant::now(&context);
        let frame = now - began.saturating_duration_since(clock);
        i_slint_core::animations::update_animations(frame);
        context.maybe_activate_timers(now);
        i_slint_core::properties::ChangeTracker::run_change_handlers();
        CURRENT.set(Some(FrameInfo {
            began,
            clock,
            update: began.elapsed(),
            draw: Duration::ZERO,
            interval: interval.unwrap_or_default(),
        }));
        let result = self.draw();
        CURRENT.set(None);
        self.with_frame_throttle(|t| t.frame_done(began.elapsed()));
        result
    }
}

// ------------------------------------------------------------------ поток, который ждёт VBlank

type Handle = *mut c_void;

#[repr(C)]
struct OpenAdapterFromHdc {
    hdc: Handle,
    adapter: u32,
    luid: [u32; 2],
    source: u32,
}

#[repr(C)]
struct WaitForVBlank {
    adapter: u32,
    device: u32,
    source: u32,
}

#[repr(C)]
struct MonitorInfo {
    size: u32,
    monitor: [i32; 4],
    work: [i32; 4],
    flags: u32,
    device: [u16; 32],
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn D3DKMTOpenAdapterFromHdc(data: *mut OpenAdapterFromHdc) -> i32;
    fn D3DKMTCloseAdapter(adapter: *const u32) -> i32;
    fn D3DKMTWaitForVerticalBlankEvent(data: *const WaitForVBlank) -> i32;
    fn CreateDCW(driver: *const u16, device: *const u16, port: *const u16, mode: *const c_void) -> Handle;
    fn DeleteDC(dc: Handle) -> i32;
    fn GetDeviceCaps(dc: Handle, index: i32) -> i32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn MonitorFromWindow(window: Handle, flags: u32) -> Handle;
    fn GetMonitorInfoW(monitor: Handle, info: *mut MonitorInfo) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThread() -> Handle;
    fn SetThreadPriority(thread: Handle, priority: i32) -> i32;
}

/// Монитор, чьего обновления ждём.
struct Output {
    monitor: usize,
    wait: Option<WaitForVBlank>,
    /// Частота по настройкам Windows — начальное значение периода.
    period: f64,
}

impl Output {
    fn of(monitor: Handle) -> Self {
        let mut output = Self { monitor: monitor as usize, wait: None, period: 1.0 / 60.0 };
        // SAFETY: структуры заполнены по документации, DC закрывается здесь же
        unsafe {
            let mut info = MonitorInfo {
                size: std::mem::size_of::<MonitorInfo>() as u32,
                monitor: [0; 4],
                work: [0; 4],
                flags: 0,
                device: [0; 32],
            };
            if GetMonitorInfoW(monitor, &mut info) == 0 {
                return output;
            }
            let dc = CreateDCW(info.device.as_ptr(), info.device.as_ptr(), std::ptr::null(), std::ptr::null());
            if dc.is_null() {
                return output;
            }
            const VREFRESH: i32 = 116;
            let hz = GetDeviceCaps(dc, VREFRESH);
            if hz > 1 {
                output.period = 1.0 / f64::from(hz);
            }
            let mut open = OpenAdapterFromHdc { hdc: dc, adapter: 0, luid: [0; 2], source: 0 };
            if D3DKMTOpenAdapterFromHdc(&mut open) == 0 {
                output.wait = Some(WaitForVBlank { adapter: open.adapter, device: 0, source: open.source });
            }
            DeleteDC(dc);
        }
        output
    }

    /// Ждёт обновления; не вышло (монитор спит, удалённый рабочий стол) — просто один период.
    fn wait(&self) {
        let started = Instant::now();
        // SAFETY: адаптер открыт в `of` и закрывается в `drop`
        let ok = self.wait.as_ref().is_some_and(|w| unsafe { D3DKMTWaitForVerticalBlankEvent(w) } == 0);
        // «успех» сразу же — тоже отказ: иначе поток крутился бы вхолостую
        if !ok || started.elapsed() < Duration::from_micros(20) {
            std::thread::sleep(Duration::from_secs_f64(self.period));
        }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if let Some(wait) = &self.wait {
            // SAFETY: адаптер открыт в `of`
            unsafe { D3DKMTCloseAdapter(&wait.adapter) };
        }
    }
}

/// Ровная сетка обновлений: поток просыпается чуть позже VBlank и каждый раз по-разному, поэтому время
/// берётся с сетки, которую пробуждения только подправляют.
struct Grid {
    last: Instant,
    period: f64,
}

impl Grid {
    /// Время обновления на сетке и сколько периодов прошло с прошлого.
    fn snap(&mut self, woke: Instant) -> (Instant, u32) {
        let passed = woke.saturating_duration_since(self.last).as_secs_f64() / self.period;
        let steps = passed.round();
        let error = passed - steps;
        if steps < 1.0 || steps > 500.0 || error.abs() > 0.35 {
            self.last = woke;
            return (woke, passed.min(1e6) as u32);
        }
        self.period *= 1.0 + 0.02 * error / steps;
        self.last += Duration::from_secs_f64(((steps + 0.1 * error) * self.period).max(0.0));
        (self.last, steps as u32)
    }
}

fn run(shared: &Shared, hwnd: isize, send: impl Fn(Instant) -> bool) {
    // SAFETY: псевдо-хендл текущего потока; HIGHEST = 2
    unsafe { SetThreadPriority(GetCurrentThread(), 2) };
    // SAFETY: хендл только сравнивается системой; окно закрыто — вернётся ближайший монитор
    let monitor = || unsafe { MonitorFromWindow(hwnd as Handle, 2) };
    let mut output = Output::of(monitor());
    let mut grid = Grid { last: Instant::now(), period: output.period };
    let mut since_sent = u32::MAX;
    let mut until_check = 0u32;
    loop {
        {
            let mut wanted = shared.wanted.lock().unwrap();
            while !*wanted {
                wanted = shared.wake.wait(wanted).unwrap();
                until_check = 0;
            }
        }
        if shared.quit.load(Ordering::Acquire) {
            return;
        }
        // окно перенесли на другой монитор
        if until_check == 0 {
            until_check = 32;
            let current = monitor();
            if current as usize != output.monitor {
                output = Output::of(current);
                grid = Grid { last: Instant::now(), period: output.period };
            }
        }
        until_check -= 1;
        output.wait();
        let (clock, steps) = grid.snap(Instant::now());
        shared.period.store((grid.period * 1e9) as u64, Ordering::Relaxed);
        since_sent = since_sent.saturating_add(steps.max(1));
        if since_sent >= shared.divisor.load(Ordering::Relaxed) && !shared.in_flight.swap(true, Ordering::AcqRel) {
            since_sent = 0;
            if !send(clock) {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_evens_out_late_wakeups() {
        let start = Instant::now();
        let mut grid = Grid { last: start, period: 1.0 / 360.0 };
        let mut prev = start;
        for i in 1..200u32 {
            let late = Duration::from_micros(u64::from(i * 37 % 300));
            let (clock, steps) = grid.snap(start + Duration::from_secs_f64(f64::from(i) / 360.0) + late);
            assert_eq!(steps, 1);
            let step = (clock - prev).as_secs_f64() * 360.0;
            assert!((step - 1.0).abs() < 0.12, "{i}: {step}");
            prev = clock;
        }
    }

    #[test]
    fn pace_keeps_even_divisor() {
        let period = 1.0 / 360.0;
        let start = Instant::now();
        let mut pace = Pace { cost: 0.0, divisor: 1, changed: None };
        let step = |pace: Pace, ms: f64, i: u32, limit| {
            pace.next(Duration::from_secs_f64(ms / 1000.0), period, limit, start + Duration::from_millis(u64::from(i) * 8))
        };
        for i in 0..400 {
            pace = step(pace, 1.0, i, 0);
        }
        assert_eq!(pace.divisor, 1);
        // один рывок не меняет шаг
        pace = step(pace, 40.0, 401, 0);
        assert_eq!(pace.divisor, 1);
        for i in 402..800 {
            pace = step(pace, 3.0, i, 0);
        }
        assert_eq!(pace.divisor, 2);
        pace = step(pace, 1.0, 801, 120);
        assert_eq!(pace.divisor, 3);
    }
}
