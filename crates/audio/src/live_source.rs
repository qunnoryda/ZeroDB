//! Источник байтов для Symphonia поверх растущего `.part`-файла.
//!
//! Читатель открывает тот же файл своим дескриптором. Перед каждым чтением он ждёт, пока
//! писатель (менеджер загрузок) сообщит через [`LiveFile`], что нужные байты уже записаны.
//! Конец файла известен только после `finish`: до этого `Read` не возвращает `Ok(0)`, а ждёт.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use core_model::live::{LiveFile, LiveWait};
use symphonia::core::io::MediaSource;

/// Сколько ждать данных за один проход: после таймаута проверяем свои условия заново.
const WAIT_SLICE: Duration = Duration::from_millis(100);
/// Пауза, если ОС вернула 0 байт, хотя по контракту данные уже записаны.
const ZERO_READ_BACKOFF: Duration = Duration::from_millis(10);
/// Сколько подряд нулевых чтений терпим, прежде чем признать файл испорченным (≈3 с). Без предела
/// читатель крутился бы вечно, если файл усечён или заменён, а учёт загрузки говорит, что байты есть.
const ZERO_READ_LIMIT: u32 = 300;

/// Читатель растущего файла: `Read + Seek + MediaSource` для `MediaSourceStream`.
pub struct LiveSource {
    file: File,
    feed: Arc<LiveFile>,
    /// Эпоха читателей при открытии: после `abort_readers` чтение возвращает ошибку.
    epoch: u64,
    pos: u64,
    /// Разрешена перемотка (после открытия трека). Во время пробы формата источник
    /// неперематываемый, иначе читатель формата мог бы прыгнуть в конец и ждать всю загрузку.
    seek_enabled: Arc<AtomicBool>,
}

impl LiveSource {
    /// Открывает `path` (тот же `.part`, куда пишет загрузка) и привязывает его к `feed`.
    pub fn open(path: &Path, feed: Arc<LiveFile>) -> io::Result<Self> {
        let file = File::open(path)?;
        let epoch = feed.reader_epoch();
        Ok(Self {
            file,
            feed,
            epoch,
            pos: 0,
            seek_enabled: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Флаг, которым после открытия трека разрешают перемотку.
    pub fn seek_switch(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.seek_enabled)
    }

    /// Полный размер файла, если его можно использовать для перемотки: после окончания
    /// загрузки, а с разрешённой перемоткой — и раньше, если сервер сообщил размер.
    fn known_len(&self) -> Option<u64> {
        let snap = self.feed.snapshot();
        if snap.failed {
            return None;
        }
        if snap.done {
            return Some(snap.written);
        }
        if self.seek_enabled.load(Ordering::Relaxed) { snap.total } else { None }
    }
}

impl Read for LiveSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut zero_reads = 0u32;
        loop {
            match self.feed.wait_for(self.pos, self.epoch, WAIT_SLICE) {
                LiveWait::Ready { end } => {
                    let available = end.saturating_sub(self.pos);
                    let want = available.min(buf.len() as u64) as usize;
                    self.file.seek(SeekFrom::Start(self.pos))?;
                    let n = self.file.read(&mut buf[..want])?;
                    if n == 0 {
                        // Контракт говорит, что байты есть, но ОС их пока не отдала: подождём.
                        zero_reads += 1;
                        if zero_reads > ZERO_READ_LIMIT {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "файл короче записанного: возможно, его удалили или заменили",
                            ));
                        }
                        thread::sleep(ZERO_READ_BACKOFF);
                        continue;
                    }
                    self.pos += n as u64;
                    return Ok(n);
                }
                LiveWait::Eof => return Ok(0),
                LiveWait::Pending => continue,
                LiveWait::Failed => return Err(io::Error::other("загрузка сорвалась")),
                LiveWait::Aborted => return Err(io::Error::other("чтение прервано")),
            }
        }
    }
}

impl Seek for LiveSource {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let new_pos = match from {
            SeekFrom::Start(n) => n,
            SeekFrom::Current(d) => self
                .pos
                .checked_add_signed(d)
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?,
            SeekFrom::End(d) => {
                let Some(len) = self.known_len() else {
                    return Err(io::Error::from(io::ErrorKind::Unsupported));
                };
                len.checked_add_signed(d)
                    .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?
            }
        };
        self.pos = new_pos;
        Ok(new_pos)
    }
}

impl MediaSource for LiveSource {
    /// Перематываемый, когда размер известен; чтение за пределами скачанного ждёт данные.
    fn is_seekable(&self) -> bool {
        self.known_len().is_some()
    }

    fn byte_len(&self) -> Option<u64> {
        self.known_len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Уникальный путь во временной папке; файл создаётся и удаляется тестом.
    fn temp_path(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "live_source_{tag}_{}_{nanos}.part",
            std::process::id()
        ))
    }

    #[test]
    fn reader_follows_writer_until_finish() {
        let path = temp_path("follow");
        let chunks: Vec<Vec<u8>> = (0..20u8)
            .map(|i| vec![i; 1000 + usize::from(i) * 37])
            .collect();
        let expected: Vec<u8> = chunks.concat();

        let file = File::create(&path).unwrap();
        let feed = LiveFile::new(0, None);
        let mut src = LiveSource::open(&path, Arc::clone(&feed)).unwrap();

        let writer_feed = Arc::clone(&feed);
        let writer = thread::spawn(move || {
            let mut file = file;
            let mut total = 0u64;
            for chunk in &chunks {
                thread::sleep(Duration::from_millis(5));
                file.write_all(chunk).unwrap();
                file.flush().unwrap();
                total += chunk.len() as u64;
                writer_feed.advance(total);
            }
            writer_feed.finish();
        });

        let mut got = Vec::new();
        src.read_to_end(&mut got).unwrap();
        writer.join().unwrap();

        assert_eq!(got, expected);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn abort_wakes_blocked_reader_with_error() {
        let path = temp_path("abort");
        File::create(&path).unwrap();
        let feed = LiveFile::new(0, None);
        let mut src = LiveSource::open(&path, Arc::clone(&feed)).unwrap();

        let reader = thread::spawn(move || {
            let mut buf = [0u8; 64];
            src.read(&mut buf)
        });
        thread::sleep(Duration::from_millis(50));
        feed.abort_readers();

        let res = reader.join().unwrap();
        assert!(
            res.is_err(),
            "ожидалась ошибка после abort, получено {res:?}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn file_shorter_than_recorded_ends_with_error() {
        // Учёт говорит, что записано 100 байт, а на диске пусто: читатель не должен висеть.
        let path = temp_path("short");
        File::create(&path).unwrap();
        let feed = LiveFile::new(100, None);
        let mut src = LiveSource::open(&path, Arc::clone(&feed)).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let mut buf = [0u8; 64];
            let _ = tx.send(src.read(&mut buf).map_err(|e| e.kind()));
        });
        let res = rx
            .recv_timeout(Duration::from_secs(20))
            .expect("читатель не должен зависать на испорченном файле");
        assert_eq!(res, Err(io::ErrorKind::UnexpectedEof));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn seek_end_and_media_source_flags_follow_finish() {
        let path = temp_path("seek");
        {
            let mut f = File::create(&path).unwrap();
            f.write_all(b"abcdef").unwrap();
        }
        let feed = LiveFile::new(0, None);
        feed.advance(6);
        let mut src = LiveSource::open(&path, Arc::clone(&feed)).unwrap();

        assert!(!src.is_seekable());
        assert_eq!(src.byte_len(), None);
        assert_eq!(
            src.seek(SeekFrom::End(0)).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );

        feed.finish();
        assert!(src.is_seekable());
        assert_eq!(src.byte_len(), Some(6));
        assert_eq!(src.seek(SeekFrom::End(-2)).unwrap(), 4);

        let mut tail = Vec::new();
        src.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, b"ef");
        let _ = std::fs::remove_file(&path);
    }
}
