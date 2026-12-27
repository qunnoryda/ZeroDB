//! «Растущий файл»: воспроизведение сетевого трека по мере загрузки.
//!
//! Менеджер загрузок (`transfer`) пишет байты в `.part` и сообщает сюда, сколько записано
//! ([`LiveFile::advance`]), затем [`LiveFile::finish`] или [`LiveFile::fail`]. Аудиодвижок читает тот
//! же `.part` своим дескриптором и перед чтением ждёт данные через [`LiveFile::wait_for`].
//! Чтение можно прервать ([`LiveFile::abort_readers`]): движок делает это, закрывая трек, чтобы
//! поток декодера не висел в ожидании сети.
//!
//! Только `std`: крейт контракта не тянет зависимостей.

use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// Сколько байт должно быть скачано, чтобы начать воспроизведение до конца загрузки. Загрузчик сообщает
/// об этом рубеже сразу, не дожидаясь очередной рассылки прогресса.
pub const LIVE_START_BYTES: u64 = 256 * 1024;

/// Итог ожидания данных читателем.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum LiveWait {
    /// Байты до позиции `end` (не включая) уже на диске; `end > pos`.
    Ready { end: u64 },
    /// Загрузка завершена, и `pos` не меньше размера файла.
    Eof,
    /// Время ожидания вышло, данных пока нет: проверить свои флаги и ждать снова.
    Pending,
    /// Загрузка сорвалась или отменена.
    Failed,
    /// Читатели этой эпохи прерваны ([`LiveFile::abort_readers`]).
    Aborted,
}

/// Снимок состояния (для UI/ядра и `MediaSource::byte_len`).
#[derive(Copy, Clone, Eq, PartialEq, Debug, Default)]
pub struct LiveSnapshot {
    /// Сколько байт файла уже на диске (от начала файла).
    pub written: u64,
    /// Полный размер, если сервер его сообщил.
    pub total: Option<u64>,
    /// Все байты получены (файл больше не растёт).
    pub done: bool,
    pub failed: bool,
}

#[derive(Debug, Default)]
struct State {
    snap: LiveSnapshot,
    /// Эпоха читателей: `abort_readers` увеличивает её, и читатели со старой эпохой прерываются.
    epoch: u64,
}

/// Общий объект писателя (загрузка) и читателя (движок). Создаётся как `Arc<LiveFile>`.
#[derive(Debug, Default)]
pub struct LiveFile {
    state: Mutex<State>,
    cv: Condvar,
}

impl LiveFile {
    /// `written` — сколько байт уже лежит в `.part` (докачка), `total` — полный размер, если известен.
    pub fn new(written: u64, total: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                snap: LiveSnapshot { written, total, done: false, failed: false },
                epoch: 0,
            }),
            cv: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ------------------------------------------------------------- писатель

    /// На диске уже `written` байт (значение не уменьшается).
    pub fn advance(&self, written: u64) {
        let mut st = self.lock();
        if written > st.snap.written {
            st.snap.written = written;
            self.cv.notify_all();
        }
    }

    /// Все байты записаны: читатели дочитают до конца и получат [`LiveWait::Eof`].
    pub fn finish(&self) {
        let mut st = self.lock();
        if !st.snap.failed {
            st.snap.done = true;
            st.snap.total = Some(st.snap.written);
        }
        self.cv.notify_all();
    }

    /// Загрузка сорвалась или отменена: читатели получат [`LiveWait::Failed`].
    pub fn fail(&self) {
        let mut st = self.lock();
        if !st.snap.done {
            st.snap.failed = true;
        }
        self.cv.notify_all();
    }

    // ------------------------------------------------------------- читатель

    /// Текущая эпоха читателей: читатель запоминает её при открытии.
    pub fn reader_epoch(&self) -> u64 {
        self.lock().epoch
    }

    /// Прерывает всех нынешних читателей (их ожидание вернёт [`LiveWait::Aborted`]).
    /// Новые читатели (с новой эпохой) работают как обычно.
    pub fn abort_readers(&self) {
        let mut st = self.lock();
        st.epoch += 1;
        self.cv.notify_all();
    }

    /// Ждёт, пока байт `pos` окажется на диске, не дольше `timeout`.
    pub fn wait_for(&self, pos: u64, epoch: u64, timeout: Duration) -> LiveWait {
        let mut st = self.lock();
        let mut waited = false;
        loop {
            if st.epoch != epoch {
                return LiveWait::Aborted;
            }
            if st.snap.written > pos {
                return LiveWait::Ready { end: st.snap.written };
            }
            if st.snap.done {
                return LiveWait::Eof;
            }
            if st.snap.failed {
                return LiveWait::Failed;
            }
            if waited {
                return LiveWait::Pending;
            }
            st = self.cv.wait_timeout(st, timeout).unwrap_or_else(|e| e.into_inner()).0;
            waited = true;
        }
    }

    pub fn snapshot(&self) -> LiveSnapshot {
        self.lock().snap
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    const T: Duration = Duration::from_millis(20);

    #[test]
    fn reader_sees_progress_then_eof() {
        let f = LiveFile::new(0, Some(10));
        let e = f.reader_epoch();
        assert_eq!(f.wait_for(0, e, T), LiveWait::Pending);
        f.advance(4);
        assert_eq!(f.wait_for(0, e, T), LiveWait::Ready { end: 4 });
        assert_eq!(f.wait_for(4, e, T), LiveWait::Pending);
        f.advance(10);
        f.finish();
        assert_eq!(f.wait_for(9, e, T), LiveWait::Ready { end: 10 });
        assert_eq!(f.wait_for(10, e, T), LiveWait::Eof);
        assert!(f.snapshot().done);
    }

    #[test]
    fn failure_and_abort_wake_waiting_reader() {
        let f = LiveFile::new(0, None);
        let e = f.reader_epoch();
        let g = Arc::clone(&f);
        let h = thread::spawn(move || g.wait_for(0, e, Duration::from_secs(5)));
        thread::sleep(T);
        f.abort_readers();
        assert_eq!(h.join().unwrap(), LiveWait::Aborted);
        // новый читатель не прерван
        let e2 = f.reader_epoch();
        f.fail();
        assert_eq!(f.wait_for(0, e2, T), LiveWait::Failed);
    }
}
