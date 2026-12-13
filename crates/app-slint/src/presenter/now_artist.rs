//! Панель «Сейчас играет»: блок «Об исполнителе» (фото и слушатели из Deezer, иначе — треки в фонотеке)
//! и номер текущей строки очереди для блока «Далее в очереди».
//!
//! Данные исполнителя берутся тем же запросом, что и страница исполнителя (`OnlineCommand::Artist`);
//! ответ сверяется по имени, поэтому страница и панель не мешают друг другу.

use core_model::i18n::{tr, trf, trn};
use core_model::*;
use slint::{Image, SharedString};

use super::{Presenter, TILE_COVER_PX};
use crate::AppWindow;
use crate::artwork::Target;

/// Исполнитель текущего трека для панели.
#[derive(Default)]
pub(super) struct NowArtistState {
    /// Имя, для которого показан блок (и отправлен запрос в сеть).
    name: String,
    picture: Option<CoverKey>,
}

impl Presenter {
    /// Трек сменился: обновить блок «Об исполнителе», если сменился исполнитель.
    pub(super) fn refresh_now_artist(&mut self, ui: &AppWindow, artist: &str) {
        if self.now_artist.name == artist {
            return;
        }
        self.now_artist = NowArtistState { name: artist.to_owned(), picture: None };
        self.artwork.forget_targets(|t| matches!(t, Target::NowArtist));
        ui.set_now_artist_picture(Image::default());
        ui.set_now_artist_has_picture(false);
        let local = self.tracks.iter().filter(|t| t.artist == artist).count();
        let meta = if local > 0 {
            trn(local as i64, "{n} трек в фонотеке", "{n} трека в фонотеке", "{n} треков в фонотеке")
        } else {
            String::new()
        };
        ui.set_now_artist_meta(meta.into());
        if !ui.get_online_metadata() || artist.trim().is_empty() || artist == "Неизвестный исполнитель" {
            return;
        }
        self.core.send(UiCommand::Online(OnlineCommand::Artist { name: artist.to_owned() }));
    }

    /// Повторить блок для текущего исполнителя (например, когда стали известны настройки сети).
    pub(super) fn now_artist_retry(&mut self, ui: &AppWindow) {
        let artist = ui.get_now_artist().to_string();
        self.now_artist.name.clear();
        self.refresh_now_artist(ui, &artist);
    }

    /// Ответ сети об исполнителе: если это исполнитель текущего трека — фото и слушатели в панель.
    pub(super) fn now_artist_online(&mut self, ui: &AppWindow, a: &ArtistOnline) {
        if a.query != self.now_artist.name || self.now_artist.name.is_empty() {
            return;
        }
        if let Some(n) = a.fans {
            ui.set_now_artist_meta(SharedString::from(fans_short(n)));
        }
        self.now_artist.picture = a.picture_key.clone();
        if let Some(key) = a.picture_key.clone()
            && let Some((img, _)) = self.request(&key, TILE_COVER_PX, Target::NowArtist)
        {
            self.set_now_artist_image(Some(img));
        }
    }

    pub(super) fn now_artist_key(&self) -> Option<CoverKey> {
        self.now_artist.picture.clone()
    }

    /// Фото исполнителя: круг прямо в пикселях (панель — полупрозрачное «стекло»).
    pub(super) fn set_now_artist_image(&mut self, img: Option<Image>) {
        let Some(ui) = self.ui() else { return };
        match img {
            Some(img) => {
                ui.set_now_artist_picture(crate::artwork::rounded(&img, 0.5));
                ui.set_now_artist_has_picture(true);
            }
            None => {
                ui.set_now_artist_picture(Image::default());
                ui.set_now_artist_has_picture(false);
            }
        }
    }
}

/// Слушатели Deezer коротко для узкой карточки панели: «2,1 тыс. слушателей».
fn fans_short(n: u64) -> String {
    let (v, unit) = match n {
        0..=999 => return trn(n as i64, "{n} слушатель", "{n} слушателя", "{n} слушателей"),
        1_000..=999_999 => (n as f64 / 1_000.0, tr("тыс.")),
        _ => (n as f64 / 1_000_000.0, tr("млн")),
    };
    let s = if v < 10.0 { format!("{v:.1}") } else { format!("{v:.0}") };
    trf("{} {} слушателей", &[&s.replace('.', ","), &unit])
}

#[cfg(test)]
mod tests {
    use super::fans_short;

    #[test]
    fn fans_are_short() {
        assert_eq!(fans_short(2_100), "2,1 тыс. слушателей");
        assert_eq!(fans_short(12_300_000), "12 млн слушателей");
    }
}
