//! Смена языка на лету. Строки Slint (`@tr`) переводит сам Slint; строки, собранные в Rust и
//! уже отданные в свойства окна, остались бы на старом языке — их собираем заново из последних
//! событий ядра, которые презентер для этого запоминает.

use core_model::i18n::trf;
use core_model::*;

use super::Presenter;
use super::equalizer::EqState;
use crate::updater::Release;

/// Последние статусы, тексты которых формирует Rust.
#[derive(Default)]
pub(super) struct LangState {
    pub(super) sources: Option<Vec<SourceState>>,
    pub(super) adapters: Option<Vec<AdapterRow>>,
    pub(super) scrobble: Option<ScrobbleStatus>,
    pub(super) account: Option<AccountStatus>,
    /// (проверено, обновлено, удалено, готово)
    pub(super) scan: Option<(u32, u32, u32, bool)>,
    /// Результат последней проверки обновлений и была ли она ручной.
    pub(super) update: Option<(Result<Option<Release>, String>, bool)>,
}

/// Строка состояния сканирования папок.
pub(super) fn scan_status(scanned: u32, added: u32, removed: u32, done: bool) -> String {
    if done {
        trf("Готово: проверено {}, обновлено {}, удалено {}", &[&scanned, &added, &removed])
    } else {
        trf("Сканирование… обновлено {}", &[&added])
    }
}

impl Presenter {
    /// Язык интерфейса переключён: пересобрать строки, которые формирует Rust.
    pub fn language_changed(&mut self) {
        let Some(ui) = self.ui() else { return };
        if let Some(sources) = self.lang.sources.clone() {
            self.set_sources(&ui, sources);
        }
        if let Some(adapters) = self.lang.adapters.clone() {
            self.set_adapters(&ui, adapters);
        }
        if let Some(s) = self.lang.scrobble.clone() {
            self.set_scrobble(&ui, s);
        }
        if let Some(s) = self.lang.account.clone() {
            self.set_account(&ui, s);
        }
        if let Some((scanned, added, removed, done)) = self.lang.scan {
            ui.set_scan_status(scan_status(scanned, added, removed, done).into());
        }
        if let Some((result, manual)) = self.lang.update.clone() {
            self.update_checked(&ui, result, manual);
        }
        EqState::relabel_presets(&ui);
        self.refresh_greeting();
        self.relabel_mixes(&ui);
        self.show_wave_texts(&ui);
        self.refresh_history_view();
        self.refresh_history_calendar();
        self.refresh_profile();
        // Списки, в подписях которых есть формы «N треков», «N альбомов», названия пресетов и т. п.
        self.core.send(UiCommand::Library(LibraryCommand::ListArtists));
        self.core.send(UiCommand::Playlist(PlaylistCommand::List));
        self.core.send(UiCommand::Smart(SmartCommand::List));
    }
}
