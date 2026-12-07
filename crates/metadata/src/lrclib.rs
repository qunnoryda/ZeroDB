//! LRCLIB (lrclib.net). No key. Polite limit: 2 requests per second.
//!
//! [`Lrclib::lyrics`] tries the exact `/api/get` lookup first and falls back to
//! `/api/search`. [`parse_lrc`] turns synced (LRC) text into timed lines.

use serde::Deserialize;

use crate::error::Result;
use crate::http::{Http, Service};
use crate::matching::normalize;

const BASE: &str = "https://lrclib.net/api";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lyrics {
    pub plain: Option<String>,
    /// Raw LRC text; feed it to [`parse_lrc`] for timed lines.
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
}

impl LrcRecord {
    fn has_lyrics(&self) -> bool {
        non_empty(&self.plain_lyrics).is_some() || non_empty(&self.synced_lyrics).is_some()
    }

    fn into_lyrics(self) -> Option<Lyrics> {
        let plain = non_empty(&self.plain_lyrics).map(str::to_owned);
        let synced = non_empty(&self.synced_lyrics).map(str::to_owned);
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
        let secs = duration_ms.map(|ms| ((ms + 500) / 1000).to_string());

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
        let want_secs = duration_ms.map(|ms| ms as f64 / 1000.0);

        let best = records
            .into_iter()
            .filter(|r| r.has_lyrics() && normalize(&r.track_name) == want_title)
            .min_by(|a, b| {
                let da = dist(a.duration, want_secs);
                let db = dist(b.duration, want_secs);
                da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
            });
        Ok(best.map(LrcRecord::into_hit))
    }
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
pub fn parse_lrc(text: &str) -> Vec<(u64, String)> {
    let text = text.trim_start_matches('\u{feff}');
    let mut out = Vec::new();

    for line in text.lines() {
        let mut rest = line.trim_start();
        let mut stamps = Vec::new();

        while let Some(after_bracket) = rest.strip_prefix('[') {
            let Some(end) = after_bracket.find(']') else {
                break;
            };
            if let Some(ms) = parse_timestamp(&after_bracket[..end]) {
                stamps.push(ms);
            }
            // Metadata tags are consumed and ignored.
            rest = &after_bracket[end + 1..];
        }

        if stamps.is_empty() {
            continue;
        }
        let content = rest.trim();
        for ms in stamps {
            out.push((ms, content.to_owned()));
        }
    }

    out.sort_by_key(|(ms, _)| *ms);
    out
}

/// `mm:ss`, `mm:ss.x`, `mm:ss.xx`, `mm:ss.xxx` -> milliseconds. `None` for anything else.
fn parse_timestamp(tag: &str) -> Option<u64> {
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
    Some(minutes * 60_000 + seconds * 1000 + millis)
}
