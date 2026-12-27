//! LRCLIB (lrclib.net). No key. Polite limit: 2 requests per second.
//!
//! [`Lrclib::lyrics`] tries the exact `/api/get` lookup first and falls back to
//! `/api/search`. [`parse_lrc`] turns synced (LRC) text into timed lines.

use serde::Deserialize;

use crate::error::Result;
use crate::http::{Http, Service};
use crate::matching::normalize;
use crate::words::{lyricsfile_to_lrc, parse_lrc_lines};

const BASE: &str = "https://lrclib.net/api";
/// Длительность, которую принимает `/api/get`, с; на другую сервер отвечает 400.
const DURATION_SECS: std::ops::RangeInclusive<u64> = 1..=3600;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lyrics {
    pub plain: Option<String>,
    /// Raw LRC text (extended LRC when the record is timed by word); see [`parse_lrc_lines`].
    pub synced: Option<String>,
    pub instrumental: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LrcRecord {
    #[serde(rename = "trackName", default)]
    pub track_name: String,
    #[serde(rename = "artistName", default)]
    pub artist_name: String,
    /// Seconds, fractional.
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default)]
    pub instrumental: bool,
    #[serde(rename = "plainLyrics", default)]
    pub plain_lyrics: Option<String>,
    #[serde(rename = "syncedLyrics", default)]
    pub synced_lyrics: Option<String>,
    /// В `lyricsfile` есть время каждого слова.
    #[serde(rename = "hasWordSync", default)]
    pub has_word_sync: bool,
    /// Тот же текст в YAML; только в нём LRCLIB отдаёт слова.
    #[serde(default)]
    pub lyricsfile: Option<String>,
}

impl LrcRecord {
    fn has_lyrics(&self) -> bool {
        non_empty(&self.plain_lyrics).is_some() || non_empty(&self.synced_lyrics).is_some()
    }

    fn into_lyrics(self) -> Option<Lyrics> {
        let plain = non_empty(&self.plain_lyrics).map(str::to_owned);
        let words = self.lyricsfile.as_deref().filter(|_| self.has_word_sync).and_then(lyricsfile_to_lrc);
        let synced = words.or_else(|| non_empty(&self.synced_lyrics).map(str::to_owned));
        if plain.is_none() && synced.is_none() && !self.instrumental {
            return None;
        }
        Some(Lyrics {
            plain,
            synced,
            instrumental: self.instrumental,
        })
    }
}

/// Запись LRCLIB, из которой взят текст: нужна название и исполнитель для проверки совпадения.
#[derive(Debug, Clone, PartialEq)]
pub struct LrcHit {
    pub track_name: String,
    pub artist_name: String,
    pub duration_ms: Option<u64>,
    /// `None`, если в записи нет ни текста, ни пометки «инструментал».
    pub lyrics: Option<Lyrics>,
}

impl LrcRecord {
    fn into_hit(self) -> LrcHit {
        let duration_ms = self
            .duration
            .filter(|s| s.is_finite() && *s >= 0.0)
            .map(|s| (s * 1000.0).round() as u64);
        LrcHit {
            track_name: self.track_name.clone(),
            artist_name: self.artist_name.clone(),
            duration_ms,
            lyrics: self.into_lyrics(),
        }
    }
}

#[derive(Clone)]
pub struct Lrclib {
    http: Http,
}

impl Lrclib {
    pub fn new(http: Http) -> Self {
        Self { http }
    }

    /// Find lyrics for a track. `duration_ms` narrows the match when known.
    /// Returns `Ok(None)` if nothing usable was found.
    pub fn lyrics(
        &self,
        title: &str,
        artist: &str,
        album: Option<&str>,
        duration_ms: Option<u64>,
    ) -> Result<Option<Lyrics>> {
        Ok(self.hit(title, artist, album, duration_ms)?.and_then(|h| h.lyrics))
    }

    /// Как [`Lrclib::lyrics`], но возвращает и запись целиком (название, исполнитель, длительность).
    /// `Ok(None)`, если LRCLIB не нашёл записи.
    pub fn hit(
        &self,
        title: &str,
        artist: &str,
        album: Option<&str>,
        duration_ms: Option<u64>,
    ) -> Result<Option<LrcHit>> {
        // Без названия или исполнителя сервер отвечает 400, а чужой текст по одному названию не берём.
        if title.trim().is_empty() || artist.trim().is_empty() {
            return Ok(None);
        }
        let secs = duration_param(duration_ms);

        let mut exact: Vec<(&str, &str)> = vec![("track_name", title), ("artist_name", artist)];
        if let Some(a) = album.filter(|a| !a.is_empty()) {
            exact.push(("album_name", a));
        }
        if let Some(s) = secs.as_deref() {
            exact.push(("duration", s));
        }

        if let Some(body) = self
            .http
            .get_text(Service::Lrclib, &format!("{BASE}/get"), &exact)?
        {
            let rec: LrcRecord = serde_json::from_str(&body)?;
            return Ok(Some(rec.into_hit()));
        }

        // Fallback: fuzzy search. Keep only records whose title normalizes to ours,
        // then prefer the one whose duration is closest.
        let loose = [("track_name", title), ("artist_name", artist)];
        let Some(body) = self
            .http
            .get_text(Service::Lrclib, &format!("{BASE}/search"), &loose)?
        else {
            return Ok(None);
        };
        let records = parse_search(&body)?;
        let want_title = normalize(title);
        let want_artist = normalize(artist);
        let want_secs = duration_ms.map(|ms| ms as f64 / 1000.0);

        // Без совпадения исполнителя текст чужой песни с тем же названием не берём.
        let best = records
            .into_iter()
            .filter(|r| {
                r.has_lyrics()
                    && normalize(&r.track_name) == want_title
                    && artist_matches(&normalize(&r.artist_name), &want_artist)
            })
            .min_by(|a, b| {
                // Разница до 2 с — та же запись: среди таких лучше размеченная по словам, затем по строкам.
                let key = |r: &LrcRecord| {
                    let d = dist(r.duration, want_secs);
                    (if d <= 2.0 { 0.0 } else { d }, !r.has_word_sync, non_empty(&r.synced_lyrics).is_none(), d)
                };
                key(a).partial_cmp(&key(b)).unwrap_or(std::cmp::Ordering::Equal)
            });
        Ok(best.map(LrcRecord::into_hit))
    }
}

/// Параметр `duration` для `/api/get`; None — длительность неизвестна или вне [`DURATION_SECS`].
fn duration_param(duration_ms: Option<u64>) -> Option<String> {
    let secs = duration_ms?.saturating_add(500) / 1000;
    DURATION_SECS.contains(&secs).then(|| secs.to_string())
}

/// Parse a single `/api/get` record.
pub fn parse_record(json: &str) -> Result<LrcRecord> {
    Ok(serde_json::from_str(json)?)
}

/// Parse a `/api/search` response (a JSON array of records).
pub fn parse_search(json: &str) -> Result<Vec<LrcRecord>> {
    Ok(serde_json::from_str(json)?)
}

fn non_empty(s: &Option<String>) -> Option<&str> {
    s.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

fn dist(candidate: Option<f64>, want: Option<f64>) -> f64 {
    match (candidate, want) {
        (Some(c), Some(w)) => (c - w).abs(),
        // Unknown length cannot be ranked; push such records to the back.
        (None, Some(_)) => f64::MAX,
        _ => 0.0,
    }
}

/// Parse LRC (synced lyrics) text into `(timestamp_ms, line)` pairs, sorted by time.
///
/// - `[mm:ss]`, `[mm:ss.xx]` and `[mm:ss.xxx]` are supported; minutes may exceed 59.
/// - A line may carry several timestamps; each yields its own entry with the same text.
/// - Metadata tags such as `[ti:…]`, `[ar:…]`, `[offset:…]` are ignored.
/// - Lines without any timestamp are dropped. Timestamped lines with empty text are kept
///   (they mark instrumental breaks).
/// Метки слов расширенного LRC (`<mm:ss.xx>`) в текст не попадают; сами слова — [`parse_lrc_lines`].
pub fn parse_lrc(text: &str) -> Vec<(u64, String)> {
    parse_lrc_lines(text).into_iter().map(|l| (l.time_ms, l.text)).collect()
}

/// Исполнитель совпадает, если одно имя содержит другое («A» и «A feat. B»).
fn artist_matches(got: &str, want: &str) -> bool {
    !got.is_empty() && !want.is_empty() && (got.contains(want) || want.contains(got))
}

/// `mm:ss`, `mm:ss.x`, `mm:ss.xx`, `mm:ss.xxx` -> milliseconds. `None` for anything else.
pub(crate) fn parse_timestamp(tag: &str) -> Option<u64> {
    let (min, sec) = tag.split_once(':')?;
    if min.is_empty() || !min.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (sec_whole, frac) = match sec.split_once('.') {
        Some((s, f)) => (s, Some(f)),
        None => (sec, None),
    };
    if sec_whole.is_empty() || !sec_whole.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let minutes: u64 = min.parse().ok()?;
    let seconds: u64 = sec_whole.parse().ok()?;
    if seconds >= 60 {
        return None;
    }
    let millis = match frac {
        None => 0,
        Some(f) => {
            if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            // Fraction is read as a decimal and scaled to milliseconds:
            // ".5" -> 500, ".34" -> 340 (centiseconds), ".345" -> 345.
            let digits: String = f.chars().take(3).collect();
            let n: u64 = digits.parse().ok()?;
            n * 10u64.pow(3 - digits.len() as u32)
        }
    };
    // Огромные минуты ("[99999999999999:00]") не должны переполнять u64.
    minutes
        .checked_mul(60_000)?
        .checked_add(seconds * 1000 + millis)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn huge_minutes_timestamp_is_dropped_not_overflowed() {
        let lrc = "[99999999999999999:00.00] huge\n[01:02.50] ok";
        assert_eq!(parse_lrc(lrc), vec![(62_500, "ok".to_string())]);
        assert_eq!(parse_timestamp("9999999999999999:00"), None);
    }

    #[test]
    fn duration_outside_server_limits_is_not_sent() {
        assert_eq!(duration_param(Some(185_600)).as_deref(), Some("186"));
        assert_eq!(duration_param(Some(3_600_000)).as_deref(), Some("3600"));
        for ms in [None, Some(0), Some(499), Some(3_600_500), Some(u64::MAX)] {
            assert_eq!(duration_param(ms), None, "{ms:?}");
        }
    }

    #[test]
    fn empty_title_or_artist_is_a_miss_without_request() {
        let lr = Lrclib::new(Http::new());
        assert_eq!(lr.hit("Numb", " ", None, None).unwrap(), None);
        assert_eq!(lr.hit("", "Linkin Park", None, None).unwrap(), None);
    }

    #[test]
    fn artist_match_allows_featured_but_not_other_artist() {
        assert!(artist_matches("artist feat other", "artist"));
        assert!(artist_matches("artist", "artist"));
        assert!(!artist_matches("someone else", "artist"));
        assert!(!artist_matches("", "artist"));
    }

    #[test]
    fn normal_timestamps_still_parse() {
        assert_eq!(parse_timestamp("00:12.34"), Some(12_340));
        assert_eq!(parse_timestamp("120:00"), Some(7_200_000));
    }
}
