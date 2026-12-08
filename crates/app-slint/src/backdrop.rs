//! Размытый фон экрана «Сейчас играет» из обложки трека.
//!
//! Software-рендерер Slint не умеет размытие, поэтому делаем его сами: обложка уменьшается
//! усреднением до маленького квадрата и размывается трижды box-фильтром (≈ гауссово размытие).
//! Slint растягивает такую картинку на весь экран со сглаживанием — получается мягкое цветное
//! пятно. Работа — доли миллисекунды, один раз на смену обложки.

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

/// Сторона уменьшенной картинки.
const SIDE: usize = 48;
/// Радиус box-фильтра (три прохода).
const RADIUS: usize = 4;
/// Сторона итоговой картинки: растягиваем сами (билинейно) — software-рендерер масштабирует
/// без сглаживания, и 48 px на весь экран превращаются в заметные квадраты.
const OUT: usize = 320;

/// Размытая копия обложки или `None`, если у картинки нет пикселей в памяти.
pub fn blurred(img: &Image) -> Option<Image> {
    let src = img.to_rgba8()?;
    let (w, h) = (src.width() as usize, src.height() as usize);
    if w == 0 || h == 0 {
        return None;
    }
    let mut px = downscale(src.as_bytes(), w, h);
    for _ in 0..3 {
        box_blur(&mut px, true);
        box_blur(&mut px, false);
    }
    let bytes = upscale(&px);
    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&bytes, OUT as u32, OUT as u32);
    Some(Image::from_rgba8(buf))
}

/// Билинейное растяжение SIDE×SIDE → OUT×OUT в RGBA.
fn upscale(px: &[[u32; 3]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(OUT * OUT * 4);
    let scale = (SIDE - 1) as f32 / (OUT - 1) as f32;
    for y in 0..OUT {
        let fy = y as f32 * scale;
        let (y0, ty) = (fy as usize, fy.fract());
        let y1 = (y0 + 1).min(SIDE - 1);
        for x in 0..OUT {
            let fx = x as f32 * scale;
            let (x0, tx) = (fx as usize, fx.fract());
            let x1 = (x0 + 1).min(SIDE - 1);
            let (a, b, c, d) = (px[y0 * SIDE + x0], px[y0 * SIDE + x1], px[y1 * SIDE + x0], px[y1 * SIDE + x1]);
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

/// Усреднение в квадрат SIDE×SIDE (центральная квадратная часть, если картинка не квадратная).
fn downscale(rgba: &[u8], w: usize, h: usize) -> Vec<[u32; 3]> {
    let side = w.min(h);
    let (ox, oy) = ((w - side) / 2, (h - side) / 2);
    let mut out = vec![[0u32; 3]; SIDE * SIDE];
    for (cell, o) in out.iter_mut().enumerate() {
        let (cx, cy) = (cell % SIDE, cell / SIDE);
        let (x0, x1) = (ox + cx * side / SIDE, ox + ((cx + 1) * side / SIDE).max(cx * side / SIDE + 1));
        let (y0, y1) = (oy + cy * side / SIDE, oy + ((cy + 1) * side / SIDE).max(cy * side / SIDE + 1));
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

/// Один проход box-фильтра по строкам (`horizontal`) или столбцам; края зажаты.
fn box_blur(px: &mut [[u32; 3]], horizontal: bool) {
    let src = px.to_vec();
    let at = |line: usize, k: usize| if horizontal { line * SIDE + k } else { k * SIDE + line };
    let span = (2 * RADIUS + 1) as u32;
    for line in 0..SIDE {
        for k in 0..SIDE {
            let mut acc = [0u32; 3];
            for d in 0..=2 * RADIUS {
                let j = (k + d).saturating_sub(RADIUS).min(SIDE - 1);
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

    #[test]
    fn blur_keeps_flat_color_and_softens_edges() {
        // левая половина красная, правая синяя
        let (w, h) = (64usize, 64usize);
        let mut rgba = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                rgba[i..i + 4].copy_from_slice(if x < w / 2 { &[200, 0, 0, 255] } else { &[0, 0, 200, 255] });
            }
        }
        let mut px = downscale(&rgba, w, h);
        assert_eq!(px[0], [200, 0, 0]);
        for _ in 0..3 {
            box_blur(&mut px, true);
            box_blur(&mut px, false);
        }
        // дальний край остаётся своего цвета, у шва цвета смешались
        assert!(px[0][0] > 150 && px[0][2] < 50);
        let seam = px[SIDE / 2];
        assert!(seam[0] > 40 && seam[2] > 40);
        let big = upscale(&px);
        assert_eq!(big.len(), OUT * OUT * 4);
        assert_eq!(&big[..3], &[px[0][0] as u8, px[0][1] as u8, px[0][2] as u8]);
    }
}
