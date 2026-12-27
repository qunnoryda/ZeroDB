//! Дисковый кеш обложек.
//!
//! Ключ — BLAKE3 от исходных байт изображения. Миниатюры: 64 и 128 px — PNG (мелкие, без
//! артефактов на тонких линиях), 256 и 512 px — JPEG q85 (компактнее при большом размере).
//! Раскладка: `<root>/<первые 2 hex>/<key>_<size>.<png|jpg>`; акцент — `<key>.accent` (hex `RRGGBB`).
//! Все файлы пишутся через `<имя>.part` + `rename`, поэтому наполовину записанной миниатюры не бывает.
//! Миниатюры никогда не увеличиваются: если оригинал меньше `size`, файл содержит оригинал.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result, bail};
use core_model::CoverKey;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{DynamicImage, ImageReader};
use std::io::Cursor;

/// Максимальный размер исходного файла обложки.
const MAX_INPUT_BYTES: usize = 40 * 1024 * 1024;
/// Максимальная сторона исходного изображения.
const MAX_DIMENSION: u32 = 8000;
/// Ступени миниатюр (по возрастанию) и формат каждой.
const SIZES: [(u32, Format); 4] = [
    (64, Format::Png),
    (128, Format::Png),
    (256, Format::Jpeg),
    (512, Format::Jpeg),
];
const JPEG_QUALITY: u8 = 85;
/// Сколько ключей с полным набором миниатюр помним в памяти; при переполнении память очищается.
const KNOWN_LIMIT: usize = 16_384;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Format {
    Png,
    Jpeg,
}

impl Format {
    fn ext(self) -> &'static str {
        match self {
            Format::Png => "png",
            Format::Jpeg => "jpg",
        }
    }
}

/// Дисковое хранилище миниатюр обложек.
///
/// Клоны делят память о ключах, у которых на диске уже лежат все миниатюры: для них
/// [`CoverStore::thumbnail_path`] отдаёт путь без обращений к диску.
#[derive(Clone, Debug)]
pub struct CoverStore {
    root: PathBuf,
    /// Ключ -> уже известный акцент (`None`, если полнота проверена через `contains`/`thumbnail_path`).
    known: Arc<Mutex<HashMap<String, Option<u32>>>>,
}

impl CoverStore {
    /// Создаёт каталог хранилища при необходимости.
    pub fn new(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root)
            .with_context(|| format!("создание каталога обложек {}", root.display()))?;
        Ok(Self { root, known: Arc::default() })
    }

    /// Сохраняет миниатюры и возвращает `(cover_key, accent_rgb)`, где `accent_rgb` = `0x00RRGGBB`.
    /// Если миниатюры и акцент уже есть на диске — изображение не декодируется.
    pub fn store(&self, image_bytes: &[u8]) -> Result<(CoverKey, u32)> {
        if image_bytes.len() > MAX_INPUT_BYTES {
            bail!("обложка больше {} МиБ", MAX_INPUT_BYTES / (1024 * 1024));
        }
        let key = blake3::hash(image_bytes).to_hex().to_string();
        if let Some(accent) = self.known_accent(&key) {
            return Ok((CoverKey(key), accent));
        }
        let dir = self.dir_for(&key);
        let accent_path = dir.join(format!("{key}.accent"));

        if let Some(accent) = read_accent(&accent_path)
            && SIZES
                .iter()
                .all(|&(size, fmt)| self.file_path(&key, size, fmt).is_file())
        {
            self.remember(&key, Some(accent));
            return Ok((CoverKey(key), accent));
        }

        let reader = ImageReader::new(Cursor::new(image_bytes)).with_guessed_format()?;
        let format = reader.format();
        let (w, h) = reader
            .into_dimensions()
            .context("не удалось прочитать размеры обложки")?;
        if w > MAX_DIMENSION || h > MAX_DIMENSION {
            bail!("обложка {w}x{h} превышает {MAX_DIMENSION} px");
        }
        let format = format.context("не удалось определить формат обложки")?;
        let img = ImageReader::with_format(Cursor::new(image_bytes), format)
            .decode()
            .context("не удалось декодировать обложку")?;

        fs::create_dir_all(&dir).with_context(|| format!("создание {}", dir.display()))?;
        // Идём по убыванию (512 -> 256 -> 128 -> 64), уменьшая каждую следующую из предыдущей.
        let mut current = img;
        for (size, fmt) in SIZES.into_iter().rev() {
            if current.width().max(current.height()) > size {
                current = current.thumbnail(size, size);
            }
            let mut buf = Vec::new();
            match fmt {
                Format::Png => current.write_with_encoder(PngEncoder::new(&mut buf))?,
                Format::Jpeg => current
                    .to_rgb8()
                    .write_with_encoder(JpegEncoder::new_with_quality(&mut buf, JPEG_QUALITY))?,
            }
            atomic_write(&self.file_path(&key, size, fmt), &buf)?;
        }

        // accent_rgb усредняет цвета по 16×16, поэтому достаточно самой маленькой миниатюры.
        let accent = accent_rgb(&current);
        atomic_write(&accent_path, format!("{accent:06x}").as_bytes())?;
        self.remember(&key, Some(accent));
        Ok((CoverKey(key), accent))
    }

    /// Есть ли на диске полный набор миниатюр для ключа.
    pub fn contains(&self, key: &CoverKey) -> bool {
        is_valid_key(&key.0) && (self.is_known(&key.0) || self.check_complete(&key.0))
    }

    /// Путь к наименьшей миниатюре с размером ≥ `bucket_px`; если таких нет — к самой большой.
    pub fn thumbnail_path(&self, key: &CoverKey, bucket_px: u16) -> Option<PathBuf> {
        if !is_valid_key(&key.0) {
            return None;
        }
        // Обычный случай: store() пишет все ступени, поэтому путь известен без проверки диска.
        if self.is_known(&key.0) || self.check_complete(&key.0) {
            let &(size, fmt) = SIZES
                .iter()
                .find(|(size, _)| *size >= u32::from(bucket_px))
                .unwrap_or(&SIZES[SIZES.len() - 1]);
            return Some(self.file_path(&key.0, size, fmt));
        }
        // Неполный набор (например, файлы удалены вручную) — берём то, что есть.
        let existing: Vec<(u32, PathBuf)> = SIZES
            .iter()
            .filter_map(|&(size, fmt)| {
                let p = self.file_path(&key.0, size, fmt);
                p.is_file().then_some((size, p))
            })
            .collect();
        existing
            .iter()
            .find(|(size, _)| *size >= u32::from(bucket_px))
            .or(existing.last())
            .map(|(_, p)| p.clone())
    }

    /// Проверяет диск один раз; полный набор запоминается.
    fn check_complete(&self, key: &str) -> bool {
        let complete = SIZES
            .iter()
            .all(|&(size, fmt)| self.file_path(key, size, fmt).is_file());
        if complete {
            self.remember(key, None);
        }
        complete
    }

    fn is_known(&self, key: &str) -> bool {
        self.known
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(key)
    }

    fn known_accent(&self, key: &str) -> Option<u32> {
        self.known
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .copied()
            .flatten()
    }

    fn remember(&self, key: &str, accent: Option<u32>) {
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        if known.len() >= KNOWN_LIMIT {
            known.clear();
        }
        match accent {
            Some(a) => {
                known.insert(key.to_owned(), Some(a));
            }
            None => {
                known.entry(key.to_owned()).or_insert(None);
            }
        }
    }

    fn dir_for(&self, key: &str) -> PathBuf {
        self.root.join(&key[..2])
    }

    fn file_path(&self, key: &str, size: u32, fmt: Format) -> PathBuf {
        self.dir_for(key)
            .join(format!("{key}_{size}.{}", fmt.ext()))
    }
}

fn is_valid_key(key: &str) -> bool {
    key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit())
}

fn read_accent(path: &Path) -> Option<u32> {
    let text = fs::read_to_string(path).ok()?;
    u32::from_str_radix(text.trim(), 16)
        .ok()
        .filter(|v| *v <= 0x00FF_FFFF)
}

/// Запись через `.part` и `rename`: читатель видит либо старый файл, либо полностью новый.
/// Имя временного файла уникально: два потока, сохраняющие одну обложку, не пишут в один `.part`
/// (иначе второй `rename` падает, а первый переносит файл, в который ещё пишет другой поток).
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut part = path.as_os_str().to_owned();
    part.push(format!(".{}.{n}.part", std::process::id()));
    let part = PathBuf::from(part);
    let result = fs::write(&part, bytes)
        .with_context(|| format!("запись {}", part.display()))
        .and_then(|()| {
            fs::rename(&part, path).with_context(|| format!("переименование в {}", path.display()))
        });
    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    result
}

/// Приглушённый акцент: среднее по уменьшенной до 16×16 картинке, затем HSL-ограничение.
fn accent_rgb(img: &DynamicImage) -> u32 {
    let small = img.thumbnail_exact(16, 16).to_rgb8();
    let (mut r, mut g, mut b) = (0u64, 0u64, 0u64);
    let mut n = 0u64;
    for p in small.pixels() {
        r += u64::from(p[0]);
        g += u64::from(p[1]);
        b += u64::from(p[2]);
        n += 1;
    }
    if n == 0 {
        return 0;
    }
    let avg = ((r / n) as u8, (g / n) as u8, (b / n) as u8);
    let (r, g, b) = mute(avg);
    (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)
}

/// Ограничивает насыщенность ≤ 0.45 и светлоту 0.25..0.55 (через HSL).
fn mute((r, g, b): (u8, u8, u8)) -> (u8, u8, u8) {
    let (r, g, b) = (
        f32::from(r) / 255.0,
        f32::from(g) / 255.0,
        f32::from(b) / 255.0,
    );
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    let d = max - min;
    let (h, s) = if d < 1e-6 {
        (0.0, 0.0)
    } else {
        let s = if l > 0.5 {
            d / (2.0 - max - min)
        } else {
            d / (max + min)
        };
        let h = if max == r {
            (g - b) / d + if g < b { 6.0 } else { 0.0 }
        } else if max == g {
            (b - r) / d + 2.0
        } else {
            (r - g) / d + 4.0
        };
        (h / 6.0, s)
    };
    let s = s.min(0.45);
    let l = l.clamp(0.25, 0.55);
    let (r, g, b) = hsl_to_rgb(h, s, l);
    (to_u8(r), to_u8(g), to_u8(b))
}

fn hsl_to_rgb(h: f32, s: f32, l: f32) -> (f32, f32, f32) {
    if s <= 0.0 {
        return (l, l, l);
    }
    let q = if l < 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let p = 2.0 * l - q;
    (
        hue_to_rgb(p, q, h + 1.0 / 3.0),
        hue_to_rgb(p, q, h),
        hue_to_rgb(p, q, h - 1.0 / 3.0),
    )
}

fn hue_to_rgb(p: f32, q: f32, mut t: f32) -> f32 {
    if t < 0.0 {
        t += 1.0;
    }
    if t > 1.0 {
        t -= 1.0;
    }
    if t < 1.0 / 6.0 {
        p + (q - p) * 6.0 * t
    } else if t < 0.5 {
        q
    } else if t < 2.0 / 3.0 {
        p + (q - p) * (2.0 / 3.0 - t) * 6.0
    } else {
        p
    }
}

fn to_u8(v: f32) -> u8 {
    (v * 255.0).round().clamp(0.0, 255.0) as u8
}

#[cfg(test)]
pub(crate) fn thumb_file(root: &Path, key: &str, size: u32) -> PathBuf {
    let fmt = SIZES
        .iter()
        .find(|(s, _)| *s == size)
        .map(|(_, f)| *f)
        .expect("известный размер");
    root.join(&key[..2])
        .join(format!("{key}_{size}.{}", fmt.ext()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageFormat;

    fn png_bytes(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(w, h, image::Rgb(rgb));
        let mut buf = Vec::new();
        DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        buf
    }

    #[test]
    fn store_creates_all_thumbnails_and_accent() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CoverStore::new(tmp.path().join("covers")).unwrap();
        let (key, accent) = store.store(&png_bytes(600, 600, [200, 40, 40])).unwrap();
        for size in [64, 128, 256, 512] {
            assert!(
                thumb_file(&store.root, &key.0, size).is_file(),
                "нет миниатюры {size}"
            );
        }
        assert_eq!(accent >> 24, 0);
        let r = (accent >> 16) & 0xFF;
        assert!(r > ((accent >> 8) & 0xFF), "красный доминирует");
        // Насыщенность ограничена: оттенок не должен быть почти чистым красным.
        assert!(r <= 0xB0, "акцент приглушён: {accent:06x}");
    }

    #[test]
    fn concurrent_store_of_same_cover_does_not_collide() {
        // Несколько потоков сохраняют одну обложку одновременно: все должны получить результат,
        // а миниатюра на диске — читаться целиком.
        let tmp = tempfile::tempdir().unwrap();
        let store = CoverStore::new(tmp.path()).unwrap();
        let bytes = png_bytes(300, 300, [10, 200, 30]);
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (s, b) = (store.clone(), bytes.clone());
                std::thread::spawn(move || s.store(&b))
            })
            .collect();
        let mut key = None;
        for h in handles {
            let (k, _) = h.join().unwrap().expect("параллельное сохранение обложки");
            key = Some(k);
        }
        let key = key.unwrap();
        image::open(thumb_file(tmp.path(), &key.0, 512)).expect("миниатюра читается целиком");
    }

    #[test]
    fn same_bytes_are_not_rewritten() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CoverStore::new(tmp.path()).unwrap();
        let bytes = png_bytes(300, 200, [10, 200, 30]);
        let (k1, a1) = store.store(&bytes).unwrap();
        let path = thumb_file(tmp.path(), &k1.0, 256);
        let mtime1 = fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        let (k2, a2) = store.store(&bytes).unwrap();
        assert_eq!(k1, k2);
        assert_eq!(a1, a2);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), mtime1);
    }

    #[test]
    fn small_image_is_not_upscaled() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CoverStore::new(tmp.path()).unwrap();
        let (key, _) = store.store(&png_bytes(100, 50, [1, 2, 3])).unwrap();
        let img = image::open(thumb_file(tmp.path(), &key.0, 512)).unwrap();
        assert_eq!(img.width(), 100);
        assert_eq!(img.height(), 50);
    }

    #[test]
    fn thumbnail_path_picks_bucket_or_largest() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CoverStore::new(tmp.path()).unwrap();
        let (key, _) = store.store(&png_bytes(600, 600, [90, 90, 200])).unwrap();
        let p = store.thumbnail_path(&key, 100).unwrap();
        assert_eq!(p, thumb_file(tmp.path(), &key.0, 128));
        let p = store.thumbnail_path(&key, 1000).unwrap();
        assert_eq!(p, thumb_file(tmp.path(), &key.0, 512));
        let bogus = CoverKey("../../etc/passwd".into());
        assert!(store.thumbnail_path(&bogus, 64).is_none());
    }

    #[test]
    fn known_key_needs_no_disk_and_partial_set_falls_back() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CoverStore::new(tmp.path()).unwrap();
        let (key, _) = store.store(&png_bytes(600, 600, [90, 90, 200])).unwrap();
        assert!(store.contains(&key));

        // Свежий экземпляр (как после перезапуска) узнаёт полный набор с диска.
        let fresh = CoverStore::new(tmp.path()).unwrap();
        fs::remove_file(thumb_file(tmp.path(), &key.0, 512)).unwrap();
        assert!(!fresh.contains(&key));
        assert_eq!(fresh.thumbnail_path(&key, 1000).unwrap(), thumb_file(tmp.path(), &key.0, 256));

        // Клоны делят память: у исходного экземпляра ключ уже известен.
        let clone = store.clone();
        assert_eq!(clone.thumbnail_path(&key, 64).unwrap(), thumb_file(tmp.path(), &key.0, 64));
        assert!(!CoverStore::new(tmp.path()).unwrap().contains(&CoverKey("ab".repeat(32))));
    }

    #[test]
    fn rejects_oversized_dimensions_and_garbage() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CoverStore::new(tmp.path()).unwrap();
        assert!(store.store(&png_bytes(8001, 1, [0, 0, 0])).is_err());
        assert!(store.store(b"not an image at all").is_err());
    }
}
