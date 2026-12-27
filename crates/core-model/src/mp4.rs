//! Починка длительности фрагментированного MP4 (SoundCloud HLS): правится только заголовок moov
//! в начале файла и `sidx` (превращается в `free`), размер файла не меняется.

use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Сколько байт в начале файла читаем как заголовки.
const HEAD_LEN: u64 = 1 << 20;

struct Atom {
    kind: [u8; 4],
    content: usize,
    end: usize,
}

/// Big-endian число из 2..8 байт.
fn be(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0u64, |acc, &b| (acc << 8) | u64::from(b))
}

/// Атомы MP4 в [start, end). Битый размер — обрыв списка.
fn atoms(buf: &[u8], start: usize, end: usize) -> Vec<Atom> {
    let mut out = Vec::new();
    let mut pos = start;
    while pos + 8 <= end {
        let mut size = be(&buf[pos..pos + 4]);
        let mut header = 8u64;
        if size == 1 && pos + 16 <= end {
            size = be(&buf[pos + 8..pos + 16]);
            header = 16;
        } else if size == 0 {
            size = (end - pos) as u64;
        }
        if size < header || size > (end - pos) as u64 {
            break;
        }
        let mut kind = [0u8; 4];
        kind.copy_from_slice(&buf[pos + 4..pos + 8]);
        out.push(Atom {
            kind,
            content: pos + header as usize,
            end: pos + size as usize,
        });
        pos += size as usize;
    }
    out
}

/// Смещения полей длительности в заголовке (версия 0 / 1) и шкала времени.
struct Field {
    scale_off: [usize; 2],
    dur_v0: usize,
    dur_v1: usize,
}

const MVHD: Field = Field { scale_off: [12, 20], dur_v0: 16, dur_v1: 24 };
const MDHD: Field = Field { scale_off: [12, 20], dur_v0: 16, dur_v1: 24 };
// tkhd: длительность в шкале фильма, своей шкалы нет
const TKHD: Field = Field { scale_off: [0, 0], dur_v0: 20, dur_v1: 28 };

/// Пишет полную длительность в поле заголовка. Возвращает шкалу времени поля.
/// `limit` — конец атома: поля, не умещающиеся в нём (битый файл), не трогаем.
fn put(
    head: &[u8],
    content: usize,
    limit: usize,
    field: &Field,
    scale: Option<u64>,
    seconds: f64,
    patches: &mut Vec<(u64, Vec<u8>)>,
) -> Option<u64> {
    let version = *head.get(content)?;
    if version > 1 {
        return None;
    }
    let v = usize::from(version);
    let (dur_off, dur_width) = if version == 1 {
        (field.dur_v1, 8)
    } else {
        (field.dur_v0, 4)
    };
    if content + dur_off + dur_width > limit {
        return None;
    }
    let sc = match scale {
        Some(s) => s,
        None => {
            let off = content + field.scale_off[v];
            if off + 4 > limit {
                return None;
            }
            be(head.get(off..off + 4)?)
        }
    };
    if sc == 0 {
        return None;
    }
    let value = (seconds * sc as f64).round() as u64;
    let at = (content + dur_off) as u64;
    if version == 1 {
        patches.push((at, value.to_be_bytes().to_vec()));
    } else {
        patches.push((at, (value.min(0xFFFF_FFFF) as u32).to_be_bytes().to_vec()));
    }
    Some(sc)
}

/// Правки заголовка moov (смещение в файле, байты). Пусто, если moov нет или нет mvex.
fn header_patches(head: &[u8], seconds: f64) -> Vec<(u64, Vec<u8>)> {
    let Some(moov) = atoms(head, 0, head.len()).into_iter().find(|a| &a.kind == b"moov") else {
        return Vec::new();
    };
    let inner = atoms(head, moov.content, moov.end);
    if !inner.iter().any(|a| &a.kind == b"mvex") {
        return Vec::new(); // не фрагментированный — длительность и так верная
    }
    let mut patches = Vec::new();
    let mut movie_scale = 0u64;
    for a in inner.iter().filter(|a| &a.kind == b"mvhd") {
        if let Some(sc) = put(head, a.content, a.end, &MVHD, None, seconds, &mut patches) {
            movie_scale = sc;
        }
    }
    for t in inner.iter().filter(|a| &a.kind == b"trak") {
        for a in atoms(head, t.content, t.end) {
            if &a.kind == b"tkhd" && movie_scale != 0 {
                put(head, a.content, a.end, &TKHD, Some(movie_scale), seconds, &mut patches);
            } else if &a.kind == b"mdia" {
                for m in atoms(head, a.content, a.end) {
                    if &m.kind == b"mdhd" {
                        put(head, m.content, m.end, &MDHD, None, seconds, &mut patches);
                    }
                }
            }
        }
    }
    patches
}

/// Вписывает длительность в mvhd/tkhd/mdhd и гасит лишние `sidx`. True — если что-то поменял.
pub fn fix_fragmented_duration<F: Read + Write + Seek>(f: &mut F, seconds: f64) -> io::Result<bool> {
    if !seconds.is_finite() || seconds <= 0.0 {
        return Ok(false);
    }
    f.seek(SeekFrom::Start(0))?;
    let mut head = Vec::new();
    Read::take(&mut *f, HEAD_LEN).read_to_end(&mut head)?;
    let mut patches = header_patches(&head, seconds);

    // Склеенные сегменты HLS несут по `sidx` на фрагмент: при нескольких превращаем их в `free`.
    let total = f.seek(SeekFrom::End(0))?;
    let mut sidx = Vec::new();
    let mut pos = 0u64;
    while pos + 8 <= total {
        f.seek(SeekFrom::Start(pos))?;
        let n = (total - pos).min(16) as usize;
        let mut hdr = [0u8; 16];
        f.read_exact(&mut hdr[..n])?;
        let mut size = be(&hdr[0..4]);
        let mut header = 8u64;
        if size == 1 {
            if n != 16 {
                break;
            }
            size = be(&hdr[8..16]);
            header = 16;
        } else if size == 0 {
            size = total - pos;
        }
        if size < header {
            break;
        }
        if &hdr[4..8] == b"sidx" {
            sidx.push(pos);
        }
        pos = pos.saturating_add(size);
    }
    if sidx.len() > 1 {
        patches.extend(sidx.iter().map(|&p| (p + 4, b"free".to_vec())));
    }

    for (at, data) in &patches {
        f.seek(SeekFrom::Start(*at))?;
        f.write_all(data)?;
    }
    Ok(!patches.is_empty())
}

/// Кусок HLS перед склейкой в один файл: длительность в заголовок `moov` (в HLS там ноль), `sidx` каждого
/// фрагмента — в `free`, иначе плеер посчитал бы длительностью трека один фрагмент. Не MP4 — без изменений.
pub fn prepare_hls_part(mut part: Vec<u8>, duration_ms: Option<u64>) -> Vec<u8> {
    let patches = duration_ms.map(|ms| header_patches(&part, ms as f64 / 1000.0)).unwrap_or_default();
    for (at, data) in patches {
        let at = at as usize;
        if let Some(place) = part.get_mut(at..at + data.len()) {
            place.copy_from_slice(&data);
        }
    }
    for a in atoms(&part, 0, part.len()).into_iter().filter(|a| &a.kind == b"sidx") {
        // у обычного (32-битного) размера имя атома стоит прямо перед содержимым
        let name = a.content - 4..a.content;
        if &part[name.clone()] == b"sidx" {
            part[name].copy_from_slice(b"free");
        }
    }
    part
}

/// То же для файла на диске.
pub fn fix_file(path: &Path, seconds: f64) -> io::Result<bool> {
    let mut f = OpenOptions::new().read(true).write(true).open(path)?;
    fix_fragmented_duration(&mut f, seconds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((8 + body.len()) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }

    fn zeros(n: usize) -> Vec<u8> {
        vec![0u8; n]
    }

    fn with_u32(mut v: Vec<u8>, x: u32) -> Vec<u8> {
        v.extend_from_slice(&x.to_be_bytes());
        v
    }

    fn contains(hay: &[u8], needle: &[u8]) -> bool {
        hay.windows(needle.len()).any(|w| w == needle)
    }

    /// Фрагментированный файл как у SoundCloud HLS: 10 с в заголовке, два сегмента с sidx.
    fn fragmented() -> Vec<u8> {
        // mvhd v0: version/flags · created · modified · timescale(1000) · duration(10000)
        let mut mvhd = zeros(12);
        mvhd = with_u32(mvhd, 1000);
        mvhd = with_u32(mvhd, 10_000);
        mvhd.extend(zeros(80));
        // tkhd v0: version/flags · created · modified · track_id · reserved · duration(10000)
        let mut tkhd = zeros(20);
        tkhd = with_u32(tkhd, 10_000);
        tkhd.extend(zeros(60));
        // mdhd v0: timescale(44100) · duration(441000)
        let mut mdhd = zeros(12);
        mdhd = with_u32(mdhd, 44_100);
        mdhd = with_u32(mdhd, 441_000);
        mdhd.extend(zeros(4));
        let moov = bx(
            b"moov",
            &[
                bx(b"mvhd", &mvhd),
                bx(b"trak", &[bx(b"tkhd", &tkhd), bx(b"mdia", &bx(b"mdhd", &mdhd))].concat()),
                bx(b"mvex", &bx(b"trex", &zeros(24))),
            ]
            .concat(),
        );
        let seg = [bx(b"sidx", &zeros(24)), bx(b"moof", &zeros(8)), bx(b"mdat", &zeros(16))].concat();
        [bx(b"ftyp", b"iso5\0\0\0\0"), moov, seg.clone(), seg].concat()
    }

    #[test]
    fn fixes_duration_and_drops_sidx() {
        let data = fragmented();
        let mut f = Cursor::new(data.clone());
        assert!(fix_fragmented_duration(&mut f, 246.0).unwrap());
        let out = f.into_inner();
        assert!(contains(&out, &246_000u32.to_be_bytes())); // mvhd и tkhd
        assert!(contains(&out, &(246u32 * 44_100).to_be_bytes())); // mdhd
        assert!(!contains(&out, b"sidx"));
        assert!(contains(&out, b"free"));
        assert_eq!(out.len(), data.len());
    }

    #[test]
    fn non_fragmented_file_untouched() {
        let mvhd = bx(b"mvhd", &zeros(100));
        let data = [bx(b"ftyp", b"isom\0\0\0\0"), bx(b"moov", &mvhd)].concat();
        let mut f = Cursor::new(data.clone());
        assert!(!fix_fragmented_duration(&mut f, 246.0).unwrap());
        assert_eq!(f.into_inner(), data);
    }

    #[test]
    fn truncated_mvhd_does_not_write_past_its_atom() {
        // mvhd без поля длительности: раньше правка уходила за границу атома (в следующие данные).
        let short_mvhd = bx(b"mvhd", &with_u32(zeros(12), 1000));
        let mut tkhd = zeros(20);
        tkhd = with_u32(tkhd, 10_000);
        tkhd.extend(zeros(60));
        let moov = bx(
            b"moov",
            &[
                short_mvhd,
                bx(b"trak", &bx(b"tkhd", &tkhd)),
                bx(b"mvex", &bx(b"trex", &zeros(24))),
            ]
            .concat(),
        );
        let data = [bx(b"ftyp", b"iso5\0\0\0\0"), moov].concat();
        let mut f = Cursor::new(data.clone());
        // Не паникует, ничего не пишет за пределами атома (sidx нет — байты должны совпасть).
        assert!(!fix_fragmented_duration(&mut f, 246.0).unwrap());
        assert_eq!(f.into_inner(), data);
    }

    #[test]
    fn hls_parts_match_whole_file_fix() {
        let data = fragmented();
        let mut whole = Cursor::new(data.clone());
        fix_fragmented_duration(&mut whole, 246.0).unwrap();
        assert_eq!(prepare_hls_part(data, Some(246_000)), whole.into_inner());
        assert_eq!(prepare_hls_part(b"not mp4".to_vec(), Some(1000)), b"not mp4");
    }

    #[test]
    fn zero_duration_is_noop() {
        let mut f = Cursor::new(fragmented());
        assert!(!fix_fragmented_duration(&mut f, 0.0).unwrap());
    }
}
