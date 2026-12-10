//! Эквалайзер в «Настройках → Звук».

use std::rc::Rc;

use core_model::*;
use slint::{ModelRc, SharedString, VecModel};

use super::Presenter;
use crate::{AppWindow, EqBandData};

pub(super) struct EqState {
    eq: Equalizer,
    bands: Rc<VecModel<EqBandData>>,
}

impl EqState {
    pub(super) fn new(ui: &AppWindow) -> Self {
        let s = Self { eq: Equalizer::default(), bands: Rc::new(VecModel::default()) };
        ui.set_eq_bands(ModelRc::from(s.bands.clone()));
        Self::relabel_presets(ui);
        s
    }

    /// Названия пресетов на текущем языке (при создании и при смене языка).
    pub(super) fn relabel_presets(ui: &AppWindow) {
        let names: Vec<SharedString> = EQ_PRESETS.iter().map(|p| preset_label(p.name).into()).collect();
        ui.set_eq_presets(ModelRc::from(Rc::new(VecModel::from(names))));
    }
}

/// Новые настройки после того, как пользователь сдвинул полосу `band` (−1 — преамп).
fn with_band(mut eq: Equalizer, band: i32, db: f32) -> Equalizer {
    match usize::try_from(band) {
        Ok(i) if i < EQ_BANDS => {
            eq.bands_db[i] = db;
            eq.preset = None;
        }
        Ok(_) => return eq,
        Err(_) => eq.preamp_db = db,
    }
    eq.sanitized()
}

impl Presenter {
    /// Показать настройки (сохранённые ядром или после действия пользователя).
    pub(super) fn show_equalizer(&mut self, ui: &AppWindow, eq: Equalizer) {
        self.eq.eq = eq;
        ui.set_eq_enabled(eq.enabled);
        ui.set_eq_preset(eq.preset.map_or(-1, |p| p as i32));
        ui.set_eq_preamp(eq.preamp_db);
        let rows: Vec<EqBandData> = EQ_BAND_LABELS
            .iter()
            .zip(eq.bands_db)
            .map(|(l, db)| EqBandData { label: (*l).into(), db })
            .collect();
        self.eq.bands.set_vec(rows);
    }

    fn set_equalizer(&mut self, eq: Equalizer) {
        let Some(ui) = self.ui() else { return };
        self.show_equalizer(&ui, eq);
        self.core.send(UiCommand::SetEqualizer { eq });
    }

    pub fn eq_enabled_changed(&mut self, on: bool) {
        let eq = Equalizer { enabled: on, ..self.eq.eq };
        self.set_equalizer(eq);
    }

    pub fn eq_preset_selected(&mut self, index: i32) {
        let Ok(i) = usize::try_from(index) else { return };
        let eq = Equalizer { enabled: true, ..self.eq.eq }.with_preset(i);
        self.set_equalizer(eq);
    }

    pub fn eq_band_changed(&mut self, band: i32, db: f32) {
        let eq = with_band(self.eq.eq, band, db);
        self.set_equalizer(eq);
    }

    pub fn eq_reset(&mut self) {
        let eq = Equalizer { enabled: self.eq.eq.enabled, ..Equalizer::default() };
        self.set_equalizer(eq);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn band_move_makes_custom_preamp_keeps_preset() {
        let eq = Equalizer::default().with_preset(1);
        let moved = with_band(eq, 3, 4.5);
        assert_eq!(moved.preset, None);
        assert_eq!(moved.bands_db[3], 4.5);
        let pre = with_band(eq, -1, -3.0);
        assert_eq!(pre.preset, Some(1));
        assert_eq!(pre.preamp_db, -3.0);
        assert_eq!(with_band(eq, 10, 5.0), eq);
        assert_eq!(with_band(eq, 0, 99.0).bands_db[0], EQ_LIMIT_DB);
    }
}

/// Название пресета для показа (в `EQ_PRESETS` — русские ключи; литералы здесь нужны сборщику строк).
fn preset_label(name: &str) -> String {
    use core_model::i18n::tr;
    match name {
        "Ровно" => tr("Ровно"),
        "Больше баса" => tr("Больше баса"),
        "Меньше баса" => tr("Меньше баса"),
        "Больше высоких" => tr("Больше высоких"),
        "Вокал" => tr("Вокал"),
        "Рок" => tr("Рок"),
        "Электроника" => tr("Электроника"),
        "Классика" => tr("Классика"),
        other => other.to_string(),
    }
}
