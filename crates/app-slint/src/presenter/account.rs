//! Аккаунт ZeroDB в настройках: вход, регистрация, письмо для сброса пароля, выход.
//! Сетевую часть и хранение входа делает ядро (`phono_core::account`); здесь — команды и вывод.

use chrono::{DateTime, Local};
use core_model::i18n::{tr, trf};
use core_model::*;

use super::Presenter;
use crate::AppWindow;

impl Presenter {
    pub fn account_sign_in(&self, email: String, password: String) {
        self.core.send(UiCommand::Account(AccountCommand::SignIn { email, password }));
    }

    pub fn account_sign_up(&self, email: String, password: String) {
        self.core.send(UiCommand::Account(AccountCommand::SignUp { email, password }));
    }

    pub fn account_reset(&self, email: String) {
        self.core.send(UiCommand::Account(AccountCommand::ResetPassword { email }));
    }

    pub fn account_sign_out(&self) {
        self.core.send(UiCommand::Account(AccountCommand::SignOut));
    }

    pub fn account_sync_now(&self) {
        self.core.send(UiCommand::Account(AccountCommand::SyncNow));
    }

    /// Состояние из ядра: почта вошедшего, ход запроса, итог последнего действия.
    /// Сообщения ядро уже переводит; при смене языка оно пришлёт состояние заново только после
    /// следующего действия, поэтому здесь переводится лишь «Подождите…».
    pub(super) fn set_account(&self, ui: &AppWindow, s: AccountStatus) {
        let text = if s.busy { tr("Подождите…").to_owned() } else { s.message.clone() };
        ui.set_acc_email(s.email.clone().unwrap_or_default().into());
        ui.set_acc_busy(s.busy);
        ui.set_acc_status_text(text.into());
        ui.set_acc_error(s.error && !s.busy);
        ui.set_acc_sync_text(sync_text(&s.sync, Local::now()).into());
        ui.set_acc_sync_busy(s.sync.running);
        ui.set_acc_sync_error(!s.sync.running && !s.sync.error.is_empty());
    }
}

/// Строка состояния синхронизации.
pub(super) fn sync_text(s: &SyncStatus, now: DateTime<Local>) -> String {
    if s.running {
        return tr("Синхронизация…").to_owned();
    }
    if !s.error.is_empty() {
        return s.error.clone();
    }
    let Some(ms) = s.last_ok_ms else { return tr("Ещё не синхронизировано").to_owned() };
    let Some(at) = DateTime::from_timestamp_millis(ms) else { return String::new() };
    let time = at.with_timezone(&Local).format("%H:%M").to_string();
    trf("Синхронизировано: {}, {}", &[&super::history_day(ms, now), &time])
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn sync_text_states() {
        let now = Local.with_ymd_and_hms(2026, 12, 11, 16, 0, 0).unwrap();
        let mut s = SyncStatus::default();
        assert_eq!(sync_text(&s, now), "Ещё не синхронизировано");
        s.last_ok_ms = Some(Local.with_ymd_and_hms(2026, 12, 11, 15, 42, 0).unwrap().timestamp_millis());
        assert_eq!(sync_text(&s, now), "Синхронизировано: Сегодня, 15:42");
        s.error = "нет связи".into();
        assert_eq!(sync_text(&s, now), "нет связи");
        s.running = true;
        assert_eq!(sync_text(&s, now), "Синхронизация…");
    }
}
