//! Размытый фон из обложки трека. Живое стекло под панелями и меню — `live_glass`.
//!
//! Software-рендерер Slint не умеет размытие, поэтому делаем его сами: картинка уменьшается
//! усреднением до маленькой сетки и размывается трижды box-фильтром (≈ гауссово размытие),
//! потом растягивается билинейно. Slint показывает результат как обычную картинку — кадры
//! ничего не стоят. Работа — доли миллисекунды (обложка) или несколько мс (кадр окна),
//! один раз на смену обложки или открытие меню.

use slint::{Image, Rgb8Pixel, SharedPixelBuffer};

/// Сторона уменьшенной обложки.
const SIDE: usize = 48;
/// Радиус box-фильтра обложки (три прохода).
const RADIUS: usize = 4;
/// Сторона итоговой картинки обложки: растягиваем сами (билинейно) — software-рендерер масштабирует
/// без сглаживания, и 48 px на весь экран превращаются в заметные квадраты.
const OUT: usize = 320;

/// Размытая копия обложки или `None`, если у картинки нет пикселей в памяти.
pub fn blurred(img: &Image) -> Option<Image> {
    let src = img.to_rgba8()?;
    let (w, h) = (src.width() as usize, src.height() as usize);
    if w == 0 || h == 0 {
        return None;
    }
    // центральный квадрат обложки
    let side = w.min(h);
    let crop = ((w - side) / 2, (h - side) / 2, side, side);
    let mut px = downscale(src.as_bytes(), w, h, crop, SIDE, SIDE);
    blur3(&mut px, SIDE, SIDE, RADIUS);
    Some(Image::from_rgb8(upscale_rgb(&px, SIDE, SIDE, OUT, OUT)))
}

/// Размытый фон с вшитой вуалью цвета `veil` плотности `alpha` (0…1): центр и панели рисуют его
/// одним проходом вместо картинки и полупрозрачного прямоугольника поверх (замер в 2560 px: ~2 мс кадра).
pub fn veiled(raw: &Image, veil: slint::Color, alpha: f32) -> Option<Image> {
    let src = raw.to_rgb8()?;
    let (w, h) = (src.width() as usize, src.height() as usize);
    if w == 0 || h == 0 {
        return None;
    }
    let a = alpha.clamp(0.0, 1.0);
    let v = [f32::from(veil.red()) * a, f32::from(veil.green()) * a, f32::from(veil.blue()) * a];
    let keep = 1.0 - a;
    let rgb: Vec<u8> = src
        .as_bytes()
        .chunks_exact(3)
        .flat_map(|p| [0, 1, 2].map(|i| (f32::from(p[i]) * keep + v[i]).round().clamp(0.0, 255.0) as u8))
        .collect();
    Some(Image::from_rgb8(SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(&rgb, w as u32, h as u32)))
}

/// Три прохода box-фильтра по строкам и столбцам. `line` — общий scratch-буфер на все проходы.
fn blur3(px: &mut [[u32; 3]], gw: usize, gh: usize, radius: usize) {
    let mut line = vec![[0u32; 3]; gw.max(gh)];
    for _ in 0..3 {
        box_blur(px, gw, gh, radius, true, &mut line);
        box_blur(px, gw, gh, radius, false, &mut line);
    }
}

/// Билинейное растяжение сетки gw×gh → ow×oh сразу в RGB-картинку (альфа не нужна: картинка непрозрачная,
/// software-рендерер копирует такие пиксели, а не смешивает — замер: фон центра стоил ~6 мс кадра в 2560 px).
fn upscale_rgb(px: &[[u32; 3]], gw: usize, gh: usize, ow: usize, oh: usize) -> SharedPixelBuffer<Rgb8Pixel> {
    // Фиксированная точка 1/65536: веса в 0..=65536, вычисления в u64 без float.
    const SHIFT: u32 = 16;
    const SCALE: u64 = 1 << SHIFT;
    const MASK: u64 = SCALE - 1;
    const ROUND: u64 = 1 << (2 * SHIFT - 1);
    let mut img = SharedPixelBuffer::<Rgb8Pixel>::new(ow as u32, oh as u32);
    let out = img.make_mut_bytes();
    let dx_den = ow.saturating_sub(1) as u64;
    let dy_den = oh.saturating_sub(1) as u64;
    let mut o = 0;
    for y in 0..oh {
        let fy = if dy_den > 0 { ((((y * (gh - 1)) as u64) << SHIFT) + dy_den / 2) / dy_den } else { 0 };
        let (y0, ty) = ((fy >> SHIFT) as usize, fy & MASK);
        let y1 = (y0 + 1).min(gh - 1);
        let ity = SCALE - ty;
        for x in 0..ow {
            let fx = if dx_den > 0 { ((((x * (gw - 1)) as u64) << SHIFT) + dx_den / 2) / dx_den } else { 0 };
            let (x0, tx) = ((fx >> SHIFT) as usize, fx & MASK);
            let x1 = (x0 + 1).min(gw - 1);
            let itx = SCALE - tx;
            let (a, b, c, d) = (px[y0 * gw + x0], px[y0 * gw + x1], px[y1 * gw + x0], px[y1 * gw + x1]);
            for ch in 0..3 {
                let top = u64::from(a[ch]) * itx + u64::from(b[ch]) * tx;
                let bottom = u64::from(c[ch]) * itx + u64::from(d[ch]) * tx;
                out[o] = ((top * ity + bottom * ty + ROUND) >> (2 * SHIFT)) as u8;
                o += 1;
            }
        }
    }
    img
}

/// Усреднение прямоугольника `crop` = (x, y, ширина, высота) картинки w×h в сетку gw×gh.
fn downscale(rgba: &[u8], w: usize, h: usize, crop: (usize, usize, usize, usize), gw: usize, gh: usize) -> Vec<[u32; 3]> {
    let (ox, oy, cw, ch) = crop;
    let mut out = vec![[0u32; 3]; gw * gh];
    for (cell, o) in out.iter_mut().enumerate() {
        let (cx, cy) = (cell % gw, cell / gw);
        let (x0, x1) = (ox + cx * cw / gw, ox + ((cx + 1) * cw / gw).max(cx * cw / gw + 1));
        let (y0, y1) = (oy + cy * ch / gh, oy + ((cy + 1) * ch / gh).max(cy * ch / gh + 1));
        // u32 вмещает до ~16.8M пикселей на ячейку (255 * 16_843_009 <= u32::MAX); для сеток 48×48 и 128×… это с огромным запасом.
        let (mut sum, mut n) = ([0u32; 3], 0u32);
        for y in y0..y1.min(h) {
            for x in x0..x1.min(w) {
                let i = (y * w + x) * 4;
                sum[0] += u32::from(rgba[i]);
                sum[1] += u32::from(rgba[i + 1]);
                sum[2] += u32::from(rgba[i + 2]);
                n += 1;
            }
        }
        if n > 0 {
            *o = [sum[0] / n, sum[1] / n, sum[2] / n];
        }
    }
    out
}

/// Один проход box-фильтра по строкам (`horizontal`) или столбцам сетки gw×gh; края зажаты.
///
/// Скользящая сумма: окно каждой точки — индексы `k-r … k+r`, при сдвиге на 1 одно значение уходит и одно
/// приходит. Индексы за краем берутся зажатыми (`clamp`), как и раньше, значит результат тот же побитно.
/// `line` — scratch-буфер не короче `len`: в него копируется текущая строка/столбец.
fn box_blur(px: &mut [[u32; 3]], gw: usize, gh: usize, radius: usize, horizontal: bool, line: &mut [[u32; 3]]) {
    let (lines, len) = if horizontal { (gh, gw) } else { (gw, gh) };
    let at = |l: usize, k: usize| if horizontal { l * gw + k } else { k * gw + l };
    let span = (2 * radius + 1) as u32;
    let last = len as isize - 1;
    let r = radius as isize;
    let buf = &mut line[..len];
    for l in 0..lines {
        for (k, slot) in buf.iter_mut().enumerate() {
            *slot = px[at(l, k)];
        }
        let idx = |j: isize| j.clamp(0, last) as usize;
        // окно первой точки: j = -r … r
        let mut acc = [0u32; 3];
        for j in -r..=r {
            let p = buf[idx(j)];
            acc[0] += p[0];
            acc[1] += p[1];
            acc[2] += p[2];
        }
        for k in 0..len {
            let ki = k as isize;
            px[at(l, k)] = [acc[0] / span, acc[1] / span, acc[2] / span];
            // сдвиг окна: вошло k+1+r, вышло k-r (складываем раньше вычитания — u32 не уйдёт в минус)
            let inn = buf[idx(ki + r + 1)];
            let out = buf[idx(ki - r)];
            for c in 0..3 {
                acc[c] = acc[c] + inn[c] - out[c];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Левая половина красная, правая синяя.
    fn halves(w: usize, h: usize) -> Vec<u8> {
        let mut rgba = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                rgba[i..i + 4].copy_from_slice(if x < w / 2 { &[200, 0, 0, 255] } else { &[0, 0, 200, 255] });
            }
        }
        rgba
    }

    /// Детерминированный ГПСЧ (LCG Кнута): без внешних зависимостей, одинаковые данные при каждом запуске.
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }
        fn bytes(&mut self, n: usize) -> Vec<u8> {
            (0..n).map(|_| (self.next() % 256) as u8).collect()
        }
        fn grid(&mut self, n: usize) -> Vec<[u32; 3]> {
            (0..n).map(|_| [self.next() % 256, self.next() % 256, self.next() % 256]).collect()
        }
    }

    /// Эталон: прежняя реализация box_blur (полная сумма окна на каждую точку, копия буфера).
    fn box_blur_reference(px: &mut [[u32; 3]], gw: usize, gh: usize, radius: usize, horizontal: bool) {
        let src = px.to_vec();
        let (lines, len) = if horizontal { (gh, gw) } else { (gw, gh) };
        let at = |line: usize, k: usize| if horizontal { line * gw + k } else { k * gw + line };
        let span = (2 * radius + 1) as u32;
        for line in 0..lines {
            for k in 0..len {
                let mut acc = [0u32; 3];
                for d in 0..=2 * radius {
                    let j = (k + d).saturating_sub(radius).min(len - 1);
                    let p = src[at(line, j)];
                    acc[0] += p[0];
                    acc[1] += p[1];
                    acc[2] += p[2];
                }
                px[at(line, k)] = [acc[0] / span, acc[1] / span, acc[2] / span];
            }
        }
    }

    /// Эталон: три прохода старого box-фильтра.
    fn blur3_reference(px: &mut [[u32; 3]], gw: usize, gh: usize, radius: usize) {
        for _ in 0..3 {
            box_blur_reference(px, gw, gh, radius, true);
            box_blur_reference(px, gw, gh, radius, false);
        }
    }

    /// Эталон: прежнее билинейное растяжение в RGBA (альфа 255).
    fn upscale_reference(px: &[[u32; 3]], gw: usize, gh: usize, ow: usize, oh: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(ow * oh * 4);
        let sx = if ow > 1 { (gw - 1) as f32 / (ow - 1) as f32 } else { 0.0 };
        let sy = if oh > 1 { (gh - 1) as f32 / (oh - 1) as f32 } else { 0.0 };
        for y in 0..oh {
            let fy = y as f32 * sy;
            let (y0, ty) = (fy as usize, fy.fract());
            let y1 = (y0 + 1).min(gh - 1);
            for x in 0..ow {
                let fx = x as f32 * sx;
                let (x0, tx) = (fx as usize, fx.fract());
                let x1 = (x0 + 1).min(gw - 1);
                let (a, b, c, d) = (px[y0 * gw + x0], px[y0 * gw + x1], px[y1 * gw + x0], px[y1 * gw + x1]);
                for ch in 0..3 {
                    let top = a[ch] as f32 * (1.0 - tx) + b[ch] as f32 * tx;
                    let bottom = c[ch] as f32 * (1.0 - tx) + d[ch] as f32 * tx;
                    out.push((top * (1.0 - ty) + bottom * ty).round() as u8);
                }
                out.push(255);
            }
        }
        out
    }

    /// Размеры сетки: 1×1, ширина меньше радиуса, нечётные, вытянутые.
    const GRID_SIZES: [(usize, usize); 10] = [(1, 1), (2, 1), (1, 5), (5, 1), (3, 3), (7, 2), (2, 9), (17, 9), (33, 4), (128, 40)];
    /// Радиусы: 0, обычные, больше длины строки.
    const RADII: [usize; 7] = [0, 1, 2, 3, 4, 9, 20];

    #[test]
    fn box_blur_matches_reference() {
        let mut rng = Lcg(1);
        for &(gw, gh) in &GRID_SIZES {
            for &r in &RADII {
                for horizontal in [true, false] {
                    let px = rng.grid(gw * gh);
                    let mut expected = px.clone();
                    box_blur_reference(&mut expected, gw, gh, r, horizontal);
                    let mut actual = px.clone();
                    let mut line = vec![[0u32; 3]; gw.max(gh)];
                    box_blur(&mut actual, gw, gh, r, horizontal, &mut line);
                    assert_eq!(actual, expected, "сетка {gw}x{gh}, радиус {r}, горизонтально {horizontal}");
                }
            }
        }
    }

    #[test]
    fn blur3_matches_reference() {
        let mut rng = Lcg(2);
        for &(gw, gh) in &GRID_SIZES {
            for &r in &RADII {
                let px = rng.grid(gw * gh);
                let mut expected = px.clone();
                blur3_reference(&mut expected, gw, gh, r);
                let mut actual = px.clone();
                blur3(&mut actual, gw, gh, r);
                assert_eq!(actual, expected, "сетка {gw}x{gh}, радиус {r}");
            }
        }
    }

    #[test]
    fn upscale_matches_reference() {
        let mut rng = Lcg(3);
        for &(gw, gh) in &GRID_SIZES {
            let px = rng.grid(gw * gh);
            for &(ow, oh) in &[(1usize, 1usize), (2, 1), (1, 7), (5, 3), (gw * 3 + 1, gh * 2), (61, 29)] {
                let expected = upscale_reference(&px, gw, gh, ow, oh);
                let actual = upscale_rgb(&px, gw, gh, ow, oh);
                let expected_rgb: Vec<u8> = expected.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
                assert_eq!(actual.as_bytes().len(), expected_rgb.len(), "сетка {gw}x{gh} → {ow}x{oh}");
                for (i, (&a, &e)) in actual.as_bytes().iter().zip(&expected_rgb).enumerate() {
                    assert!(a.abs_diff(e) <= 1, "сетка {gw}x{gh} → {ow}x{oh}, байт {i}: {a} vs {e}");
                }
            }
        }
    }

    #[test]
    fn pipeline_matches_reference_on_random_images() {
        let mut rng = Lcg(4);
        for &(w, h) in &[(1usize, 1usize), (3, 2), (77, 41), (200, 131), (1296, 39)] {
            let rgba = rng.bytes(w * h * 4);
            let gw = 128usize.min(w);
            let gh = (h * gw / w).max(1);
            let mut expected = downscale(&rgba, w, h, (0, 0, w, h), gw, gh);
            blur3_reference(&mut expected, gw, gh, 2);
            let mut actual = downscale(&rgba, w, h, (0, 0, w, h), gw, gh);
            blur3(&mut actual, gw, gh, 2);
            assert_eq!(actual, expected, "кадр {w}x{h}");
        }
    }

    #[test]
    fn blur_keeps_flat_color_and_softens_edges() {
        let (w, h) = (64usize, 64usize);
        let rgba = halves(w, h);
        let mut px = downscale(&rgba, w, h, (0, 0, w, h), SIDE, SIDE);
        assert_eq!(px[0], [200, 0, 0]);
        blur3(&mut px, SIDE, SIDE, RADIUS);
        // дальний край остаётся своего цвета, у шва цвета смешались
        assert!(px[0][0] > 150 && px[0][2] < 50);
        let seam = px[SIDE / 2];
        assert!(seam[0] > 40 && seam[2] > 40);
        let big = upscale_rgb(&px, SIDE, SIDE, OUT, OUT);
        assert_eq!(big.as_bytes().len(), OUT * OUT * 3);
        assert_eq!(&big.as_bytes()[..3], &[px[0][0] as u8, px[0][1] as u8, px[0][2] as u8]);
    }

    #[test]
    fn veil_is_baked_into_pixels() {
        let buf = SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(&[200, 100, 0, 0, 0, 0], 2, 1);
        let img = veiled(&Image::from_rgb8(buf), slint::Color::from_rgb_u8(0, 0, 255), 0.5).expect("картинка");
        let px = img.to_rgb8().expect("пиксели");
        assert_eq!(px.as_bytes(), &[100, 50, 128, 0, 0, 128]);
    }

    #[test]
    fn solid_color_survives_downscale_and_upscale() {
        let color = [137u8, 64, 211];
        let (w, h) = (193usize, 127usize);
        let rgba: Vec<u8> = [color[0], color[1], color[2], 255].repeat(w * h);
        let grid = downscale(&rgba, w, h, (0, 0, w, h), 17, 11);
        let out = upscale_rgb(&grid, 17, 11, 211, 139);
        for px in out.as_bytes().chunks_exact(3) {
            for ch in 0..3 {
                assert!(px[ch].abs_diff(color[ch]) <= 1, "канал {ch}: {} != {}", px[ch], color[ch]);
            }
        }
    }
}
