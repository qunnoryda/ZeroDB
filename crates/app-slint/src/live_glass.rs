//! «Живое стекло» на видеокарте: в каждом кадре
//! размывает то, что нарисовано под стеклом, методом Dual Kawase.
//!
//! Работает на FemtoVG (отрисовка видеокартой). Патч рендерера
//! (`vendor/i-slint-renderer-femtovg`) вызывает обработчик на месте картинки-метки: всё, что ниже,
//! уже в кадре, всё, что выше, нарисуется поверх. Не поднялось — стекло остаётся полупрозрачной
//! плашкой без размытия.
//!
//! Замер: `RUST_LOG=phonotheque::live_glass=debug` (с `glFinish`, то есть время видеокарты тоже).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use glow::HasContext;
use i_slint_renderer_femtovg::{
    BACKDROP_MARKER_WIDTH, BackdropImage, BackdropRegion, set_backdrop_hook,
};
use slint::ComponentHandle;

use crate::AppWindow;
use crate::renderer::Renderer;

/// Ступеней уменьшения: чем больше, тем сильнее размытие; цена почти не растёт.
const LEVELS: usize = 4;
/// Поля захвата вокруг стекла, чтобы у краёв было что размывать (физические пиксели).
const MARGIN: i32 = 48;
/// Захват округляется вверх до такого шага: у растущего меню или окна текстуры не пересоздаются
/// на каждом кадре.
const BUCKET: i32 = 256;
/// Сколько наборов текстур держать (разные размеры стёкол на экране и в движении).
const SETS: usize = 4;
const LOG_TARGET: &str = "phonotheque::live_glass";

pub fn install(ui: &AppWindow, renderer: Renderer) {
    if renderer != Renderer::Gpu {
        return;
    }
    let pipeline: Rc<RefCell<Option<Pipeline>>> = Rc::default();
    let setup = pipeline.clone();
    let notifier = ui.window().set_rendering_notifier(move |state, api| match state {
        slint::RenderingState::RenderingSetup => {
            let slint::GraphicsAPI::NativeOpenGL { get_proc_address } = api else { return };
            // SAFETY: адреса даёт сам рендерер для своего текущего контекста
            let gl = unsafe { glow::Context::from_loader_function_cstr(|name| get_proc_address(name)) };
            match unsafe { Pipeline::new(gl) } {
                Ok(p) => *setup.borrow_mut() = Some(p),
                Err(e) => log::warn!(target: LOG_TARGET, "живое стекло не поднялось: {e}"),
            }
        }
        slint::RenderingState::RenderingTeardown => *setup.borrow_mut() = None,
        _ => {}
    });
    if let Err(e) = notifier {
        log::warn!(target: LOG_TARGET, "живое стекло: подписка на кадры занята: {e}");
        return;
    }
    set_backdrop_hook(move |region| {
        // SAFETY: вызывается из отрисовки кадра, контекст рендерера текущий
        pipeline.borrow_mut().as_mut().and_then(|p| unsafe { p.blur(region) })
    });
    // картинки-метки по радиусу скругления: сам радиус — в их высоте
    let markers: RefCell<HashMap<u32, slint::Image>> = RefCell::default();
    let motion = ui.global::<crate::Motion>();
    motion.on_live_glass_marker(move |radius| {
        let radius = radius.clamp(0.0, 256.0).round() as u32;
        let new = || {
            let pixels = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(BACKDROP_MARKER_WIDTH, 1 + radius);
            slint::Image::from_rgba8(pixels)
        };
        markers.borrow_mut().entry(radius).or_insert_with(new).clone()
    });
    motion.set_live_glass(true);
}

const VERTEX: &str = "#version 100
attribute vec2 a_pos;
varying vec2 v_uv;
void main() {
    v_uv = a_pos;
    gl_Position = vec4(a_pos * 2.0 - 1.0, 0.0, 1.0);
}";

const DOWN: &str = "#version 100
precision mediump float;
uniform sampler2D u_tex;
uniform vec2 u_halfpixel;
varying vec2 v_uv;
void main() {
    vec2 h = u_halfpixel;
    vec4 sum = texture2D(u_tex, v_uv) * 4.0;
    sum += texture2D(u_tex, v_uv - h);
    sum += texture2D(u_tex, v_uv + h);
    sum += texture2D(u_tex, v_uv + vec2(h.x, -h.y));
    sum += texture2D(u_tex, v_uv - vec2(h.x, -h.y));
    gl_FragColor = sum / 8.0;
}";

const UP: &str = "#version 100
precision mediump float;
uniform sampler2D u_tex;
uniform vec2 u_halfpixel;
varying vec2 v_uv;
void main() {
    vec2 h = u_halfpixel;
    vec4 sum = texture2D(u_tex, v_uv + vec2(-h.x * 2.0, 0.0));
    sum += texture2D(u_tex, v_uv + vec2(-h.x, h.y)) * 2.0;
    sum += texture2D(u_tex, v_uv + vec2(0.0, h.y * 2.0));
    sum += texture2D(u_tex, v_uv + vec2(h.x, h.y)) * 2.0;
    sum += texture2D(u_tex, v_uv + vec2(h.x * 2.0, 0.0));
    sum += texture2D(u_tex, v_uv + vec2(h.x, -h.y)) * 2.0;
    sum += texture2D(u_tex, v_uv + vec2(0.0, -h.y * 2.0));
    sum += texture2D(u_tex, v_uv + vec2(-h.x, -h.y)) * 2.0;
    gl_FragColor = sum / 12.0;
}";

struct Level {
    texture: glow::Texture,
    framebuffer: glow::Framebuffer,
    width: i32,
    height: i32,
}

/// Программа и место её параметра: спрашивать его в каждом проходе — ждать драйвер.
#[derive(Clone, Copy)]
struct Shader {
    program: glow::Program,
    halfpixel: Option<glow::UniformLocation>,
}

struct Pipeline {
    gl: glow::Context,
    down: Shader,
    up: Shader,
    vertices: glow::Buffer,
    array: glow::VertexArray,
    /// Набор текущего размера: 0 — копия кадра, дальше каждая вдвое меньше.
    levels: Vec<Level>,
    /// Наборы других недавних размеров, самый свежий — в конце.
    spare: Vec<Vec<Level>>,
    frames: u32,
    spent: Duration,
    worst: Duration,
    error_logged: bool,
}

unsafe fn program(gl: &glow::Context, fragment: &str) -> Result<Shader, String> {
    unsafe {
        let program = gl.create_program()?;
        for (kind, source) in [(glow::VERTEX_SHADER, VERTEX), (glow::FRAGMENT_SHADER, fragment)] {
            let shader = gl.create_shader(kind)?;
            gl.shader_source(shader, source);
            gl.compile_shader(shader);
            if !gl.get_shader_compile_status(shader) {
                return Err(gl.get_shader_info_log(shader));
            }
            gl.attach_shader(program, shader);
            // удалится вместе с программой
            gl.delete_shader(shader);
        }
        gl.bind_attrib_location(program, 0, "a_pos");
        gl.link_program(program);
        if !gl.get_program_link_status(program) {
            return Err(gl.get_program_info_log(program));
        }
        let halfpixel = gl.get_uniform_location(program, "u_halfpixel");
        Ok(Shader { program, halfpixel })
    }
}

impl Pipeline {
    unsafe fn new(gl: glow::Context) -> Result<Self, String> {
        unsafe {
            let down = program(&gl, DOWN)?;
            let up = program(&gl, UP)?;
            let array = gl.create_vertex_array()?;
            let vertices = gl.create_buffer()?;
            gl.bind_vertex_array(Some(array));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vertices));
            // один треугольник, накрывающий квадрат 0..1
            let triangle: [f32; 6] = [0.0, 0.0, 2.0, 0.0, 0.0, 2.0];
            let bytes: Vec<u8> = triangle.iter().flat_map(|v| v.to_ne_bytes()).collect();
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, &bytes, glow::STATIC_DRAW);
            gl.enable_vertex_attrib_array(0);
            gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 8, 0);
            gl.bind_vertex_array(None);
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
            Ok(Self {
                gl,
                down,
                up,
                vertices,
                array,
                levels: Vec::new(),
                spare: Vec::new(),
                frames: 0,
                spent: Duration::ZERO,
                worst: Duration::ZERO,
                error_logged: false,
            })
        }
    }

    /// Текстуры под захват такого размера; пересоздаются только при смене размера.
    unsafe fn resize(&mut self, width: i32, height: i32) -> Result<(), String> {
        unsafe {
            let fits = |set: &[Level]| set.first().is_some_and(|l| l.width == width && l.height == height);
            if fits(&self.levels) {
                return Ok(());
            }
            let current = std::mem::take(&mut self.levels);
            if !current.is_empty() {
                self.spare.push(current);
            }
            if let Some(i) = self.spare.iter().position(|set| fits(set)) {
                self.levels = self.spare.remove(i);
                return Ok(());
            }
            while self.spare.len() >= SETS {
                let old = self.spare.remove(0);
                self.free(old);
            }
            for i in 0..=LEVELS {
                let (w, h) = ((width >> i).max(1), (height >> i).max(1));
                let texture = self.gl.create_texture()?;
                self.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                self.gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    w,
                    h,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(None),
                );
                for (key, value) in [
                    (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                    (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                    (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                    (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
                ] {
                    self.gl.tex_parameter_i32(glow::TEXTURE_2D, key, value as i32);
                }
                let framebuffer = self.gl.create_framebuffer()?;
                self.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
                self.gl.framebuffer_texture_2d(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::TEXTURE_2D,
                    Some(texture),
                    0,
                );
                self.levels.push(Level { texture, framebuffer, width: w, height: h });
            }
            Ok(())
        }
    }

    unsafe fn free(&self, set: Vec<Level>) {
        for level in set {
            unsafe {
                self.gl.delete_framebuffer(level.framebuffer);
                self.gl.delete_texture(level.texture);
            }
        }
    }

    /// Один проход уменьшения или увеличения: из уровня `from` в уровень `to`.
    unsafe fn pass(&self, shader: Shader, from: usize, to: usize) {
        let (src, dst) = (&self.levels[from], &self.levels[to]);
        unsafe {
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(dst.framebuffer));
            self.gl.viewport(0, 0, dst.width, dst.height);
            self.gl.use_program(Some(shader.program));
            self.gl.uniform_2_f32(shader.halfpixel.as_ref(), 0.5 / src.width as f32, 0.5 / src.height as f32);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(src.texture));
            self.gl.draw_arrays(glow::TRIANGLES, 0, 3);
        }
    }

    /// Копия экрана под стеклом, размытая. Уровни и захват — в координатах GL (начало снизу).
    unsafe fn blur(&mut self, region: &BackdropRegion) -> Option<BackdropImage> {
        let (surface_w, surface_h) = (region.surface_width as i32, region.surface_height as i32);
        let x = region.x.round() as i32;
        let width = region.width.round() as i32;
        let height = region.height.round() as i32;
        let y = surface_h - region.y.round() as i32 - height;
        // Размер захвата не зависит от положения: у края окна он сдвигается внутрь, а не сжимается.
        // Иначе на выезде панели текстуры пересоздавались бы в каждом кадре.
        let bucket = |side: i32| (side + 2 * MARGIN + BUCKET - 1) / BUCKET * BUCKET;
        let cap_w = bucket(width).min(surface_w);
        let cap_h = bucket(height).min(surface_h);
        let off_screen = x >= surface_w || y >= surface_h || x + width <= 0 || y + height <= 0;
        if width <= 0 || height <= 0 || cap_w <= 0 || cap_h <= 0 || off_screen {
            return None;
        }
        // запас от округления — поровну с обеих сторон
        let left = (x - (cap_w - width) / 2).clamp(0, surface_w - cap_w);
        let bottom = (y - (cap_h - height) / 2).clamp(0, surface_h - cap_h);
        let timing = log::log_enabled!(target: LOG_TARGET, log::Level::Debug);
        unsafe {
            if timing {
                self.gl.finish();
            }
            let started = Instant::now();
            // Состояние у драйвера не спрашиваем: любой такой вопрос останавливает поток, пока драйвер
            // не разберёт очередь. Экран ставим сами, цель-слой femtovg после сброса выбирает заново.
            self.gl.active_texture(glow::TEXTURE0);
            if let Err(e) = self.resize(cap_w, cap_h) {
                log::warn!(target: LOG_TARGET, "живое стекло: текстуры не созданы: {e}");
                self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                return None;
            }
            for flag in [glow::BLEND, glow::CULL_FACE, glow::SCISSOR_TEST, glow::STENCIL_TEST] {
                self.gl.disable(flag);
            }
            self.gl.color_mask(true, true, true, true);

            // копия нарисованного под стеклом — всегда с экрана, даже если стекло внутри слоя
            self.gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(self.levels[0].texture));
            self.gl.copy_tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, left, bottom, cap_w, cap_h);

            self.gl.bind_vertex_array(Some(self.array));
            for i in 0..LEVELS {
                self.pass(self.down, i, i + 1);
            }
            // нулевой уровень не перезаписываем полным размером: рисуется первый
            for i in (2..=LEVELS).rev() {
                self.pass(self.up, i, i - 1);
            }

            // своё femtovg ставит заново при следующей отрисовке; отвязываем только наше
            self.gl.bind_texture(glow::TEXTURE_2D, None);
            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            self.gl.viewport(0, 0, surface_w, surface_h);

            // тоже вопрос драйверу — только для замеров
            let error = if timing { self.gl.get_error() } else { glow::NO_ERROR };
            if error != glow::NO_ERROR && !self.error_logged {
                self.error_logged = true;
                log::warn!(target: LOG_TARGET, "живое стекло: ошибка OpenGL {error:#x}");
            }
            if timing {
                self.gl.finish();
                self.measure(started.elapsed(), width, height);
            }
        }
        let result = &self.levels[1];
        Some(BackdropImage {
            texture: result.texture.0,
            texture_width: result.width as u32,
            texture_height: result.height as u32,
            x: left as f32,
            y: (surface_h - bottom - cap_h) as f32,
            width: cap_w as f32,
            height: cap_h as f32,
        })
    }

    fn measure(&mut self, spent: Duration, width: i32, height: i32) {
        self.frames += 1;
        self.spent += spent;
        self.worst = self.worst.max(spent);
        if self.frames >= 60 {
            log::debug!(
                target: LOG_TARGET,
                "стекло {width}x{height}: среднее {:?}, макс {:?}",
                self.spent / self.frames,
                self.worst
            );
            (self.frames, self.spent, self.worst) = (0, Duration::ZERO, Duration::ZERO);
        }
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        // SAFETY: освобождается из RenderingTeardown, контекст ещё текущий
        unsafe {
            let current = std::mem::take(&mut self.levels);
            for set in std::mem::take(&mut self.spare).into_iter().chain([current]) {
                self.free(set);
            }
            self.gl.delete_program(self.down.program);
            self.gl.delete_program(self.up.program);
            self.gl.delete_buffer(self.vertices);
            self.gl.delete_vertex_array(self.array);
        }
    }
}
