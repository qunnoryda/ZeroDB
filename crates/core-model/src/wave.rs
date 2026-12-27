//! «Моя волна»: бесконечный поток под вкус слушателя. Команды и состояние между экраном и ядром
//! (`core/src/service/wave.rs`). Набор настроек и их смысл — те же, что в приложении для телефона.

/// Занятие. Код (`code`) хранится в настройках: не менять.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaveActivity {
    /// «Просыпаюсь»
    WakeUp,
    /// «В дороге»
    Road,
    /// «Работаю»
    Work,
    /// «Тренируюсь»
    Sport,
    /// «Засыпаю»
    Sleep,
}

/// Знакомство с музыкой.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaveFamiliarity {
    /// «Любимое»: только избранное.
    Favorite,
    /// «Незнакомое»: чего ещё не было ни в истории, ни в фонотеке.
    Discover,
    /// «Популярное»: известные песни похожих исполнителей.
    Popular,
}

/// Настроение.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaveMood {
    /// «Бодрое»
    Energetic,
    /// «Весёлое»
    Happy,
    /// «Спокойное»
    Calm,
    /// «Грустное»
    Sad,
}

/// Пожелания слушателя; `None` — выбор за потоком.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WaveSettings {
    pub activity: Option<WaveActivity>,
    pub familiarity: Option<WaveFamiliarity>,
    pub mood: Option<WaveMood>,
}

macro_rules! codes {
    ($t:ident { $($v:ident => $c:literal),+ $(,)? }) => {
        impl $t {
            pub const ALL: &'static [Self] = &[$(Self::$v),+];

            pub fn code(self) -> &'static str {
                match self { $(Self::$v => $c),+ }
            }

            pub fn from_code(code: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|v| v.code() == code)
            }
        }
    };
}

codes!(WaveActivity { WakeUp => "wake_up", Road => "road", Work => "work", Sport => "sport", Sleep => "sleep" });
codes!(WaveFamiliarity { Favorite => "favorite", Discover => "discover", Popular => "popular" });
codes!(WaveMood { Energetic => "energetic", Happy => "happy", Calm => "calm", Sad => "sad" });

impl WaveSettings {
    /// Запись для `kv_settings`: «road,,calm».
    pub fn encode(&self) -> String {
        let part = |c: Option<&'static str>| c.unwrap_or_default();
        format!(
            "{},{},{}",
            part(self.activity.map(WaveActivity::code)),
            part(self.familiarity.map(WaveFamiliarity::code)),
            part(self.mood.map(WaveMood::code))
        )
    }

    /// Неизвестные и пропущенные части — «выбор за потоком».
    pub fn decode(value: &str) -> Self {
        let mut parts = value.split(',');
        Self {
            activity: parts.next().and_then(WaveActivity::from_code),
            familiarity: parts.next().and_then(WaveFamiliarity::from_code),
            mood: parts.next().and_then(WaveMood::from_code),
        }
    }
}

/// Команды «Моей волны».
#[derive(Clone, Debug)]
pub enum WaveCommand {
    /// Включить волну: очередь заменяется потоком. Пауза и продолжение — обычными командами плеера.
    Start,
    /// Новые пожелания. Играющая волна перестраивается: текущий трек доигрывает, следующие подбираются заново.
    SetSettings(WaveSettings),
    /// «Не нравится» текущему треку волны: сразу следующий, этот больше не предлагается.
    Dislike,
    /// Забыть все «Не нравится».
    ForgetDislikes,
}

/// Состояние волны (`CoreEvent::Wave`): приходит при запуске и при каждом изменении.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WaveState {
    /// Очередь сейчас ведёт волна.
    pub active: bool,
    /// Подбираются первые треки.
    pub loading: bool,
    pub settings: WaveSettings,
    /// Почему волна не включилась (уже переведено). `None` — ошибки нет.
    pub error: Option<String>,
    /// Сколько треков отмечено «Не нравится».
    pub dislikes: u32,
    /// Играющий трек поставила волна: ему можно сказать «Не нравится».
    pub can_dislike: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_a_round_trip() {
        let all = WaveSettings {
            activity: Some(WaveActivity::Road),
            familiarity: None,
            mood: Some(WaveMood::Calm),
        };
        assert_eq!(all.encode(), "road,,calm");
        for s in [all, WaveSettings::default()] {
            assert_eq!(WaveSettings::decode(&s.encode()), s);
        }
        assert_eq!(WaveSettings::decode("нет,такого"), WaveSettings::default());
        assert_eq!(WaveSettings::decode(""), WaveSettings::default());
    }
}
