//! Движение меню выбора (`SelectMorph` в popups.slint): список вытекает из поля на перемычке, она
//! тянется, рвётся, и пункты приходят один за другим; закрытие — то же самое задом наперёд.
//!
//! Это Select из Liquid Glass UI (https://github.com/bilalgursen/liquid-glass, MIT): числа — `GOOEY`
//! из его engine.ts, форма — формулы его шейдера (два скруглённых прямоугольника, слитые сглаженным
//! минимумом). Там форму рисует WebGL, здесь по тем же формулам считается контур для `Path`.
//!
//! Кадр зависит только от времени с начала открытия, поэтому закрытие — просто часы, идущие назад.

use std::fmt::Write;

// GOOEY (engine.ts) и константы glass-popup.tsx. Пружины критически затухающие (ζ = 1).
const OPEN_OMEGA: f32 = 11.0;
const ATTACH_OMEGA: f32 = 28.0;
const SNAP_OMEGA: f32 = 5.6;
const LET_GO_OMEGA: f32 = 16.0;
const DETACH_AT: f32 = 0.1;
const NECK_SOFTNESS: f32 = 50.0;
const NECK_PULL: f32 = 11.0;
const TRIGGER_SAG: f32 = 6.0;
const NEAR_EDGE: f32 = 0.3;
const ITEMS_AT: f32 = 0.85;
const ITEMS_GAP: f32 = 0.06;
const ITEMS_FADE: f32 = 0.22;
const LAST_STAGGERED: usize = 7;

/// Зазор между полем и списком.
pub const GAP: f32 = 12.0;
/// Скругление списка (как `Layout.radius-m`).
pub const PANEL_RADIUS: f32 = 11.0;
/// Скругление карточки «Настроек» в Liquid Glass (как у `ModalOverlay`).
pub const SHEET_RADIUS: f32 = 28.0;
/// Запас вокруг поля и списка в координатах контура: обводка и расплывание перемычки.
pub const PAD: f32 = 8.0;

const DT: f32 = 0.004;

/// Поле `w`×`h`; список той же ширины, высотой `panel_h`, на `gap` ниже (или выше — зеркально).
/// Окно «Настройки» (Liquid Glass) берёт то же движение: поле спрятано над верхним краем окна,
/// `gap` — от края до карточки, `radius` — её скругление.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct Geometry {
    pub w: f32,
    pub h: f32,
    pub panel_h: f32,
    pub items: usize,
    pub gap: f32,
    pub radius: f32,
}

#[derive(Copy, Clone, Debug, Default)]
struct Spring {
    x: f32,
    v: f32,
}

impl Spring {
    fn step(&mut self, target: f32, omega: f32) {
        let d = self.x - target;
        let b = self.v + omega * d;
        let e = (-omega * DT).exp();
        self.x = target + (d + b * DT) * e;
        self.v = (self.v - omega * b * DT) * e;
    }
}

#[derive(Copy, Clone, Debug, Default)]
struct State {
    open: Spring,
    bridge: Spring,
    was_joined: bool,
    snapped: bool,
    /// Секунды с начала появления пунктов.
    reveal: f32,
}

/// Кадр движения. Координаты — от верха поля вниз; при открытии вверх их отражает вызывающий.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Frame {
    /// Контур (команды SVG) со сдвигом на `PAD`.
    pub outline: String,
    /// Насколько поле просело к списку.
    pub sag: f32,
    pub panel_near: f32,
    pub panel_far: f32,
    pub panel_w: f32,
    pub panel_r: f32,
    /// 0 — прозрачное стекло поля, 1 — карточка списка.
    pub card: f32,
    /// 0…1: насколько список вышел из поля.
    pub open: f32,
    pub reveal: f32,
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn smooth(a: f32, b: f32, v: f32) -> f32 {
    let t = ((v - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Расстояние до скруглённого прямоугольника с центром в нуле и полуразмерами `hx`, `hy`.
fn round_rect(x: f32, y: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = x.abs() - hx + r;
    let qy = y.abs() - hy + r;
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

/// Два тела на одной вертикали, слитые перемычкой.
#[derive(Copy, Clone, Debug)]
struct Shape {
    body_y: f32,
    body_hx: f32,
    body_hy: f32,
    panel_y: f32,
    panel_hx: f32,
    panel_hy: f32,
    panel_r: f32,
    softness: f32,
    neck: f32,
}

impl Shape {
    fn new(g: &Geometry, open: f32, bridge: f32) -> Self {
        let b = bridge.clamp(0.0, 1.1);
        let t = open.clamp(0.0, 1.0);
        let hold = b * smooth(0.0, 0.6, t);
        let near = lerp(g.h - 6.0, g.h + g.gap - NECK_PULL * b, smooth(0.0, NEAR_EDGE, t));
        let far = lerp(g.h - 1.0, g.h + g.gap + g.panel_h, t);
        let panel_hx = lerp(g.w * 0.3, g.w / 2.0, t);
        let panel_hy = ((far - near).abs() / 2.0).max(0.5);
        Self {
            body_y: g.h / 2.0 + TRIGGER_SAG * hold,
            body_hx: g.w / 2.0 - 1.5 * hold,
            body_hy: g.h / 2.0 + hold,
            panel_y: (near + far) / 2.0,
            panel_hx,
            panel_hy,
            panel_r: lerp(g.radius, g.radius * 1.8, b).min(panel_hx).min(panel_hy),
            softness: (NECK_SOFTNESS * b * smooth(0.0, 90.0, far - g.h)).max(0.05),
            neck: g.w * lerp(0.2, 0.6, b.min(1.0)),
        }
    }

    fn joined(&self) -> bool {
        let gap = (self.panel_y - self.panel_hy) - (self.body_y + self.body_hy);
        self.softness > 2.0 * gap.max(0.0)
    }

    /// Меньше нуля — внутри. `x` — от оси симметрии.
    fn distance(&self, x: f32, y: f32) -> f32 {
        let body = round_rect(x, y - self.body_y, self.body_hx, self.body_hy, self.body_hx.min(self.body_hy));
        let panel = round_rect(x, y - self.panel_y, self.panel_hx, self.panel_hy, self.panel_r);
        let n = x / self.neck;
        let k = (self.softness * (0.2 - (n * n + 0.04).sqrt()).exp()).max(1e-3);
        let h = (0.5 + 0.5 * (panel - body) / k).clamp(0.0, 1.0);
        lerp(panel, body, h) - k * h * (1.0 - h)
    }

    /// Полуширина формы на высоте `y`; `None` — здесь пусто.
    fn half_width(&self, y: f32) -> Option<f32> {
        if self.distance(0.0, y) >= 0.0 {
            return None;
        }
        let (mut inside, mut outside) = (0.0, self.body_hx.max(self.panel_hx) + PAD);
        for _ in 0..14 {
            let mid = (inside + outside) / 2.0;
            if self.distance(mid, y) < 0.0 { inside = mid } else { outside = mid }
        }
        Some(inside)
    }

    /// Высоты, на которых снимается контур: густо на скруглениях и в перемычке, на прямых — только концы.
    fn levels(&self) -> Vec<f32> {
        const EPS: f32 = 0.02;
        let mut ys = Vec::with_capacity(96);
        for (y, hy, r) in
            [(self.body_y, self.body_hy, self.body_hx.min(self.body_hy)), (self.panel_y, self.panel_hy, self.panel_r)]
        {
            for i in 0..=12 {
                let a = std::f32::consts::FRAC_PI_2 * i as f32 / 12.0;
                let d = (r * (1.0 - a.cos())).max(EPS);
                ys.push(y - hy + d);
                ys.push(y + hy - d);
            }
        }
        // перемычка: от середины поля до конца верхнего скругления списка
        let (from, to) = (self.body_y, self.panel_y - self.panel_hy + self.panel_r);
        if self.softness > 0.1 && to > from {
            let steps = ((to - from) / 0.75).ceil().min(80.0) as usize;
            ys.extend((0..=steps).map(|i| lerp(from, to, i as f32 / steps as f32)));
        }
        // середина зазора — всегда: без точки в нём порванные половины слились бы в один контур
        ys.push(((self.body_y + self.body_hy) + (self.panel_y - self.panel_hy)) / 2.0);
        ys.sort_by(f32::total_cmp);
        ys.dedup_by(|a, b| (*a - *b).abs() < 0.01);
        ys
    }

    /// Контур: вниз по правому краю, вверх по левому. Порванная перемычка — два отдельных контура.
    /// `flip` — высота, относительно которой форма отражается (список открывается вверх).
    fn outline(&self, centre: f32, flip: Option<f32>) -> String {
        let mut path = String::with_capacity(4096);
        let mut run: Vec<(f32, f32)> = Vec::new();
        let mut flush = |run: &mut Vec<(f32, f32)>| {
            if run.len() > 1 {
                let right = run.iter().map(|&(w, y)| (centre + w, y));
                let left = run.iter().rev().map(|&(w, y)| (centre - w, y));
                for (i, (x, y)) in right.chain(left).enumerate() {
                    let y = flip.map_or(y, |h| h - y) + PAD;
                    let _ = write!(path, "{}{:.2} {:.2} ", if i == 0 { 'M' } else { 'L' }, x + PAD, y);
                }
                path.push_str("Z ");
            }
            run.clear();
        };
        for y in self.levels() {
            match self.half_width(y) {
                Some(w) => run.push((w, y)),
                None => flush(&mut run),
            }
        }
        flush(&mut run);
        path
    }
}

impl State {
    fn step(&mut self, g: &Geometry) {
        self.open.step(1.0, OPEN_OMEGA);
        let attached = self.open.x < DETACH_AT;
        let omega = if attached {
            ATTACH_OMEGA
        } else if self.snapped {
            LET_GO_OMEGA
        } else {
            SNAP_OMEGA
        };
        self.bridge.step(if attached { 1.0 } else { 0.0 }, omega);
        let joined = Shape::new(g, self.open.x, self.bridge.x).joined();
        if self.was_joined && !joined && !attached {
            self.snapped = true;
        }
        self.was_joined = joined;
        if self.open.x > ITEMS_AT {
            self.reveal += DT;
        }
    }

    fn reveal_end(g: &Geometry) -> f32 {
        g.items.min(LAST_STAGGERED) as f32 * ITEMS_GAP + ITEMS_FADE
    }
}

/// Сколько секунд длится открытие до полной остановки.
pub fn length(g: &Geometry) -> f32 {
    time_until(g, 0.9996, 0.002)
}

/// С какой секунды играть закрытие: дальше видимых изменений уже нет.
pub fn rest(g: &Geometry) -> f32 {
    time_until(g, 0.995, 0.02)
}

fn time_until(g: &Geometry, open: f32, bridge: f32) -> f32 {
    let mut s = State::default();
    let mut t = 0.0;
    while t < 3.0 && !(s.open.x >= open && s.bridge.x <= bridge && s.reveal >= State::reveal_end(g)) {
        s.step(g);
        t += DT;
    }
    t
}

/// Кадр через `seconds` после начала открытия.
pub fn frame(g: &Geometry, seconds: f32, up: bool) -> Frame {
    let steps = (seconds.clamp(0.0, 3.0) / DT).floor();
    let mut s = State::default();
    for _ in 0..steps as usize {
        s.step(g);
    }
    // между шагами — по прямой, иначе при 144 Гц движение идёт ступеньками
    let mut next = s;
    next.step(g);
    let u = (seconds.clamp(0.0, 3.0) / DT - steps).clamp(0.0, 1.0);
    let done = seconds >= length(g);
    let open = if done { 1.0 } else { lerp(s.open.x, next.open.x, u) };
    let bridge = if done { 0.0 } else { lerp(s.bridge.x, next.bridge.x, u) };
    let shape = Shape::new(g, open, bridge);
    let total = g.h + g.gap + g.panel_h;
    Frame {
        outline: shape.outline(g.w / 2.0, up.then_some(total)),
        sag: shape.body_y - g.h / 2.0,
        panel_near: shape.panel_y - shape.panel_hy,
        panel_far: shape.panel_y + shape.panel_hy,
        panel_w: shape.panel_hx * 2.0,
        panel_r: shape.panel_r,
        card: (1.0 - smooth(0.0, 0.35, bridge)) * smooth(0.35, 0.8, open),
        open,
        reveal: s.reveal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const G: Geometry = Geometry { w: 280.0, h: 36.0, panel_h: 80.0, items: 2, gap: GAP, radius: PANEL_RADIUS };

    fn bodies(f: &Frame) -> usize {
        f.outline.matches('Z').count()
    }

    #[test]
    fn в_начале_видно_только_поле() {
        let f = frame(&G, 0.0, false);
        assert_eq!(bodies(&f), 1);
        assert!(f.panel_far <= G.h && f.sag == 0.0 && f.card == 0.0);
    }

    #[test]
    fn сначала_перемычка_потом_разрыв() {
        let frames: Vec<_> = (0..=100).map(|i| frame(&G, i as f32 * 0.01, false)).collect();
        let torn = frames.iter().position(|f| bodies(f) == 2).expect("перемычка рвётся");
        assert!(torn > 10, "порвалась слишком рано: кадр {torn}");
        assert!(frames[..torn].iter().any(|f| f.panel_near > G.h + 1.0), "перемычка тянется через зазор");
        assert!(frames[torn..].iter().all(|f| bodies(f) == 2), "порванная перемычка не срастается");
    }

    #[test]
    fn в_конце_список_на_своём_месте() {
        let f = frame(&G, length(&G), false);
        assert!((f.panel_near - 48.0).abs() < 0.01 && (f.panel_far - 128.0).abs() < 0.01);
        assert!((f.panel_w - 280.0).abs() < 0.01 && (f.panel_r - PANEL_RADIUS).abs() < 0.01);
        assert_eq!((f.card, f.sag), (1.0, 0.0));
        assert_eq!(bodies(&f), 2, "поле и список не соединены");
        assert_eq!(bodies(&frame(&G, 3.0, true)), 2);
        assert!(f.reveal >= ITEMS_GAP + ITEMS_FADE);
    }

    #[test]
    fn закрытие_начинается_раньше_конца_открытия() {
        assert!(rest(&G) < length(&G));
        assert!(rest(&G) > 0.5);
    }

    #[test]
    fn вверх_это_отражение() {
        // верх поля внизу, список над ним
        let g = G;
        let ys = |f: &Frame| -> Vec<f32> {
            f.outline.split(['M', 'L', 'Z']).filter_map(|p| p.split_whitespace().nth(1)?.parse().ok()).collect()
        };
        let total = g.h + GAP + g.panel_h + 2.0 * PAD;
        let (down, up) = (ys(&frame(&g, 0.2, false)), ys(&frame(&g, 0.2, true)));
        assert!(down.iter().zip(&up).all(|(a, b)| (a + b - total).abs() < 0.03));
    }
}
