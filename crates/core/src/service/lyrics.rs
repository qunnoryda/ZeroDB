//! Тексты песен: ручной поиск по одному источнику, свой текст, сброс, смещение синхронизации и
//! настройка «Латиница». Автопоиск и кеш — в `service` и `enrich`; здесь только команды UI.

use core_model::*;
use metadata::lrclib::parse_lrc;
use storage::LyricsRow;

use super::{Core, lyrics_data, unix_ms};
use crate::enrich::{LyricsKind, SOURCE_LRCLIB, SOURCE_MANUAL};

/// Настройка «Латиница» (kv_settings): «1» — показывать транслит.
const KV_LYRICS_TRANSLIT: &str = "lyrics.transliterate";
/// Смещение синхронизации в мс: ключ `lyrics.offset.<recording_id>`.
const LYRICS_OFFSET_PREFIX: &str = "lyrics.offset.";
/// Отметка: старые тексты уже поставлены на обновление ради разметки по словам.
pub(super) const KV_LYRICS_WORDS: &str = "internal.lyrics_words";
/// Предел смещения: больше минуты сдвиг уже не про синхронизацию, а про другой текст.
const LYRICS_OFFSET_LIMIT_MS: i64 = 60_000;

fn lyrics_offset_key(id: RecordingId) -> String {
    format!("{LYRICS_OFFSET_PREFIX}{}", id.0)
}

fn provider_kind(provider: LyricsProvider) -> LyricsKind {
    match provider {
        LyricsProvider::LrcLib => LyricsKind::Lrclib,
        LyricsProvider::NetEase => LyricsKind::NetEase,
        LyricsProvider::LyricsOvh => LyricsKind::LyricsOvh,
        LyricsProvider::Genius => LyricsKind::Genius,
    }
}

/// Смещение, ограниченное пределом.
fn clamp_offset(offset_ms: i64) -> i64 {
    offset_ms.clamp(-LYRICS_OFFSET_LIMIT_MS, LYRICS_OFFSET_LIMIT_MS)
}

/// Строка таблицы `lyrics` для вставленного текста. Текст с метками времени `[mm:ss.xx]` — синхронный
/// (хранится сырой LRC), иначе — обычный. Пустой текст не сохраняем.
fn manual_lyrics_row(text: &str, now_ms: i64) -> Option<LyricsRow> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let (plain, synced) = if parse_lrc(text).is_empty() {
        (Some(text.to_owned()), None)
    } else {
        (None, Some(text.to_owned()))
    };
    Some(LyricsRow { plain, synced, instrumental: false, source: SOURCE_MANUAL.to_owned(), fetched_at_ms: now_ms })
}

impl Core {
    /// Смещение синхронизации записи из kv_settings (0, если не задано).
    pub(super) fn lyrics_offset(&self, id: RecordingId) -> i64 {
        self.db.get_setting(&lyrics_offset_key(id)).ok().flatten().and_then(|v| v.parse().ok()).unwrap_or(0)
    }

    /// Настройка «Латиница» при запуске (вместе со снимком состояния).
    pub(super) fn emit_lyrics_prefs(&self) {
        let transliterate = self.db.get_setting(KV_LYRICS_TRANSLIT).ok().flatten().is_some_and(|v| v == "1");
        self.emit(CoreEvent::Library(LibraryEvent::LyricsPrefs { transliterate }));
    }

    /// «Искать в …»: текст только из этого источника, мимо кеша. Результат заменит прежний в базе.
    pub(super) fn search_lyrics(&mut self, recording_id: RecordingId, provider: LyricsProvider) {
        if !self.online_metadata {
            log::info!("поиск текста пропущен: сеть отключена настройкой");
            return;
        }
        let Some(meta) = self.recording_meta(recording_id) else { return };
        let job = self.lyrics_job_for(&meta, true, Some(provider_kind(provider)));
        self.enricher.submit(job, true);
    }

    /// «Вставить свой текст…»: сохраняем как «свой текст» и сразу показываем.
    pub(super) fn set_lyrics_manual(&mut self, recording_id: RecordingId, text: String) {
        let Some(row) = manual_lyrics_row(&text, unix_ms()) else { return };
        if let Err(e) = self.db.lyrics_put(recording_id, &row) {
            log::warn!("текст не сохранён: {e}");
            return;
        }
        let lyrics = lyrics_data(&row, self.lyrics_offset(recording_id));
        self.emit(CoreEvent::Library(LibraryEvent::Lyrics { recording_id, lyrics }));
    }

    /// «Сбросить»: старую строку помечаем устаревшей (нулевое время), и автопоиск идёт заново.
    pub(super) fn reset_lyrics(&mut self, recording_id: RecordingId) {
        let stale = LyricsRow {
            plain: None,
            synced: None,
            instrumental: false,
            source: SOURCE_LRCLIB.to_owned(),
            fetched_at_ms: 0,
        };
        if let Err(e) = self.db.lyrics_put(recording_id, &stale) {
            log::warn!("текст не сброшен: {e}");
        }
        match self.recording_meta(recording_id) {
            Some(meta) if self.online_metadata => self.request_lyrics(&meta, true),
            _ => self.emit(CoreEvent::Library(LibraryEvent::Lyrics { recording_id, lyrics: None })),
        }
    }

    pub(super) fn set_lyrics_offset(&mut self, recording_id: RecordingId, offset_ms: i64) {
        let value = clamp_offset(offset_ms);
        self.save_setting(&lyrics_offset_key(recording_id), &value.to_string());
    }

    pub(super) fn set_lyrics_transliterate(&mut self, enabled: bool) {
        self.save_setting(KV_LYRICS_TRANSLIT, if enabled { "1" } else { "0" });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_text_kind_by_timestamps() {
        let synced = manual_lyrics_row("[00:01.00] первая\n[00:03.50] вторая", 7).expect("строка");
        assert!(synced.synced.is_some() && synced.plain.is_none());
        assert_eq!(synced.source, SOURCE_MANUAL);
        assert_eq!(synced.fetched_at_ms, 7);

        let plain = manual_lyrics_row("  строка\n[Припев]\nвторая  ", 7).expect("строка");
        assert_eq!(plain.plain.as_deref(), Some("строка\n[Припев]\nвторая"));
        assert!(plain.synced.is_none());

        assert!(manual_lyrics_row(" \n\t ", 7).is_none());
    }

    #[test]
    fn offset_is_limited() {
        assert_eq!(clamp_offset(500), 500);
        assert_eq!(clamp_offset(-1_000_000), -LYRICS_OFFSET_LIMIT_MS);
        assert_eq!(clamp_offset(1_000_000), LYRICS_OFFSET_LIMIT_MS);
        assert_eq!(lyrics_offset_key(RecordingId(42)), "lyrics.offset.42");
    }
}
