//! Чем рисуется окно: видеокартой (FemtoVG, OpenGL, по умолчанию) или процессором (Slint software, запасной).
//!
//! Выбор хранится в `render.txt` папки данных («cpu» — процессор, иначе видеокарта) и действует
//! с запуска: Slint не меняет рендерер у открытого окна. Настройка «Отрисовка» в «Оформлении»
//! пишет файл и может сразу перезапустить программу (`request_restart`, запуск в конце `main`).
//!
//! Откат: перед запуском на видеокарте создаётся метка `render-gpu-pending`, после первых кадров
//! она удаляется. Если прошлый запуск на видеокарте не дошёл до кадров (драйвер упал, окно не
//! создалось), метка осталась — запускаемся на процессоре и возвращаем настройку на процессор.
//! Ошибка создания окна на видеокарте сразу перезапускает программу на процессоре.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::AppWindow;
use slint::ComponentHandle;

const FILE: &str = "render.txt";
const PENDING: &str = "render-gpu-pending";

static RESTART: AtomicBool = AtomicBool::new(false);
/// Начало запуска — для записи в журнал, через сколько нарисован первый кадр.
static STARTED: OnceLock<Instant> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Renderer {
    Cpu,
    Gpu,
}

impl Renderer {
    /// Имя рендерера для `slint::BackendSelector`.
    pub fn slint_name(self) -> &'static str {
        match self {
            Renderer::Cpu => "software",
            Renderer::Gpu => "femtovg",
        }
    }
}

/// Значение из `render.txt` → рендерер. Процессор — только если выбран явно или после сбоя видеокарты.
pub fn from_setting(value: &str) -> Renderer {
    if value.trim() == "cpu" { Renderer::Cpu } else { Renderer::Gpu }
}

fn to_setting(r: Renderer) -> &'static str {
    match r {
        Renderer::Cpu => "cpu",
        Renderer::Gpu => "gpu",
    }
}

/// Что выбрано для этого запуска.
#[derive(Clone)]
pub struct Startup {
    pub renderer: Renderer,
    /// Прошлый запуск на видеокарте не удался — включён процессор.
    pub fell_back: bool,
    dir: PathBuf,
}

/// Читает настройку и метку прошлого запуска. Вызывать до `BackendSelector::select`.
pub fn startup(dir: &Path) -> Startup {
    STARTED.get_or_init(Instant::now);
    let wanted = from_setting(&std::fs::read_to_string(dir.join(FILE)).unwrap_or_default());
    let pending = dir.join(PENDING);
    let mut fell_back = false;
    let renderer = if wanted == Renderer::Gpu && pending.exists() {
        log::warn!("прошлый запуск на видеокарте не дошёл до первого кадра — отрисовка процессором");
        save(dir, Renderer::Cpu);
        let _ = std::fs::remove_file(&pending);
        fell_back = true;
        Renderer::Cpu
    } else {
        wanted
    };
    if renderer == Renderer::Gpu {
        let _ = std::fs::create_dir_all(dir);
        let _ = std::fs::write(&pending, "");
    }
    Startup { renderer, fell_back, dir: dir.to_path_buf() }
}

impl Startup {
    /// Окно на видеокарте не создалось: настройка — на процессор, и программа перезапускается.
    pub fn gpu_failed(&self, error: &dyn std::fmt::Display) {
        log::error!("отрисовка видеокартой не запустилась: {error}");
        save(&self.dir, Renderer::Cpu);
        let _ = std::fs::remove_file(self.dir.join(PENDING));
        request_restart();
    }

    /// Ставит настройку в UI и сохраняет её при изменении.
    pub fn install(&self, ui: &AppWindow) {
        ui.set_render_gpu(self.renderer == Renderer::Gpu);
        ui.set_render_gpu_active(self.renderer == Renderer::Gpu);
        ui.global::<crate::Motion>().set_gpu(self.renderer == Renderer::Gpu);
        ui.set_render_gpu_failed(self.fell_back);
        let dir = self.dir.clone();
        ui.on_render_gpu_changed(move |gpu| save(&dir, if gpu { Renderer::Gpu } else { Renderer::Cpu }));
        ui.on_render_restart(|| {
            request_restart();
            let _ = slint::quit_event_loop();
        });
    }

    /// Первый кадр на видеокарте нарисован: через пару секунд работы метка снимается.
    pub fn frame_drawn(&self) {
        if let Some(t) = STARTED.get() {
            log::info!("первый кадр ({:?}) через {} мс после запуска", self.renderer, t.elapsed().as_millis());
        }
        if self.renderer != Renderer::Gpu {
            return;
        }
        let pending = self.dir.join(PENDING);
        slint::Timer::single_shot(Duration::from_secs(2), move || {
            let _ = std::fs::remove_file(&pending);
        });
    }
}

fn save(dir: &Path, r: Renderer) {
    if let Err(e) = crate::atomic_file::write(&dir.join(FILE), to_setting(r)) {
        log::warn!("настройка отрисовки не сохранена: {e}");
    }
}

pub fn request_restart() {
    RESTART.store(true, Ordering::SeqCst);
}

/// В конце `main`, когда окна закрыты и данные сохранены: запустить программу заново.
pub fn restart_if_requested() {
    if !RESTART.load(Ordering::SeqCst) {
        return;
    }
    match std::env::current_exe() {
        Ok(exe) => {
            if let Err(e) = std::process::Command::new(exe).spawn() {
                log::error!("перезапуск не удался: {e}");
            }
        }
        Err(e) => log::error!("перезапуск не удался: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setting_defaults_to_gpu() {
        assert_eq!(from_setting(""), Renderer::Gpu);
        assert_eq!(from_setting("cpu"), Renderer::Cpu);
        assert_eq!(from_setting("gpu\n"), Renderer::Gpu);
    }

    #[test]
    fn unfinished_gpu_start_falls_back() {
        let tmp = tempfile::tempdir().unwrap();
        save(tmp.path(), Renderer::Gpu);
        let first = startup(tmp.path());
        assert_eq!(first.renderer, Renderer::Gpu);
        assert!(tmp.path().join(PENDING).exists());
        // кадров не было, метка осталась — следующий запуск на процессоре, настройка сброшена
        let second = startup(tmp.path());
        assert_eq!(second.renderer, Renderer::Cpu);
        assert!(second.fell_back);
        assert_eq!(from_setting(&std::fs::read_to_string(tmp.path().join(FILE)).unwrap()), Renderer::Cpu);
    }
}
