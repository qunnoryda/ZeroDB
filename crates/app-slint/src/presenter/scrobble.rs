//! Скробблинг в ListenBrainz (1.5): токен, включение и статус в настройках.
//! Проверку токена и отправку делает ядро; здесь только команды и вывод состояния.

use core_model::i18n::{tr, trf};
use core_model::*;

use super::Presenter;
use crate::AppWindow;

impl Presenter {
    /// «Подключить»: ядро проверит токен и сохранит его (итог придёт в `CoreEvent::Scrobble`).
    pub fn scrobble_connect(&self, token: String) {
        self.core.send(UiCommand::Scrobble(ScrobbleCommand::SetToken { token }));
    }

    pub fn scrobble_enabled_changed(&self, enabled: bool) {
        self.core.send(UiCommand::Scrobble(ScrobbleCommand::SetEnabled { enabled }));
    }

    pub fn scrobble_disconnect(&self) {
        self.core.send(UiCommand::Scrobble(ScrobbleCommand::Disconnect));
    }

    /// Состояние из ядра: строка статуса, подключён ли аккаунт, переключатель, ход проверки.
    pub(super) fn set_scrobble(&self, ui: &AppWindow, s: ScrobbleStatus) {
        let text = if s.busy {
            tr("Проверяем токен…")
        } else if !s.message.is_empty() {
            s.message.clone()
        } else {
            match &s.user {
                Some(user) => trf("Подключено: {}", &[&user]),
                None => tr("Не подключено"),
            }
        };
        let text = if s.user.is_some() && !s.busy && s.pending > 0 {
            trf("{} · в очереди: {}", &[&text, &s.pending])
        } else {
            text
        };
        ui.set_lb_status_text(text.into());
        ui.set_lb_connected(s.user.is_some());
        ui.set_lb_enabled(s.enabled);
        ui.set_lb_busy(s.busy);
    }
}
