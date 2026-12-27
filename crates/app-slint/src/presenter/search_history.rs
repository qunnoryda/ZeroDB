//! История поиска: последние запросы (до 20, новые сверху) в `search_history.json` в папке данных.
//! Только на этом компьютере — в синхронизацию не попадает. Список показывает глобал `SearchHistory`
//! (окошко у поля поиска). Логика списка — чистые функции, покрыта тестами внизу файла.

use std::path::{Path, PathBuf};

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use super::Presenter;
use crate::SearchHistory;

/// Сколько запросов хранится.
const MAX_ITEMS: usize = 20;
/// Короче — не запоминаем.
const MIN_CHARS: usize = 2;

/// Состояние истории в презентере: список и путь к файлу (`None` — без сохранения).
#[derive(Default)]
pub struct SearchHistoryState {
    pub items: Vec<String>,
    pub path: Option<PathBuf>,
}

/// Добавляет запрос наверх. Дубликат без учёта регистра убирается из старого места.
/// Возвращает `false`, если запрос короче `MIN_CHARS` (список не меняется).
pub fn push(items: &mut Vec<String>, query: &str) -> bool {
    let q = query.trim();
    if q.chars().count() < MIN_CHARS {
        return false;
    }
    let key = q.to_lowercase();
    // поиск запускается по мере набора (после паузы): «бет» → «бетховен» — это один запрос,
    // поэтому верхняя запись, продолжающая или обрезающая новый запрос, заменяется им
    if let Some(top) = items.first().map(|t| t.to_lowercase())
        && (key.starts_with(&top) || top.starts_with(&key))
    {
        items.remove(0);
    }
    items.retain(|s| s.to_lowercase() != key);
    items.insert(0, q.to_string());
    items.truncate(MAX_ITEMS);
    true
}

/// Убирает запрос (без учёта регистра). `true`, если что-то убрано.
pub fn remove(items: &mut Vec<String>, query: &str) -> bool {
    let key = query.trim().to_lowercase();
    let before = items.len();
    items.retain(|s| s.to_lowercase() != key);
    items.len() != before
}

/// Читает `search_history.json`. Нет файла или он испорчен — пустой список.
pub fn load(path: &Path) -> Vec<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str::<Vec<String>>(&text)
            .map(|mut items| {
                // на случай ручной правки файла: соблюдаем лимит и убираем пустые строки
                items.retain(|s| s.trim().chars().count() >= MIN_CHARS);
                items.truncate(MAX_ITEMS);
                items
            })
            .unwrap_or_else(|e| {
                log::warn!("search_history: повреждённый {}: {e}", path.display());
                Vec::new()
            }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            log::warn!("search_history: не удалось прочитать {}: {e}", path.display());
            Vec::new()
        }
    }
}

#[cfg(not(test))]
static WRITER: std::sync::OnceLock<std::sync::mpsc::Sender<(PathBuf, String)>> = std::sync::OnceLock::new();

#[cfg(not(test))]
fn writer() -> Option<&'static std::sync::mpsc::Sender<(PathBuf, String)>> {
    if let Some(tx) = WRITER.get() {
        return Some(tx);
    }
    let (tx, rx) = std::sync::mpsc::channel::<(PathBuf, String)>();
    match std::thread::Builder::new().name("search-history-save".into()).spawn(move || {
        while let Ok((mut path, mut text)) = rx.recv() {
            // Сливаем накопившиеся сообщения: пишем только самую свежую версию.
            while let Ok(next) = rx.try_recv() {
                (path, text) = next;
            }
            write_text(&path, text);
        }
    }) {
        Ok(_) => {
            let _ = WRITER.set(tx);
            WRITER.get()
        }
        Err(e) => {
            log::warn!("search_history: не удалось запустить поток записи: {e}");
            None
        }
    }
}

fn write_text(path: &Path, text: String) {
    let result = (|| -> std::io::Result<()> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        crate::atomic_file::write(path, text)
    })();
    if let Err(e) = result {
        log::warn!("search_history: не удалось сохранить {}: {e}", path.display());
    }
}

/// Пишет `search_history.json` (папку создаёт при необходимости) в фоновом потоке. Ошибки только в лог.
pub fn save(path: &Path, items: &[String]) {
    let text = match serde_json::to_string_pretty(items) {
        Ok(text) => text,
        Err(e) => {
            log::warn!("search_history: не удалось сохранить {}: {e}", path.display());
            return;
        }
    };
    #[cfg(test)]
    {
        write_text(path, text);
    }
    #[cfg(not(test))]
    match writer() {
        Some(tx) => {
            if let Err(err) = tx.send((path.to_path_buf(), text)) {
                let (path, text) = err.0;
                write_text(&path, text);
            }
        }
        None => write_text(path, text),
    }
}

impl Presenter {
    /// Загружает `search_history.json` из папки данных (вызывается сразу после создания презентера).
    pub fn load_search_history(&mut self, path: PathBuf) {
        self.search_history.items = load(&path);
        self.search_history.path = Some(path);
        self.search_history_rebuild();
    }

    /// Запрос отправлен на поиск: запоминаем (вызывается из `search`).
    pub(super) fn search_history_record(&mut self, query: &str) {
        if push(&mut self.search_history.items, query) {
            self.search_history_commit();
        }
    }

    /// Крестик у пункта: убрать запрос из истории.
    pub fn search_history_remove(&mut self, query: &str) {
        if remove(&mut self.search_history.items, query) {
            self.search_history_commit();
        }
    }

    /// «Очистить историю».
    pub fn search_history_clear(&mut self) {
        if !self.search_history.items.is_empty() {
            self.search_history.items.clear();
            self.search_history_commit();
        }
    }

    fn search_history_commit(&mut self) {
        if let Some(path) = &self.search_history.path {
            save(path, &self.search_history.items);
        }
        self.search_history_rebuild();
    }

    /// Отдаёт список глобалу `SearchHistory` (окошко у поля поиска).
    fn search_history_rebuild(&self) {
        let Some(ui) = self.ui() else { return };
        let rows: Vec<SharedString> = self.search_history.items.iter().map(SharedString::from).collect();
        ui.global::<SearchHistory>().set_items(ModelRc::from(std::rc::Rc::new(VecModel::from(rows))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| x.to_string()).collect()
    }

    /// Уникальный путь во временной папке (без внешних крейтов).
    fn temp_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("zerodb-search-history-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    #[test]
    fn push_puts_new_query_first() {
        let mut v = s(&["abba"]);
        assert!(push(&mut v, "queen"));
        assert_eq!(v, s(&["queen", "abba"]));
    }

    #[test]
    fn push_merges_typing_prefixes() {
        let mut v = s(&["abba"]);
        push(&mut v, "be");
        push(&mut v, "beet");
        push(&mut v, "beethoven");
        assert_eq!(v, s(&["beethoven", "abba"]));
        push(&mut v, "beethove");
        assert_eq!(v, s(&["beethove", "abba"]));
    }

    #[test]
    fn push_trims_and_skips_short_queries() {
        let mut v = Vec::new();
        assert!(!push(&mut v, "a"));
        assert!(!push(&mut v, "  b  "));
        assert!(v.is_empty());
        assert!(push(&mut v, "  ab  "));
        assert_eq!(v, s(&["ab"]));
    }

    #[test]
    fn push_moves_duplicate_to_top_case_insensitive() {
        let mut v = s(&["abba", "queen", "Muse"]);
        assert!(push(&mut v, "MUSE"));
        assert_eq!(v, s(&["MUSE", "abba", "queen"]));
    }

    #[test]
    fn push_keeps_at_most_twenty() {
        let mut v = Vec::new();
        for i in 0..25 {
            push(&mut v, &format!("запрос {i}"));
        }
        assert_eq!(v.len(), MAX_ITEMS);
        assert_eq!(v[0], "запрос 24");
        assert_eq!(v[MAX_ITEMS - 1], "запрос 5");
    }

    #[test]
    fn remove_is_case_insensitive() {
        let mut v = s(&["abba", "Queen"]);
        assert!(remove(&mut v, "queen"));
        assert_eq!(v, s(&["abba"]));
        assert!(!remove(&mut v, "queen"));
    }

    #[test]
    fn load_missing_file_gives_empty() {
        let path = temp_file("missing.json");
        let _ = std::fs::remove_file(&path);
        assert!(load(&path).is_empty());
    }

    #[test]
    fn load_broken_file_gives_empty() {
        let path = temp_file("broken.json");
        std::fs::write(&path, "{ не json [").unwrap();
        assert!(load(&path).is_empty());
    }

    #[test]
    fn save_then_load_round_trip() {
        let path = temp_file("roundtrip.json");
        let items = s(&["queen", "abba"]);
        save(&path, &items);
        assert_eq!(load(&path), items);
    }
}
