//! MusicBrainz web service (WS/2), JSON format. Rate limit: 1 request per second.

use serde::Deserialize;

use crate::error::{MetaError, Result};
use crate::http::{Http, Service};

const BASE: &str = "https://musicbrainz.org/ws/2";
/// Duration window (± ms) applied to the `dur:` filter when a length is known.
const DURATION_WINDOW_MS: u64 = 10_000;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MbRecording {
    pub id: String,
    pub title: String,
    /// Display artist credit, e.g. "Daft Punk feat. Pharrell Williams".
    pub artist_credit: String,
    pub length_ms: Option<u64>,
    /// ISRCs are present only on lookups (`inc=isrcs`), usually empty in search results.
    pub isrcs: Vec<String>,
    pub releases: Vec<MbRelease>,
    /// MusicBrainz relevance score, 0..=100.
    pub score: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MbRelease {
    pub id: String,
    pub title: String,
    /// Release date as MusicBrainz gives it: "YYYY", "YYYY-MM" or "YYYY-MM-DD".
    pub date: Option<String>,
    pub release_group_id: Option<String>,
}

#[derive(Clone)]
pub struct MusicBrainz {
    http: Http,
}

impl MusicBrainz {
    pub fn new(http: Http) -> Self {
        Self { http }
    }

    /// Search recordings by title and artist, optionally constrained to a length.
    pub fn search_recordings(
        &self,
        title: &str,
        artist: &str,
        duration_ms: Option<u64>,
    ) -> Result<Vec<MbRecording>> {
        let query = recording_query(title, artist, duration_ms);
        let url = format!("{BASE}/recording");
        let params = [("query", query.as_str()), ("fmt", "json"), ("limit", "10")];
        match self.http.get_text(Service::MusicBrainz, &url, &params)? {
            Some(body) => parse_recording_search(&body),
            None => Ok(Vec::new()),
        }
    }

    /// ISRCs of one recording (a lookup, not a search).
    pub fn recording_isrcs(&self, recording_mbid: &str) -> Result<Vec<String>> {
        check_id(recording_mbid)?;
        let url = format!("{BASE}/recording/{recording_mbid}");
        match self.http.get_text(
            Service::MusicBrainz,
            &url,
            &[("inc", "isrcs"), ("fmt", "json")],
        )? {
            Some(body) => Ok(serde_json::from_str::<RawLookup>(&body)?.isrcs),
            None => Ok(Vec::new()),
        }
    }
}

/// Build the Lucene query used by [`MusicBrainz::search_recordings`].
pub fn recording_query(title: &str, artist: &str, duration_ms: Option<u64>) -> String {
    let mut q = format!("recording:{} AND artist:{}", phrase(title), phrase(artist));
    if let Some(ms) = duration_ms {
        let lo = ms.saturating_sub(DURATION_WINDOW_MS);
        let hi = ms.saturating_add(DURATION_WINDOW_MS);
        q.push_str(&format!(" AND dur:[{lo} TO {hi}]"));
    }
    q
}

/// Escape every Lucene special character with a backslash.
///
/// Specials per MusicBrainz search syntax: `+ - && || ! ( ) { } [ ] ^ " ~ * ? : \ /`.
/// Spaces are left alone, so the result is only safe as a single term, not as a
/// free-standing phrase: use [`phrase`] for titles and names.
pub fn escape_lucene(s: &str) -> String {
    const SPECIAL: &str = "+-&|!(){}[]^\"~*?:\\/";
    let mut out = String::with_capacity(s.len() + 4);
    for c in s.chars() {
        if SPECIAL.contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Wrap as a Lucene phrase: `"..."`, escaping only what a phrase needs (`\` and `"`).
pub fn phrase(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '\\' || c == '"' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// Parse a `/ws/2/recording?query=...&fmt=json` response body.
pub fn parse_recording_search(json: &str) -> Result<Vec<MbRecording>> {
    let raw: RawSearch = serde_json::from_str(json)?;
    Ok(raw.recordings.into_iter().map(MbRecording::from).collect())
}

fn check_id(id: &str) -> Result<()> {
    if !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        Ok(())
    } else {
        Err(MetaError::InvalidArgument(format!("bad MBID: {id:?}")))
    }
}

// ---- raw wire types ---------------------------------------------------------

#[derive(Deserialize)]
struct RawSearch {
    #[serde(default)]
    recordings: Vec<RawRecording>,
}

#[derive(Deserialize)]
struct RawLookup {
    #[serde(default)]
    isrcs: Vec<String>,
}

#[derive(Deserialize)]
struct RawRecording {
    id: String,
    #[serde(default)]
    score: u32,
    #[serde(default)]
    title: String,
    #[serde(default)]
    length: Option<u64>,
    #[serde(default, rename = "artist-credit")]
    artist_credit: Vec<RawCredit>,
    #[serde(default)]
    releases: Vec<RawRelease>,
    #[serde(default)]
    isrcs: Vec<String>,
}

#[derive(Deserialize)]
struct RawCredit {
    #[serde(default)]
    name: String,
    #[serde(default)]
    joinphrase: String,
    #[serde(default)]
    artist: Option<RawArtist>,
}

#[derive(Deserialize)]
struct RawArtist {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct RawRelease {
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    date: Option<String>,
    #[serde(default, rename = "release-group")]
    release_group: Option<RawReleaseGroup>,
}

#[derive(Deserialize)]
struct RawReleaseGroup {
    id: String,
}

impl From<RawRecording> for MbRecording {
    fn from(r: RawRecording) -> Self {
        let artist_credit = r
            .artist_credit
            .iter()
            .map(|c| {
                let name = if c.name.is_empty() {
                    c.artist.as_ref().map(|a| a.name.as_str()).unwrap_or("")
                } else {
                    c.name.as_str()
                };
                format!("{name}{}", c.joinphrase)
            })
            .collect::<String>()
            .trim()
            .to_string();

        Self {
            id: r.id,
            title: r.title,
            artist_credit,
            length_ms: r.length,
            isrcs: r.isrcs,
            releases: r.releases.into_iter().map(MbRelease::from).collect(),
            score: r.score,
        }
    }
}

impl From<RawRelease> for MbRelease {
    fn from(r: RawRelease) -> Self {
        Self {
            id: r.id,
            title: r.title,
            date: r.date.filter(|d| !d.is_empty()),
            release_group_id: r.release_group.map(|g| g.id),
        }
    }
}
