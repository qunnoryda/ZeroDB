//! Очередь воспроизведения: порядок, активное вхождение, повтор и перемешивание.
//! Чистая логика без ввода-вывода — сохраняет её в SQLite CoreService.

use core_model::{CandidateId, QueueEntryId, RecordingId, RepeatMode};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueEntry {
    pub entry_id: QueueEntryId,
    pub recording_id: RecordingId,
    pub candidate_id: Option<CandidateId>,
}

#[derive(Debug, Default)]
pub struct Queue {
    entries: Vec<QueueEntry>,
    active: Option<QueueEntryId>,
    next_id: u64,
    repeat: RepeatModeState,
    /// Порядок воспроизведения при перемешивании (индексы в `entries`).
    shuffle_order: Option<Vec<QueueEntryId>>,
    rng_state: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct RepeatModeState(u8);

impl RepeatModeState {
    fn get(self) -> RepeatMode {
        match self.0 {
            1 => RepeatMode::All,
            2 => RepeatMode::One,
            _ => RepeatMode::Off,
        }
    }
    fn set(mode: RepeatMode) -> Self {
        Self(match mode {
            RepeatMode::Off => 0,
            RepeatMode::All => 1,
            RepeatMode::One => 2,
        })
    }
}

impl Queue {
    pub fn new() -> Self {
        Self { next_id: 1, rng_state: 0x9E37_79B9_7F4A_7C15, ..Default::default() }
    }

    /// Восстановить очередь из базы.
    pub fn restore(entries: Vec<QueueEntry>, active: Option<QueueEntryId>) -> Self {
        let next_id = entries.iter().map(|e| e.entry_id.0).max().unwrap_or(0) + 1;
        let active = active.filter(|a| entries.iter().any(|e| e.entry_id == *a));
        Self { entries, active, next_id, rng_state: 0x9E37_79B9_7F4A_7C15, ..Default::default() }
    }

    pub fn entries(&self) -> &[QueueEntry] {
        &self.entries
    }
    pub fn active(&self) -> Option<&QueueEntry> {
        self.active.and_then(|id| self.get(id))
    }
    pub fn active_id(&self) -> Option<QueueEntryId> {
        self.active
    }
    pub fn get(&self, id: QueueEntryId) -> Option<&QueueEntry> {
        self.entries.iter().find(|e| e.entry_id == id)
    }
    pub fn index_of(&self, id: QueueEntryId) -> Option<usize> {
        self.entries.iter().position(|e| e.entry_id == id)
    }
    pub fn repeat(&self) -> RepeatMode {
        self.repeat.get()
    }
    pub fn set_repeat(&mut self, mode: RepeatMode) {
        self.repeat = RepeatModeState::set(mode);
    }
    pub fn shuffle(&self) -> bool {
        self.shuffle_order.is_some()
    }

    pub fn set_shuffle(&mut self, enabled: bool) {
        if !enabled {
            self.shuffle_order = None;
            return;
        }
        // Активный трек остаётся первым, остальные перемешиваются (Fisher–Yates).
        let mut rest: Vec<QueueEntryId> =
            self.entries.iter().map(|e| e.entry_id).filter(|id| Some(*id) != self.active).collect();
        for i in (1..rest.len()).rev() {
            let j = (self.next_rand() % (i as u64 + 1)) as usize;
            rest.swap(i, j);
        }
        let mut order = Vec::with_capacity(self.entries.len());
        order.extend(self.active);
        order.extend(rest);
        self.shuffle_order = Some(order);
    }

    fn next_rand(&mut self) -> u64 {
        // xorshift64* — для перемешивания очереди криптостойкость не нужна.
        let mut x = self.rng_state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng_state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn alloc_id(&mut self) -> QueueEntryId {
        let id = QueueEntryId(self.next_id);
        self.next_id += 1;
        id
    }

    /// Вставить в позицию `index` (обрезается до длины). Возвращает id вхождения.
    pub fn insert(&mut self, index: usize, recording_id: RecordingId, candidate_id: Option<CandidateId>) -> QueueEntryId {
        let entry_id = self.alloc_id();
        let index = index.min(self.entries.len());
        self.entries.insert(index, QueueEntry { entry_id, recording_id, candidate_id });
        if let Some(order) = &mut self.shuffle_order {
            order.push(entry_id);
        }
        entry_id
    }

    pub fn append(&mut self, recording_id: RecordingId, candidate_id: Option<CandidateId>) -> QueueEntryId {
        self.insert(self.entries.len(), recording_id, candidate_id)
    }

    /// Вставить сразу после активного (или в начало, если активного нет).
    pub fn insert_next(&mut self, recording_id: RecordingId, candidate_id: Option<CandidateId>) -> QueueEntryId {
        let index = self.active.and_then(|a| self.index_of(a)).map_or(0, |i| i + 1);
        let id = self.insert(index, recording_id, candidate_id);
        if let (Some(order), Some(active)) = (&mut self.shuffle_order, self.active) {
            // В режиме перемешивания «следующим» тоже должен стать именно он.
            order.retain(|e| *e != id);
            let pos = order.iter().position(|e| *e == active).map_or(0, |p| p + 1);
            order.insert(pos, id);
        }
        id
    }

    pub fn remove(&mut self, id: QueueEntryId) -> bool {
        let Some(index) = self.index_of(id) else { return false };
        self.entries.remove(index);
        if let Some(order) = &mut self.shuffle_order {
            order.retain(|e| *e != id);
        }
        if self.active == Some(id) {
            self.active = None;
        }
        true
    }

    pub fn move_entry(&mut self, id: QueueEntryId, new_index: usize) -> bool {
        let Some(index) = self.index_of(id) else { return false };
        let entry = self.entries.remove(index);
        let new_index = new_index.min(self.entries.len());
        self.entries.insert(new_index, entry);
        true
    }

    pub fn clear(&mut self, keep_active: bool) {
        let keep = if keep_active { self.active().cloned() } else { None };
        self.entries.clear();
        self.shuffle_order = None;
        self.active = None;
        if let Some(e) = keep {
            self.active = Some(e.entry_id);
            self.entries.push(e);
        }
    }

    pub fn set_active(&mut self, id: Option<QueueEntryId>) -> bool {
        match id {
            Some(id) if self.get(id).is_none() => false,
            _ => {
                self.active = id;
                true
            }
        }
    }

    pub fn set_candidate(&mut self, id: QueueEntryId, candidate_id: CandidateId) -> bool {
        match self.entries.iter_mut().find(|e| e.entry_id == id) {
            Some(e) => {
                e.candidate_id = Some(candidate_id);
                true
            }
            None => false,
        }
    }

    /// Вхождения в порядке воспроизведения (с учётом перемешивания).
    pub fn play_order(&self) -> Vec<QueueEntryId> {
        match &self.shuffle_order {
            Some(order) => order.clone(),
            None => self.entries.iter().map(|e| e.entry_id).collect(),
        }
    }

    /// Следующее вхождение после окончания трека (`auto = true`) или по кнопке «Далее».
    /// При `RepeatMode::One` автопереход повторяет текущий, а кнопка — переходит дальше.
    pub fn next_after_active(&self, auto: bool) -> Option<QueueEntryId> {
        let order = self.play_order();
        if order.is_empty() {
            return None;
        }
        let Some(active) = self.active else { return order.first().copied() };
        if auto && self.repeat() == RepeatMode::One {
            return Some(active);
        }
        let pos = order.iter().position(|e| *e == active)?;
        match order.get(pos + 1) {
            Some(id) => Some(*id),
            None if self.repeat() != RepeatMode::Off => order.first().copied(),
            None => None,
        }
    }

    /// Предыдущее вхождение для кнопки «Назад».
    pub fn previous_before_active(&self) -> Option<QueueEntryId> {
        let order = self.play_order();
        let active = self.active?;
        let pos = order.iter().position(|e| *e == active)?;
        if pos > 0 {
            Some(order[pos - 1])
        } else if self.repeat() == RepeatMode::All {
            order.last().copied()
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(n: i64) -> (Queue, Vec<QueueEntryId>) {
        let mut q = Queue::new();
        let ids = (1..=n).map(|i| q.append(RecordingId(i), None)).collect();
        (q, ids)
    }

    #[test]
    fn duplicates_get_distinct_entry_ids() {
        let mut q = Queue::new();
        let a = q.append(RecordingId(7), None);
        let b = q.append(RecordingId(7), None);
        assert_ne!(a, b);
        assert_eq!(q.entries().len(), 2);
    }

    #[test]
    fn next_and_previous_respect_repeat() {
        let (mut q, ids) = q(3);
        assert_eq!(q.next_after_active(false), Some(ids[0]));
        q.set_active(Some(ids[2]));
        assert_eq!(q.next_after_active(true), None);
        q.set_repeat(RepeatMode::All);
        assert_eq!(q.next_after_active(true), Some(ids[0]));
        q.set_repeat(RepeatMode::One);
        assert_eq!(q.next_after_active(true), Some(ids[2]));
        assert_eq!(q.next_after_active(false), Some(ids[0]));
        q.set_repeat(RepeatMode::Off);
        assert_eq!(q.previous_before_active(), Some(ids[1]));
        q.set_active(Some(ids[0]));
        assert_eq!(q.previous_before_active(), None);
    }

    #[test]
    fn insert_next_goes_after_active() {
        let (mut q, ids) = q(3);
        q.set_active(Some(ids[0]));
        let n = q.insert_next(RecordingId(99), None);
        assert_eq!(q.index_of(n), Some(1));
        assert_eq!(q.next_after_active(false), Some(n));
    }

    #[test]
    fn shuffle_keeps_active_first_and_covers_all() {
        let (mut q, ids) = q(20);
        q.set_active(Some(ids[5]));
        q.set_shuffle(true);
        let order = q.play_order();
        assert_eq!(order[0], ids[5]);
        let mut sorted = order.clone();
        sorted.sort();
        assert_eq!(sorted, ids);
        let n = q.insert_next(RecordingId(100), None);
        assert_eq!(q.next_after_active(false), Some(n));
    }

    #[test]
    fn remove_active_and_clear() {
        let (mut q, ids) = q(3);
        q.set_active(Some(ids[1]));
        q.clear(true);
        assert_eq!(q.entries().len(), 1);
        assert_eq!(q.active_id(), Some(ids[1]));
        assert!(q.remove(ids[1]));
        assert_eq!(q.active_id(), None);
    }

    #[test]
    fn restore_continues_id_sequence() {
        let entries = vec![QueueEntry { entry_id: QueueEntryId(41), recording_id: RecordingId(1), candidate_id: None }];
        let mut q = Queue::restore(entries, Some(QueueEntryId(41)));
        assert_eq!(q.append(RecordingId(2), None), QueueEntryId(42));
        assert_eq!(q.active_id(), Some(QueueEntryId(41)));
    }

    #[test]
    fn peeking_next_does_not_move_the_queue() {
        let (mut q, ids) = q(3);
        q.set_active(Some(ids[0]));
        assert_eq!(q.next_after_active(true), Some(ids[1]));
        assert_eq!(q.next_after_active(true), Some(ids[1]));
        assert_eq!(q.active_id(), Some(ids[0]));
        q.set_repeat(RepeatMode::One);
        assert_eq!(q.next_after_active(true), Some(ids[0]));
        assert_eq!(q.active_id(), Some(ids[0]));
    }
}
