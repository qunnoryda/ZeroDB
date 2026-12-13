//! Аккаунт ZeroDB в настройках: вход, регистрация, письмо для сброса пароля, выход.
//! Сетевую часть и хранение входа делает ядро (`phono_core::account`); здесь — команды и вывод.

use std::path::PathBuf;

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

    /// Вход через Google (0) или GitHub (1): ядро открывает браузер и ждёт ответа.
    pub fn account_sign_in_with(&self, provider: i32) {
        let provider = if provider == 1 { OAuthProvider::GitHub } else { OAuthProvider::Google };
        self.core.send(UiCommand::Account(AccountCommand::SignInWith { provider }));
    }

    pub fn account_cancel_sign_in(&self) {
        self.core.send(UiCommand::Account(AccountCommand::CancelSignIn));
    }

    pub fn account_set_avatar(&self, path: PathBuf) {
        self.core.send(UiCommand::Account(AccountCommand::SetAvatar { path }));
    }

    pub fn account_remove_avatar(&self) {
        self.core.send(UiCommand::Account(AccountCommand::RemoveAvatar));
    }

    pub fn account_set_name(&self, name: String) {
        self.core.send(UiCommand::Account(AccountCommand::SetDisplayName { name }));
    }

    /// Состояние из ядра: почта вошедшего, ход запроса, итог последнего действия.
    /// Сообщения ядро уже переводит; при смене языка оно пришлёт состояние заново только после
    /// следующего действия, поэтому здесь переводится лишь «Подождите…».
    pub(super) fn set_account(&mut self, ui: &AppWindow, s: AccountStatus) {
        let text = if s.busy { tr("Подождите…").to_owned() } else { s.message.clone() };
        ui.set_acc_email(s.email.clone().unwrap_or_default().into());
        ui.set_acc_busy(s.busy);
        ui.set_acc_status_text(text.into());
        ui.set_acc_error(s.error && !s.busy);
        ui.set_acc_sync_text(sync_text(&s.sync, Local::now()).into());
        ui.set_acc_sync_busy(s.sync.running);
        ui.set_acc_sync_error(!s.sync.running && !s.sync.error.is_empty());
        ui.set_acc_display_name(s.display_name.clone().into());
        ui.set_acc_initial(initial_letter(&s.display_name).into());
        ui.set_acc_waiting_browser(s.waiting_browser);
        // аватарку читаем с диска только когда сменился путь или версия (новая картинка — тот же путь)
        let key = (s.avatar.clone(), s.avatar_rev);
        if self.acc_avatar_key.as_ref() != Some(&key) {
            let image = s.avatar.as_ref().and_then(|path| slint::Image::load_from_path(path).ok())
                // круг прямо в пикселях: в сайдбаре аватар стоит на полупрозрачном «стекле»
                .map(|i| crate::artwork::rounded(&i, 0.5));
            ui.set_acc_has_avatar(image.is_some());
            ui.set_acc_avatar(image.unwrap_or_default());
            self.acc_avatar_key = Some(key);
        }
    }
}

/// Заглавная буква имени для аватарки-заглушки; пусто, если имени нет.
pub(super) fn initial_letter(name: &str) -> String {
    name.chars().next().map(|c| c.to_uppercase().collect()).unwrap_or_default()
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
    fn initial_letter_is_uppercase_first_char() {
        assert_eq!(initial_letter("анна"), "А");
        assert_eq!(initial_letter("zero"), "Z");
        assert_eq!(initial_letter(""), "");
    }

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
