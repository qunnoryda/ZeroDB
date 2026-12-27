//! Аккаунт ZeroDB в настройках: вход, регистрация, письмо для сброса пароля, выход.
//! Сетевую часть и хранение входа делает ядро (`phono_core::account`); здесь — команды и вывод.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use core_model::i18n::tr;
use core_model::*;
use slint::ComponentHandle;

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
        ui.set_acc_provider(match s.provider.as_str() {
            "google" => 0,
            "github" => 1,
            "email" => 2,
            _ => -1,
        });
        ui.set_acc_busy(s.busy);
        ui.set_acc_status_text(text.into());
        ui.set_acc_error(s.error && !s.busy);
        ui.set_acc_sync_text(s.sync.error.clone().into());
        ui.set_acc_sync_busy(s.sync.running);
        ui.set_acc_sync_error(!s.sync.running && !s.sync.error.is_empty());
        ui.set_acc_display_name(s.display_name.clone().into());
        let email = s.email.as_deref().unwrap_or_default();
        ui.set_acc_initial(initial_letter(if s.display_name.is_empty() { email } else { &s.display_name }).into());
        self.profile_account_changed(ui, email);
        ui.set_acc_waiting_browser(s.waiting_browser);
        // приветствие на «Главной» — с именем вошедшего
        self.refresh_greeting();
        // аватарку читаем с диска только когда сменился путь или версия (новая картинка — тот же путь)
        let key = (s.avatar.clone(), s.avatar_rev);
        if self.acc_avatar_key.as_ref() != Some(&key) {
            self.acc_avatar_key = Some(key);
            // номер запроса: ответ устаревшего потока (другая аватарка или выход) отбрасывается
            static GENERATION: AtomicU64 = AtomicU64::new(0);
            let generation = GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
            let Some(path) = s.avatar.clone() else {
                ui.set_acc_has_avatar(false);
                ui.set_acc_avatar(slint::Image::default());
                return;
            };
            let weak = ui.as_weak();
            let _ = std::thread::Builder::new().name("account-avatar".into()).spawn(move || {
                let pixels = load_avatar_pixels(&path);
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    if GENERATION.load(Ordering::Relaxed) != generation {
                        return;
                    }
                    let image = pixels.map(slint::Image::from_rgba8);
                    ui.set_acc_has_avatar(image.is_some());
                    ui.set_acc_avatar(image.unwrap_or_default());
                });
            });
        }
    }
}

/// Размер стороны аватарки после уменьшения (в «Профиле» она 112 px, 256 — с запасом на HiDPI).
const AVATAR_PX: u32 = 256;

/// Читает, обрезает до квадрата по центру, уменьшает до `AVATAR_PX` и скругляет в круг.
/// Выполняется в фоновом потоке; паника декодера на битом файле ловится.
fn load_avatar_pixels(path: &Path) -> Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
    let decoded = std::panic::catch_unwind(|| {
        let img = image::open(path)?;
        let rgba = img.into_rgba8();
        let (w, h) = rgba.dimensions();
        if w == 0 || h == 0 {
            return Ok(None);
        }
        let side = w.min(h);
        let (ox, oy) = ((w - side) / 2, (h - side) / 2);
        let square = if w == side && h == side {
            rgba
        } else {
            image::imageops::crop_imm(&rgba, ox, oy, side, side).to_image()
        };
        let mut sized = if side > AVATAR_PX {
            image::imageops::resize(&square, AVATAR_PX, AVATAR_PX, image::imageops::FilterType::Triangle)
        } else {
            square
        };
        // круг прямо в пикселях: аватар стоит на полупрозрачном «стекле»
        let side = sized.width() as usize;
        round_circle_in_place(sized.as_mut(), side);
        let (rw, rh) = sized.dimensions();
        Ok::<_, image::ImageError>(Some(slint::SharedPixelBuffer::clone_from_slice(sized.as_raw(), rw, rh)))
    });
    match decoded {
        Ok(Ok(px)) => px,
        Ok(Err(e)) => {
            log::warn!("аватарка {} не декодирована: {e}", path.display());
            None
        }
        Err(_) => {
            log::warn!("аватарка {}: декодер аварийно остановился", path.display());
            None
        }
    }
}

/// Делает углы квадрата прозрачными (круг радиусом в половину стороны, край — 1 px сглаживания).
fn round_circle_in_place(px: &mut [u8], side: usize) {
    let r = side as f32 * 0.5;
    for y in 0..side {
        let dy = y as f32 + 0.5 - r;
        for x in 0..side {
            let dx = x as f32 + 0.5 - r;
            let d = (dx * dx + dy * dy).sqrt();
            let cov = (r - d + 0.5).clamp(0.0, 1.0);
            if cov < 1.0 {
                let a = &mut px[(y * side + x) * 4 + 3];
                *a = (*a as f32 * cov).round() as u8;
            }
        }
    }
}

/// Заглавная буква имени для аватарки-заглушки; пусто, если имени нет.
pub(super) fn initial_letter(name: &str) -> String {
    name.chars().next().map(|c| c.to_uppercase().collect()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_letter_is_uppercase_first_char() {
        assert_eq!(initial_letter("анна"), "А");
        assert_eq!(initial_letter("zero"), "Z");
        assert_eq!(initial_letter(""), "");
    }
}
