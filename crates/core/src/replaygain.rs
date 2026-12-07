//! Расчёт линейного множителя ReplayGain для трека (чистые функции, без состояния).

use core_model::ReplayGainMode;
use storage::ReplayGainTags;

/// Линейный множитель громкости трека по режиму, преампу (дБ) и тегам записи.
///
/// - `Off` → 1.0.
/// - `Track` берёт track-gain (откат на album-gain), `Album` берёт album-gain (откат на track-gain).
///   Пик берётся той же пары, что и gain; если пика нет, ограничения нет.
/// - Тегов громкости нет → 1.0 (преамп не применяется).
/// - Иначе `factor = 10^((gain + preamp) / 20)`, и если `factor * peak > 1`, то `factor = 1 / peak`
///   (защита от клиппинга).
pub fn replay_gain_factor(mode: ReplayGainMode, preamp_db: f32, tags: &ReplayGainTags) -> f32 {
    let (gain_db, peak) = match mode {
        ReplayGainMode::Off => return 1.0,
        ReplayGainMode::Track => pick(
            (tags.track_gain_db, tags.track_peak),
            (tags.album_gain_db, tags.album_peak),
        ),
        ReplayGainMode::Album => pick(
            (tags.album_gain_db, tags.album_peak),
            (tags.track_gain_db, tags.track_peak),
        ),
    };
    let Some(gain_db) = gain_db else {
        return 1.0;
    };
    let total_db = gain_db + f64::from(preamp_db);
    let mut factor = 10f64.powf(total_db / 20.0);
    if let Some(peak) = peak
        && peak > 0.0
        && factor * peak > 1.0
    {
        factor = 1.0 / peak;
    }
    factor as f32
}

/// Берёт `(gain, peak)` основного тега, если у него есть gain; иначе запасной целиком.
fn pick(
    primary: (Option<f64>, Option<f64>),
    fallback: (Option<f64>, Option<f64>),
) -> (Option<f64>, Option<f64>) {
    if primary.0.is_some() { primary } else { fallback }
}

/// Предел преампа в обе стороны, дБ (ползунок в настройках).
pub const PREAMP_LIMIT_DB: f32 = 12.0;

/// Преамп в допустимых пределах; нечисловое значение (NaN, бесконечность) → 0 дБ.
pub fn sanitize_preamp_db(preamp_db: f32) -> f32 {
    if preamp_db.is_finite() { preamp_db.clamp(-PREAMP_LIMIT_DB, PREAMP_LIMIT_DB) } else { 0.0 }
}

/// Разбор сохранённого преампа. Неразбираемое значение → `None` (ядро возьмёт 0 дБ),
/// число вне пределов ограничивается.
pub fn parse_preamp_db(value: &str) -> Option<f32> {
    let parsed: f32 = value.trim().parse().ok()?;
    parsed.is_finite().then(|| sanitize_preamp_db(parsed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    #[test]
    fn preamp_parsing_and_clamping() {
        assert_eq!(parse_preamp_db("-3.5"), Some(-3.5));
        assert_eq!(parse_preamp_db(" 2 "), Some(2.0));
        assert_eq!(parse_preamp_db("40"), Some(PREAMP_LIMIT_DB));
        assert_eq!(parse_preamp_db("-40"), Some(-PREAMP_LIMIT_DB));
        assert_eq!(parse_preamp_db("loud"), None);
        assert_eq!(parse_preamp_db("NaN"), None);
        assert_eq!(parse_preamp_db("inf"), None);
        assert_eq!(parse_preamp_db(""), None);
        assert_eq!(sanitize_preamp_db(f32::NAN), 0.0);
        assert_eq!(sanitize_preamp_db(99.0), PREAMP_LIMIT_DB);
    }

    fn tags(track: Option<(f64, Option<f64>)>, album: Option<(f64, Option<f64>)>) -> ReplayGainTags {
        ReplayGainTags {
            track_gain_db: track.map(|t| t.0),
            track_peak: track.and_then(|t| t.1),
            album_gain_db: album.map(|a| a.0),
            album_peak: album.and_then(|a| a.1),
        }
    }

    #[test]
    fn off_mode_is_unity() {
        let t = tags(Some((-6.0, None)), None);
        assert_eq!(replay_gain_factor(ReplayGainMode::Off, 3.0, &t), 1.0);
    }

    #[test]
    fn track_gain_converts_db_to_linear() {
        let t = tags(Some((-6.0206, None)), None);
        assert!(approx(replay_gain_factor(ReplayGainMode::Track, 0.0, &t), 0.5));
        let up = tags(Some((6.0206, None)), None);
        assert!(approx(replay_gain_factor(ReplayGainMode::Track, 0.0, &up), 2.0));
    }

    #[test]
    fn untagged_is_unity_even_with_preamp() {
        let t = ReplayGainTags::default();
        assert_eq!(replay_gain_factor(ReplayGainMode::Track, 6.0, &t), 1.0);
        assert_eq!(replay_gain_factor(ReplayGainMode::Album, -6.0, &t), 1.0);
    }

    #[test]
    fn preamp_adds_to_gain() {
        let t = tags(Some((-6.0206, None)), None);
        assert!(approx(replay_gain_factor(ReplayGainMode::Track, 6.0206, &t), 1.0));
    }

    #[test]
    fn track_mode_falls_back_to_album_and_album_mode_to_track() {
        let only_album = tags(None, Some((-12.0412, None)));
        assert!(approx(replay_gain_factor(ReplayGainMode::Track, 0.0, &only_album), 0.25));
        let only_track = tags(Some((-6.0206, None)), None);
        assert!(approx(replay_gain_factor(ReplayGainMode::Album, 0.0, &only_track), 0.5));
    }

    #[test]
    fn album_mode_prefers_album_values() {
        let t = tags(Some((-6.0206, None)), Some((-12.0412, None)));
        assert!(approx(replay_gain_factor(ReplayGainMode::Album, 0.0, &t), 0.25));
        assert!(approx(replay_gain_factor(ReplayGainMode::Track, 0.0, &t), 0.5));
    }

    #[test]
    fn clipping_protection_caps_at_peak() {
        // +6 dB is about 1.995x; with peak 0.8 that would clip, so the factor becomes 1 / 0.8.
        let t = tags(Some((6.0206, Some(0.8))), None);
        assert!(approx(replay_gain_factor(ReplayGainMode::Track, 0.0, &t), 1.25));
    }

    #[test]
    fn peak_below_limit_does_not_change_factor() {
        let t = tags(Some((-6.0206, Some(0.9))), None);
        assert!(approx(replay_gain_factor(ReplayGainMode::Track, 0.0, &t), 0.5));
    }

    #[test]
    fn peak_is_taken_from_the_same_pair_as_gain() {
        // Album gain is used (track gain missing); its peak limits, the track peak is ignored.
        let t = tags(Some((0.0, None)), Some((6.0206, Some(0.5))));
        assert!(approx(replay_gain_factor(ReplayGainMode::Album, 0.0, &t), 2.0));
        assert!(approx(replay_gain_factor(ReplayGainMode::Track, 0.0, &t), 1.0));
    }
}
