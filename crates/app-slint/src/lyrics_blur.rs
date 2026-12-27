//! Картинки строк текста песни для большого экрана «Сейчас играет».
//!
//! Все строки, и активная тоже, рисуются готовыми картинками одного растеризатора (ab_glyph):
//! чёткая и три степени размытия. Смена размытия при переходе строки — плавное перетекание соседних
//! уровней друг в друга (буквы на всех уровнях стоят в одних и тех же местах). Раньше активная строка была
//! текстом Slint, а размытая — картинкой: начертания чуть не совпадали, и «вход в размытие» был заметен.
//! Строки растеризуются один раз на текст и масштаб окна, размытие — три прохода box-blur (≈ гаусс).
//! Картинки белые, цвет и прозрачность задаёт Slint (`colorize`).

use ab_glyph::{point, Font, FontVec, PxScale, ScaleFont};
use slint::{Rgba8Pixel, SharedPixelBuffer};

/// Размер неактивной строки (логические px) — база, к которой приводятся все картинки (lyrics.slint).
pub const LINE_PX: f32 = 34.0;
/// Размер активной строки: чёткая картинка рисуется в нём, чтобы при росте строка не мылилась.
pub const ACTIVE_PX: f32 = 44.0;
/// Радиусы размытия (логические px при размере LINE_PX): соседняя строка, через одну, дальние.
const RADII: [f32; 3] = [1.2, 2.6, 4.6];
/// Плотность размытых уровней относительно экрана: слабое — полная (видно чёткость краёв),
/// средний и сильный — половина (размытые края скрывают растяжение, памяти вчетверо меньше).
const BLUR_DENSITY_K: [f32; 3] = [1.0, 0.5, 0.5];
/// Поле вокруг текста (логические px при LINE_PX): с запасом под самое сильное размытие.
pub const MARGIN: f32 = 14.0;
/// Высота одной строки текста в списке и добавка за каждый следующий ряд перенесённой строки (логические px).
const SLOT_PX: f32 = 72.0;
const ROW_PX: f32 = 50.0;
/// Самая широкая картинка (px): длинные строки дальше всё равно уходят за край области текста.
const MAX_WIDTH: usize = 4096;

/// Картинка уровня и её плотность: пикселей картинки на логический px при размере LINE_PX.
pub struct Picture {
    pub buf: SharedPixelBuffer<Rgba8Pixel>,
    pub density: f32,
}

/// Картинки одной строки: чёткая и три уровня размытия (по возрастанию).
pub struct LinePictures {
    pub sharp: Picture,
    pub blur: [Picture; 3],
}

/// Ряд перенесённой строки: текст, ширина рядов до него и своя (логические px при размере LINE_PX).
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub text: String,
    pub before: f32,
    pub width: f32,
    /// Правый край каждой буквы (без пробелов) от начала ряда: по ним заливка идёт слово за словом.
    pub edges: Vec<f32>,
}

/// Доля строки, которую занимают первые `n` букв (без пробелов). `None` — рядов нет.
pub fn fraction(rows: &[Row], n: usize) -> Option<f32> {
    let last = rows.last()?;
    let total = last.before + last.width;
    let mut left = n;
    let mut x = 0.0;
    for r in rows {
        if left == 0 {
            break;
        }
        x = r.before + r.edges.get(left - 1).copied().unwrap_or(r.width);
        left = left.saturating_sub(r.edges.len());
    }
    (total > 0.0).then(|| (x / total).min(1.0))
}

/// Всё для показа текста: картинки строк и их ряды (у пустой строки рядов нет).
pub struct Rendered {
    pub pictures: Vec<Option<LinePictures>>,
    pub rows: Vec<Vec<Row>>,
}

/// Верх и высота каждой строки в списке (логические px): перенесённые строки выше.
pub fn slots(rows: &[Vec<Row>]) -> Vec<(f32, f32)> {
    let mut top = 0.0;
    rows.iter()
        .map(|r| {
            let h = SLOT_PX + ROW_PX * r.len().saturating_sub(1) as f32;
            let slot = (top, h);
            top += h;
            slot
        })
        .collect()
}

/// Иероглифы и кана пишутся без пробелов: строку можно разорвать между любыми двумя.
fn is_cjk(c: char) -> bool {
    matches!(c, '\u{2E80}'..='\u{9FFF}' | '\u{AC00}'..='\u{D7AF}' | '\u{F900}'..='\u{FAFF}' | '\u{FF00}'..='\u{FFEF}')
}

/// Знаки, с которых ряд не начинают.
fn sticks_to_previous(c: char) -> bool {
    matches!(c, ',' | '.' | '!' | '?' | ':' | ';' | ')' | '、' | '。' | '，' | '！' | '？' | '」' | '』' | '）' | 'ー' | '…')
}

/// Делит строку на ряды не шире `max` (`advance(пред., символ)` — шаг символа с кернингом). Рвём по пробелу,
/// после дефиса или между иероглифами; слово, которое одно шире ряда, — по буквам.
fn wrap(text: &str, max: f32, advance: impl Fn(Option<char>, char) -> f32) -> Vec<String> {
    let chars: Vec<char> = text.trim().chars().collect();
    let mut rows = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let mut width = 0.0;
        let mut cut = None;
        let mut end = chars.len();
        for i in start..chars.len() {
            let c = chars[i];
            let prev = (i > start).then(|| chars[i - 1]);
            if let Some(p) = prev
                && c != ' '
                && (p == ' ' || p == '-' || ((is_cjk(p) || is_cjk(c)) && !sticks_to_previous(c)))
            {
                cut = Some(i);
            }
            width += advance(prev, c);
            // пробел в конце ряда места не занимает
            if width > max && i > start && c != ' ' {
                end = cut.unwrap_or(i);
                break;
            }
        }
        rows.push(chars[start..end].iter().collect::<String>().trim().to_owned());
        start = end;
        while start < chars.len() && chars[start] == ' ' {
            start += 1;
        }
    }
    rows
}

/// Ряды строки для ширины `width` (логические px, по размеру активной строки; 0 — без переноса).
fn rows_of(font: &FontVec, text: &str, width: f32) -> Vec<Row> {
    let em = font.units_per_em().unwrap_or(1000.0);
    let sf = font.as_scaled(PxScale::from(LINE_PX * font.height_unscaled() / em));
    let advance = |prev: Option<char>, c: char| {
        let id = font.glyph_id(c);
        sf.h_advance(id) + prev.map_or(0.0, |p| sf.kern(font.glyph_id(p), id))
    };
    let max = if width > 0.0 { width * LINE_PX / ACTIVE_PX } else { f32::INFINITY };
    let mut before = 0.0;
    wrap(text, max, advance)
        .into_iter()
        .map(|text| {
            let (mut prev, mut width, mut edges) = (None, 0.0, Vec::new());
            for c in text.chars() {
                width += advance(prev.replace(c), c);
                if !c.is_whitespace() {
                    edges.push(width);
                }
            }
            let row = Row { text, before, width, edges };
            before += width;
            row
        })
        .collect()
}

/// Шрифт строк: Microsoft YaHei (как `Fonts.meta`; полужирное начертание), иначе встроенный Inter.
/// Читается заново на каждый `render()` и освобождается по выходу: иначе ~17 МБ висели бы в памяти
/// до закрытия программы ради редкой отрисовки строк на фоновом потоке.
fn font() -> Option<FontVec> {
    let dir = std::env::var_os("WINDIR").map(std::path::PathBuf::from).unwrap_or_else(|| "C:\\Windows".into());
    for name in ["msyhbd.ttc", "msyh.ttc", "segoeuib.ttf"] {
        if let Ok(bytes) = std::fs::read(dir.join("Fonts").join(name)) {
            if let Ok(f) = FontVec::try_from_vec_and_index(bytes, 0) {
                return Some(f);
            }
        }
    }
    FontVec::try_from_vec(include_bytes!("../assets/fonts/Inter.ttf").to_vec()).ok()
}

/// Рисует все строки (пустые — `None`). `scale_factor` — физических px на логический, `width` — ширина области
/// текста (0 — не переносить), `old` — уже показанные ряды: если переносы те же, рисовать нечего (`None`).
/// Тяжёлая часть — вызывать из фонового потока. `cancelled` проверяется перед каждой строкой:
/// трек уже сменился — бросаем работу (`None`), а не досчитываем ненужные картинки.
pub fn render(
    lines: &[String],
    scale_factor: f32,
    width: f32,
    old: Option<&[Vec<Row>]>,
    cancelled: impl Fn() -> bool,
) -> Option<Rendered> {
    let blank = || Rendered { pictures: lines.iter().map(|_| None).collect(), rows: lines.iter().map(|_| Vec::new()).collect() };
    if lines.iter().all(|l| l.trim().is_empty()) {
        return Some(blank());
    }
    let sf = scale_factor.max(0.5);
    let Some(f) = font() else {
        return Some(blank());
    };
    let rows: Vec<Vec<Row>> = lines.iter().map(|l| rows_of(&f, l, width)).collect();
    if old.is_some_and(|o| o == rows) {
        return None;
    }
    let mut pictures = Vec::with_capacity(lines.len());
    for r in &rows {
        if cancelled() {
            return None;
        }
        pictures.push(render_line(&f, r, sf));
    }
    Some(Rendered { pictures, rows })
}

fn render_line(font: &FontVec, rows: &[Row], sf: f32) -> Option<LinePictures> {
    if rows.is_empty() {
        return None;
    }
    // чёткая: шрифт ACTIVE_PX в физических px; плотность при базовом размере — с поправкой ACTIVE/LINE
    let sharp_density = sf * ACTIVE_PX / LINE_PX;
    let sharp = rasterize(font, rows, sharp_density, 0.0)?;
    let mut blur = Vec::with_capacity(3);
    for (r, k) in RADII.iter().zip(BLUR_DENSITY_K) {
        let density = (sf * k).max(0.5);
        blur.push(rasterize(font, rows, density, r * density)?);
    }
    let blur: [Picture; 3] = blur.try_into().ok()?;
    Some(LinePictures { sharp, blur })
}

/// Маска строки (все её ряды друг под другом) при плотности `density` (кегль LINE_PX·density, поле
/// MARGIN·density) и размытие `radius_px`.
fn rasterize(font: &FontVec, rows: &[Row], density: f32, radius_px: f32) -> Option<Picture> {
    let px = LINE_PX * density;
    let margin = (MARGIN * density).round() as usize;
    // PxScale у ab_glyph — высота строки (ascent − descent), а font-size у Slint — кегль (em)
    let em = font.units_per_em().unwrap_or(1000.0);
    let scale = PxScale::from(px * font.height_unscaled() / em);
    let sf = font.as_scaled(scale);
    let ascent = sf.ascent();
    let descent = sf.descent();
    let mut widest = 0.0f32;
    let mut glyphs = Vec::new();
    for (n, row) in rows.iter().enumerate() {
        let baseline = ascent + n as f32 * (ascent - descent);
        let mut caret = 0.0f32;
        let mut prev = None;
        for c in row.text.chars() {
            let id = font.glyph_id(c);
            if let Some(p) = prev {
                caret += sf.kern(p, id);
            }
            glyphs.push(id.with_scale_and_position(scale, point(caret, baseline)));
            caret += sf.h_advance(id);
            prev = Some(id);
        }
        widest = widest.max(caret);
    }
    let w = (widest.ceil() as usize + 2 * margin).min(MAX_WIDTH);
    let h = ((ascent - descent) * rows.len() as f32).ceil() as usize + 2 * margin;
    if w <= 2 * margin || h == 0 {
        return None;
    }
    let mut mask = vec![0u8; w * h];
    for g in glyphs {
        let Some(og) = font.outline_glyph(g) else { continue };
        let b = og.px_bounds();
        og.draw(|x, y, c| {
            let px = b.min.x as i64 + x as i64 + margin as i64;
            let py = b.min.y as i64 + y as i64 + margin as i64;
            if px >= 0 && py >= 0 && (px as usize) < w && (py as usize) < h {
                let i = py as usize * w + px as usize;
                mask[i] = mask[i].max((c.clamp(0.0, 1.0) * 255.0) as u8);
            }
        });
    }
    let radius = radius_px.round() as usize;
    blur(&mut mask, w, h, radius);
    // размытие «размазывает» яркость: возвращаем часть, иначе дальние строки еле видны
    let gain = 1.0 + (radius as f32 / density).min(5.0) * 0.16;
    Some(Picture { buf: to_buffer(&mask, w, h, gain), density })
}

/// Белая картинка с альфой из маски; `gain` возвращает яркость, которую размытие «размазало».
fn to_buffer(mask: &[u8], w: usize, h: usize, gain: f32) -> SharedPixelBuffer<Rgba8Pixel> {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w as u32, h as u32);
    for (dst, &a) in buf.make_mut_slice().iter_mut().zip(mask) {
        *dst = Rgba8Pixel { r: 255, g: 255, b: 255, a: (a as f32 * gain).min(255.0) as u8 };
    }
    buf
}

/// Три прохода box-blur по горизонтали и вертикали — почти гауссово размытие.
fn blur(px: &mut [u8], w: usize, h: usize, radius: usize) {
    if radius == 0 {
        return;
    }
    let mut tmp = vec![0u8; px.len()];
    for _ in 0..3 {
        box_pass(px, &mut tmp, w, h, radius, true);
        box_pass(&tmp, px, w, h, radius, false);
    }
}

/// Скользящее среднее по окну 2r+1 вдоль строки (`horizontal`) или столбца; за краем — нули.
fn box_pass(src: &[u8], dst: &mut [u8], w: usize, h: usize, r: usize, horizontal: bool) {
    let (len, count, step, stride) = if horizontal { (w, h, 1, w) } else { (h, w, w, 1) };
    let win = (2 * r + 1) as u32;
    for line in 0..count {
        let base = line * stride;
        let at = |i: usize| src[base + i * step] as u32;
        let mut sum: u32 = (0..=r.min(len - 1)).map(at).sum();
        for i in 0..len {
            dst[base + i * step] = (sum / win) as u8;
            if i + r + 1 < len {
                sum += at(i + r + 1);
            }
            if i >= r {
                sum -= at(i - r);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blur_softens_edges_and_keeps_far_pixels_empty() {
        let (w, h) = (31, 31);
        let mut px = vec![0u8; w * h];
        for y in 12..19 {
            for x in 12..19 {
                px[y * w + x] = 255;
            }
        }
        blur(&mut px, w, h, 2);
        let at = |x: usize, y: usize| px[y * w + x];
        assert!(at(15, 15) > 150, "середина остаётся яркой");
        assert!(at(10, 15) > 0 && at(10, 15) < at(15, 15), "край размыт наружу");
        assert_eq!(at(0, 0), 0, "далеко от пятна — пусто");
    }

    #[test]
    fn empty_lines_have_no_picture() {
        let out = render(&["".into(), "   ".into()], 1.0, 0.0, None, || false).unwrap();
        assert!(out.pictures.iter().all(Option::is_none));
    }

    #[test]
    fn levels_share_geometry_at_base_size() {
        if font().is_none() {
            return;
        }
        let out = render(&["Hello world".into()], 1.0, 0.0, None, || false).unwrap();
        let line = out.pictures[0].as_ref().expect("строка нарисована");
        // в логических px при базовом размере ширина у всех уровней одна (с точностью до округления)
        let logical = |p: &Picture| p.buf.width() as f32 / p.density;
        let base = logical(&line.sharp);
        for p in &line.blur {
            assert!((logical(p) - base).abs() < 3.0, "{} vs {}", logical(p), base);
            assert!(p.buf.as_slice().iter().any(|px| px.a > 0));
        }
    }

    /// Каждый символ шириной 1: переносы видны прямо по числу букв.
    fn wrap10(text: &str) -> Vec<String> {
        wrap(text, 10.0, |_, _| 1.0)
    }

    #[test]
    fn fraction_counts_letters_across_rows() {
        let row = |text: &str, before: f32, edges: &[f32]| Row { text: text.into(), before, width: edges[edges.len() - 1], edges: edges.to_vec() };
        let rows = [row("a b", 0.0, &[10.0, 30.0]), row("c", 30.0, &[10.0])];
        let at: Vec<f32> = (0..5).map(|n| fraction(&rows, n).unwrap()).collect();
        assert_eq!(at, [0.0, 0.25, 0.75, 1.0, 1.0]);
        assert_eq!(fraction(&[], 1), None);
    }

    #[test]
    fn long_line_wraps_by_words() {
        assert_eq!(wrap10("short"), ["short"]);
        assert_eq!(wrap10("one two three four"), ["one two", "three four"]);
        // ровно по ширине; пробел в конце ряда не считается
        assert_eq!(wrap10("aaaaa bbbb cc"), ["aaaaa bbbb", "cc"]);
        assert_eq!(wrap10("half-finished"), ["half-", "finished"]);
        // слово шире ряда рвётся по буквам, иначе его не показать
        assert_eq!(wrap10("abcdefghijklm no"), ["abcdefghij", "klm no"]);
        assert!(wrap10("   ").is_empty());
    }

    #[test]
    fn cjk_wraps_between_characters_but_not_before_punctuation() {
        assert_eq!(wrap10("一二三四五六七八九十百"), ["一二三四五六七八九十", "百"]);
        assert_eq!(wrap10("一二三四五六七八九十。"), ["一二三四五六七八九", "十。"]);
    }

    #[test]
    fn wrapped_line_is_taller_and_same_breaks_are_not_redrawn() {
        let lines = ["But liquor's making the trip quicker, so why the complaints?".to_owned(), String::new(), "Hi".to_owned()];
        let one = render(&lines, 1.0, 0.0, None, || false).unwrap();
        assert_eq!(one.rows[0].len(), 1);
        let two = render(&lines, 1.0, 700.0, None, || false).unwrap();
        assert!(two.rows[0].len() >= 2);
        for r in &two.rows[0] {
            assert!(r.width * ACTIVE_PX / LINE_PX <= 700.0, "ряд помещается: {r:?}");
        }
        let words: Vec<&str> = two.rows[0].iter().map(|r| r.text.as_str()).collect();
        assert_eq!(words.join(" "), lines[0], "слова целы");
        let h = |r: &Rendered| r.pictures[0].as_ref().unwrap().sharp.buf.height();
        assert!(h(&two) > h(&one));
        let s = slots(&two.rows);
        assert_eq!(s[0].1, SLOT_PX + ROW_PX * (two.rows[0].len() - 1) as f32);
        assert_eq!((s[1].0, s[2].0), (s[0].1, s[0].1 + SLOT_PX));
        assert!(render(&lines, 1.0, 701.0, Some(&two.rows), || false).is_none());
    }
}
