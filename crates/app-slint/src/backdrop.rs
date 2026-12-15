//! Размытые картинки для «стекла»: фон из обложки трека и «матовое стекло» под меню и окнами.
//!
//! Software-рендерер Slint не умеет размытие, поэтому делаем его сами: картинка уменьшается
//! усреднением до маленькой сетки и размывается трижды box-фильтром (≈ гауссово размытие),
//! потом растягивается билинейно. Slint показывает результат как обычную картинку — кадры
//! ничего не стоят. Работа — доли миллисекунды (обложка) или несколько мс (кадр окна),
//! один раз на смену обложки или открытие меню.

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

/// Сторона уменьшенной обложки.
const SIDE: usize = 48;
/// Радиус box-фильтра обложки (три прохода).
const RADIUS: usize = 4;
/// Сторона итоговой картинки обложки: растягиваем сами (билинейно) — software-рендерер масштабирует
/// без сглаживания, и 48 px на весь экран превращаются в заметные квадраты.
const OUT: usize = 320;

/// Ширина сетки для кадра окна: ~20 px окна на ячейку при 2560 px.
const FRAME_GRID_W: usize = 128;
/// Радиус box-фильтра кадра окна (три прохода): мягко, но крупные пятна угадываются.
const FRAME_RADIUS: usize = 2;
/// Ширина итоговой картинки кадра окна.
const FRAME_OUT_W: usize = 640;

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
    let bytes = upscale(&px, SIDE, SIDE, OUT, OUT);
    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&bytes, OUT as u32, OUT as u32);
    Some(Image::from_rgba8(buf))
}

/// «Матовое стекло» из снимка окна: размытая копия кадра того же соотношения сторон.
pub fn frosted_frame(frame: &SharedPixelBuffer<Rgba8Pixel>) -> Option<Image> {
    let (w, h) = (frame.width() as usize, frame.height() as usize);
    if w == 0 || h == 0 {
        return None;
    }
    let gw = FRAME_GRID_W.min(w);
    let gh = (h * gw / w).max(1);
    let mut px = downscale(frame.as_bytes(), w, h, (0, 0, w, h), gw, gh);
    blur3(&mut px, gw, gh, FRAME_RADIUS);
    let ow = FRAME_OUT_W.min(w);
    let oh = (h * ow / w).max(1);
    let bytes = upscale(&px, gw, gh, ow, oh);
    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&bytes, ow as u32, oh as u32);
    Some(Image::from_rgba8(buf))
}

/// Три прохода box-фильтра по строкам и столбцам.
fn blur3(px: &mut [[u32; 3]], gw: usize, gh: usize, radius: usize) {
    for _ in 0..3 {
        box_blur(px, gw, gh, radius, true);
        box_blur(px, gw, gh, radius, false);
    }
}

/// Билинейное растяжение сетки gw×gh → ow×oh в RGBA.
fn upscale(px: &[[u32; 3]], gw: usize, gh: usize, ow: usize, oh: usize) -> Vec<u8> {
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

/// Усреднение прямоугольника `crop` = (x, y, ширина, высота) картинки w×h в сетку gw×gh.
fn downscale(rgba: &[u8], w: usize, h: usize, crop: (usize, usize, usize, usize), gw: usize, gh: usize) -> Vec<[u32; 3]> {
    let (ox, oy, cw, ch) = crop;
    let mut out = vec![[0u32; 3]; gw * gh];
    for (cell, o) in out.iter_mut().enumerate() {
        let (cx, cy) = (cell % gw, cell / gw);
        let (x0, x1) = (ox + cx * cw / gw, ox + ((cx + 1) * cw / gw).max(cx * cw / gw + 1));
        let (y0, y1) = (oy + cy * ch / gh, oy + ((cy + 1) * ch / gh).max(cy * ch / gh + 1));
        let (mut sum, mut n) = ([0u64; 3], 0u64);
        for y in y0..y1.min(h) {
            for x in x0..x1.min(w) {
                let i = (y * w + x) * 4;
                sum[0] += u64::from(rgba[i]);
                sum[1] += u64::from(rgba[i + 1]);
                sum[2] += u64::from(rgba[i + 2]);
                n += 1;
            }
        }
        if n > 0 {
            *o = [(sum[0] / n) as u32, (sum[1] / n) as u32, (sum[2] / n) as u32];
        }
    }
    out
}

/// Один проход box-фильтра по строкам (`horizontal`) или столбцам сетки gw×gh; края зажаты.
fn box_blur(px: &mut [[u32; 3]], gw: usize, gh: usize, radius: usize, horizontal: bool) {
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
        let big = upscale(&px, SIDE, SIDE, OUT, OUT);
        assert_eq!(big.len(), OUT * OUT * 4);
        assert_eq!(&big[..3], &[px[0][0] as u8, px[0][1] as u8, px[0][2] as u8]);
    }

    #[test]
    fn frosted_frame_keeps_aspect_and_colors() {
        let (w, h) = (1296usize, 839usize);
        let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&halves(w, h), w as u32, h as u32);
        let img = frosted_frame(&buf).expect("картинка");
        let out = img.to_rgba8().expect("пиксели");
        assert_eq!(out.width() as usize, FRAME_OUT_W);
        assert_eq!(out.height() as usize, h * FRAME_OUT_W / w);
        let px = out.as_slice();
        // левый край красный, правый синий, в середине смесь
        assert!(px[0].r > 150 && px[0].b < 50);
        assert!(px[FRAME_OUT_W - 1].b > 150 && px[FRAME_OUT_W - 1].r < 50);
        let mid = px[FRAME_OUT_W / 2];
        assert!(mid.r > 40 && mid.b > 40);
    }
}
