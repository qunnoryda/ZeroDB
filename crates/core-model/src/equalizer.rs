//! 10-полосный эквалайзер. Хранится в `kv_settings` (`playback.eq`).

/// Число полос.
pub const EQ_BANDS: usize = 10;
/// Подписи полос (центральные частоты).
pub const EQ_BAND_LABELS: [&str; EQ_BANDS] = ["31", "62", "125", "250", "500", "1K", "2K", "4K", "8K", "16K"];
/// Предел полосы и преампа, дБ (в обе стороны).
pub const EQ_LIMIT_DB: f32 = 12.0;

/// Настройки эквалайзера.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Equalizer {
    pub enabled: bool,
    /// Номер пресета в [`EQ_PRESETS`] или `None` — «Свой».
    pub preset: Option<usize>,
    pub preamp_db: f32,
    pub bands_db: [f32; EQ_BANDS],
}

impl Default for Equalizer {
    fn default() -> Self {
        Self { enabled: false, preset: Some(0), preamp_db: 0.0, bands_db: [0.0; EQ_BANDS] }
    }
}

/// Пресет: название и полосы (дБ). Преамп пресета снимает подъём, чтобы не было перегруза.
pub struct EqPreset {
    pub name: &'static str,
    pub bands_db: [f32; EQ_BANDS],
}

pub const EQ_PRESETS: [EqPreset; 8] = [
    EqPreset { name: "Ровно", bands_db: [0.0; EQ_BANDS] },
    EqPreset { name: "Больше баса", bands_db: [6.0, 5.0, 4.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0] },
    EqPreset { name: "Меньше баса", bands_db: [-6.0, -5.0, -4.0, -2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0] },
    EqPreset { name: "Больше высоких", bands_db: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 2.0, 4.0, 5.0, 6.0] },
    EqPreset { name: "Вокал", bands_db: [-2.0, -2.0, -1.0, 1.0, 3.0, 4.0, 3.0, 1.0, 0.0, -1.0] },
    EqPreset { name: "Рок", bands_db: [4.0, 3.0, 2.0, 0.0, -1.0, -1.0, 1.0, 2.0, 3.0, 4.0] },
    EqPreset { name: "Электроника", bands_db: [5.0, 4.0, 1.0, 0.0, -2.0, 1.0, 0.0, 1.0, 4.0, 5.0] },
    EqPreset { name: "Классика", bands_db: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, -2.0, -3.0, -3.0, -4.0] },
];

fn clamp_db(db: f32) -> f32 {
    if db.is_finite() { (db.clamp(-EQ_LIMIT_DB, EQ_LIMIT_DB) * 10.0).round() / 10.0 } else { 0.0 }
}

impl Equalizer {
    /// Значения в пределах `±EQ_LIMIT_DB` с шагом 0,1 дБ; неизвестный пресет → «Свой».
    pub fn sanitized(mut self) -> Self {
        self.preamp_db = clamp_db(self.preamp_db);
        for b in &mut self.bands_db {
            *b = clamp_db(*b);
        }
        if self.preset.is_some_and(|p| p >= EQ_PRESETS.len()) {
            self.preset = None;
        }
        self
    }

    /// Применить пресет: полосы пресета и преамп минус наибольший подъём.
    pub fn with_preset(mut self, index: usize) -> Self {
        let Some(p) = EQ_PRESETS.get(index) else { return self };
        self.preset = Some(index);
        self.bands_db = p.bands_db;
        let peak = p.bands_db.iter().copied().fold(0.0f32, f32::max);
        self.preamp_db = -peak;
        self
    }

    /// Значение для `kv_settings`: `1;<пресет или ->;<преамп>;<10 полос через запятую>`.
    pub fn as_setting(&self) -> String {
        let preset = self.preset.map_or("-".to_owned(), |p| p.to_string());
        let bands: Vec<String> = self.bands_db.iter().map(|b| b.to_string()).collect();
        format!("{};{preset};{};{}", u8::from(self.enabled), self.preamp_db, bands.join(","))
    }

    /// Разбор значения из `kv_settings`; испорченное значение → `None`.
    pub fn from_setting(value: &str) -> Option<Self> {
        let mut parts = value.split(';');
        let enabled = match parts.next()? {
            "1" => true,
            "0" => false,
            _ => return None,
        };
        let preset = match parts.next()? {
            "-" => None,
            p => Some(p.parse().ok()?),
        };
        let preamp_db = parts.next()?.parse().ok()?;
        let bands: Vec<f32> = parts.next()?.split(',').map(|b| b.parse().ok()).collect::<Option<_>>()?;
        if parts.next().is_some() {
            return None;
        }
        let bands_db: [f32; EQ_BANDS] = bands.try_into().ok()?;
        Some(Self { enabled, preset, preamp_db, bands_db }.sanitized())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setting_round_trip() {
        let mut e = Equalizer::default().with_preset(5);
        e.enabled = true;
        assert_eq!(Equalizer::from_setting(&e.as_setting()), Some(e));
        e.preset = None;
        e.bands_db[2] = -3.5;
        assert_eq!(Equalizer::from_setting(&e.as_setting()), Some(e));
    }

    #[test]
    fn bad_settings_rejected() {
        for bad in ["", "2;0;0;0,0,0,0,0,0,0,0,0,0", "1;0;x;0,0,0,0,0,0,0,0,0,0", "1;0;0;0,0,0", "1;0;0;0,0,0,0,0,0,0,0,0,0;9"] {
            assert_eq!(Equalizer::from_setting(bad), None, "{bad}");
        }
    }

    #[test]
    fn clamped_and_unknown_preset_is_custom() {
        let e = Equalizer::from_setting("1;42;-40;99,0,0,0,0,0,0,0,0,0").unwrap();
        assert_eq!(e.preset, None);
        assert_eq!(e.preamp_db, -EQ_LIMIT_DB);
        assert_eq!(e.bands_db[0], EQ_LIMIT_DB);
    }

    #[test]
    fn preset_preamp_removes_boost() {
        let e = Equalizer::default().with_preset(1);
        assert_eq!(e.preamp_db, -6.0);
        assert_eq!(Equalizer::default().with_preset(2).preamp_db, 0.0);
    }
}
