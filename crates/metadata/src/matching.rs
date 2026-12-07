//! Pure track-matching helpers.
//!
//! Score = title 0.45 + artist 0.35 + duration 0.20, minus 0.45 when the version
//! tags disagree (Live, Remix, Acoustic, Radio Edit, ...). Clamped to 0..=1.
//! An ISRC match with |Δ duration| ≤ 15 s short-circuits to `Auto`.

use crate::deezer::DzTrack;
use crate::itunes::ItTrack;
use crate::musicbrainz::MbRecording;

/// Score at or above which a candidate is linked automatically.
pub const AUTO_THRESHOLD: f32 = 0.85;
/// Score at or above which a candidate is offered as "doubtful" (user confirms).
pub const DOUBTFUL_THRESHOLD: f32 = 0.65;

const W_TITLE: f32 = 0.45;
const W_ARTIST: f32 = 0.35;
const W_DURATION: f32 = 0.20;
const VERSION_PENALTY: f32 = 0.45;
/// Duration difference at or below which the duration score is full.
const DUR_FULL_S: f32 = 2.0;
/// Duration difference at or above which the duration score is zero.
const DUR_ZERO_S: f32 = 15.0;
/// ISRC rule tolerance.
const ISRC_MAX_DELTA_MS: u64 = 15_000;

/// The local track we are trying to match.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrackQuery {
    pub title: String,
    pub artist: String,
    pub duration_ms: Option<u64>,
    pub isrc: Option<String>,
}

/// A candidate from an external service, normalized to the matcher's view.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Candidate {
    pub title: String,
    pub artist: String,
    pub duration_ms: Option<u64>,
    pub isrc: Option<String>,
}

impl From<&MbRecording> for Candidate {
    fn from(r: &MbRecording) -> Self {
        Self {
            title: r.title.clone(),
            artist: r.artist_credit.clone(),
            duration_ms: r.length_ms,
            isrc: r.isrcs.first().cloned(),
        }
    }
}

impl From<&DzTrack> for Candidate {
    fn from(t: &DzTrack) -> Self {
        Self {
            title: t.title.clone(),
            artist: t.artist.clone(),
            duration_ms: Some(u64::from(t.duration_s) * 1000),
            isrc: t.isrc.clone(),
        }
    }
}

impl From<&ItTrack> for Candidate {
    fn from(t: &ItTrack) -> Self {
        Self {
            title: t.track_name.clone(),
            artist: t.artist_name.clone(),
            duration_ms: t.track_time_millis,
            isrc: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Link automatically.
    Auto,
    /// Offer to the user for confirmation.
    Doubtful,
    /// No link.
    NoMatch,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MatchResult {
    pub score: f32,
    pub verdict: Verdict,
    /// True when the verdict comes from the ISRC rule rather than the score.
    pub via_isrc: bool,
}

/// Version kinds recognised in titles, from brackets or a dash suffix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VersionTag {
    Live,
    Remix,
    Acoustic,
    RadioEdit,
    Remaster,
    Instrumental,
    Extended,
    Demo,
    Karaoke,
    Cover,
}

/// Keyword phrases per tag. Matched against the normalized segment, padded with spaces.
const KEYWORDS: &[(VersionTag, &[&str])] = &[
    (VersionTag::Live, &[" live "]),
    (VersionTag::Remix, &[" remix ", " rmx "]),
    (VersionTag::Acoustic, &[" acoustic "]),
    (
        VersionTag::RadioEdit,
        &[" radio edit ", " radio version ", " radio mix "],
    ),
    (
        VersionTag::Remaster,
        &[" remaster ", " remastered ", " remastering "],
    ),
    (VersionTag::Instrumental, &[" instrumental "]),
    (VersionTag::Extended, &[" extended ", " extended mix "]),
    (VersionTag::Demo, &[" demo "]),
    (VersionTag::Karaoke, &[" karaoke "]),
    (VersionTag::Cover, &[" cover "]),
];

/// Lowercase, drop diacritics (light), strip "feat./ft." parts, turn punctuation into
/// spaces (apostrophes are dropped so "Don't" becomes "dont"), collapse spaces.
pub fn normalize(s: &str) -> String {
    let lower = s.to_lowercase();
    let base = strip_featuring(&lower);

    let mut folded = String::with_capacity(base.len());
    for ch in base.chars() {
        match ch {
            'ß' => folded.push_str("ss"),
            '\'' | '\u{2019}' | '`' => {}
            c if c.is_alphanumeric() => folded.push(fold_diacritic(c)),
            _ => folded.push(' '),
        }
    }
    folded.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Most significant version tag found in `s` (first in declaration order), if any.
pub fn version_tag(s: &str) -> Option<VersionTag> {
    version_tags(s).into_iter().next()
}

/// All version tags found in `s`, sorted and de-duplicated. Only bracketed groups
/// `(...)`, `[...]` and dash suffixes (`Title - Live 2011`) are inspected, so a word
/// such as "Live" inside the title proper ("Live and Let Die") is not a tag.
pub fn version_tags(s: &str) -> Vec<VersionTag> {
    let mut found = Vec::new();
    for seg in version_segments(s) {
        for tag in segment_tags(&seg) {
            if !found.contains(&tag) {
                found.push(tag);
            }
        }
    }
    found.sort();
    found
}

/// Tags carried by one segment (a bracket body or a dash piece), checked as-is.
fn segment_tags(seg: &str) -> Vec<VersionTag> {
    let padded = format!(" {} ", normalize(seg));
    KEYWORDS
        .iter()
        .filter(|(_, words)| words.iter().any(|w| padded.contains(w)))
        .map(|(tag, _)| *tag)
        .collect()
}

/// Title with version-tagged brackets and dash suffixes removed, for similarity only.
/// "Hey Jude - Remastered 2015" -> "Hey Jude".
pub fn strip_version(s: &str) -> String {
    // Bracketed groups first.
    let mut kept = String::with_capacity(s.len());
    let mut depth_start: Option<(usize, char)> = None;
    for (i, ch) in s.char_indices() {
        match (depth_start, ch) {
            (None, '(' | '[') => depth_start = Some((i, ch)),
            (None, _) => kept.push(ch),
            (Some((start, open)), c) => {
                let close = if open == '(' { ')' } else { ']' };
                if c == close {
                    let inner = &s[start + open.len_utf8()..i];
                    if segment_tags(inner).is_empty() {
                        kept.push_str(&s[start..=i]);
                    }
                    depth_start = None;
                }
            }
        }
    }
    // Unclosed bracket: keep the tail as-is.
    if let Some((start, _)) = depth_start {
        kept.push_str(&s[start..]);
    }

    // Dash suffixes: drop any piece after the first that carries a version tag.
    let mut pieces = kept.split(" - ");
    let mut out = pieces.next().unwrap_or("").to_string();
    for piece in pieces {
        if segment_tags(piece).is_empty() {
            out.push_str(" - ");
            out.push_str(piece);
        }
    }
    out.trim().to_string()
}

/// Score of a candidate against the local track, 0..=1. See module docs.
pub fn match_score(local: &TrackQuery, candidate: &Candidate) -> f32 {
    let title = similarity(
        &normalize(&strip_version(&local.title)),
        &normalize(&strip_version(&candidate.title)),
    );
    let artist = similarity(&normalize(&local.artist), &normalize(&candidate.artist));
    let duration = duration_score(local.duration_ms, candidate.duration_ms);

    let mut score = W_TITLE * title + W_ARTIST * artist + W_DURATION * duration;
    if version_mismatch(&local.title, &candidate.title) {
        score -= VERSION_PENALTY;
    }
    score.clamp(0.0, 1.0)
}

/// ISRC rule: both ISRCs present and equal (case and hyphens ignored), and both
/// durations known with |Δ| ≤ 15 s.
pub fn isrc_match(local: &TrackQuery, candidate: &Candidate) -> bool {
    let (Some(a), Some(b)) = (&local.isrc, &candidate.isrc) else {
        return false;
    };
    if !same_isrc(a, b) {
        return false;
    }
    match (local.duration_ms, candidate.duration_ms) {
        (Some(x), Some(y)) => x.abs_diff(y) <= ISRC_MAX_DELTA_MS,
        _ => false,
    }
}

/// Map a score to a verdict using [`AUTO_THRESHOLD`] and [`DOUBTFUL_THRESHOLD`].
pub fn verdict_for_score(score: f32) -> Verdict {
    if score >= AUTO_THRESHOLD {
        Verdict::Auto
    } else if score >= DOUBTFUL_THRESHOLD {
        Verdict::Doubtful
    } else {
        Verdict::NoMatch
    }
}

/// Full decision: ISRC rule first, then the fuzzy score.
pub fn evaluate(local: &TrackQuery, candidate: &Candidate) -> MatchResult {
    if isrc_match(local, candidate) {
        return MatchResult {
            score: 1.0,
            verdict: Verdict::Auto,
            via_isrc: true,
        };
    }
    let score = match_score(local, candidate);
    MatchResult {
        score,
        verdict: verdict_for_score(score),
        via_isrc: false,
    }
}

// ---- helpers ----------------------------------------------------------------

/// Version tags that count for the mismatch penalty. Remaster is detected but
/// ignored: a remaster is the same recording for matching purposes.
fn penalised_tags(s: &str) -> Vec<VersionTag> {
    version_tags(s)
        .into_iter()
        .filter(|t| *t != VersionTag::Remaster)
        .collect()
}

fn version_mismatch(a: &str, b: &str) -> bool {
    penalised_tags(a) != penalised_tags(b)
}

fn similarity(a: &str, b: &str) -> f32 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    strsim::normalized_levenshtein(a, b) as f32
}

/// Full score within 2 s, linear to zero at 15 s. Unknown durations score 0, so a
/// perfect title and artist without a length stays below the auto threshold.
fn duration_score(a: Option<u64>, b: Option<u64>) -> f32 {
    match (a, b) {
        (Some(x), Some(y)) => {
            let d = x.abs_diff(y) as f32 / 1000.0;
            if d <= DUR_FULL_S {
                1.0
            } else if d >= DUR_ZERO_S {
                0.0
            } else {
                (DUR_ZERO_S - d) / (DUR_ZERO_S - DUR_FULL_S)
            }
        }
        _ => 0.0,
    }
}

fn same_isrc(a: &str, b: &str) -> bool {
    let clean = |s: &str| {
        s.chars()
            .filter(|c| *c != '-' && !c.is_whitespace())
            .map(|c| c.to_ascii_uppercase())
            .collect::<String>()
    };
    let (a, b) = (clean(a), clean(b));
    !a.is_empty() && a == b
}

/// Contents of bracketed groups and dash-suffix pieces (everything after the first " - ").
fn version_segments(s: &str) -> Vec<String> {
    let mut segs = Vec::new();

    let mut current: Option<(char, String)> = None;
    for ch in s.chars() {
        match &mut current {
            None if ch == '(' || ch == '[' => current = Some((ch, String::new())),
            None => {}
            Some((open, buf)) => {
                let close = if *open == '(' { ')' } else { ']' };
                if ch == close {
                    segs.push(std::mem::take(buf));
                    current = None;
                } else {
                    buf.push(ch);
                }
            }
        }
    }

    let mut pieces = s.split(" - ");
    let _title = pieces.next();
    segs.extend(pieces.map(str::to_owned));
    segs
}

/// Cut at the first "feat."/"ft."/"featuring" that starts a word, then drop trailing
/// separators left behind ("song (" -> "song").
fn strip_featuring(lower: &str) -> &str {
    const MARKERS: &[&str] = &["featuring ", "feat.", "feat ", "ft.", "ft "];
    let bytes = lower.as_bytes();
    let mut cut: Option<usize> = None;
    for m in MARKERS {
        let mut from = 0;
        while let Some(pos) = lower[from..].find(m) {
            let at = from + pos;
            let word_start = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
            if word_start {
                cut = Some(cut.map_or(at, |c| c.min(at)));
                break;
            }
            from = at + m.len();
        }
    }
    match cut {
        Some(at) => lower[..at].trim_end_matches([' ', '(', '[', '-']),
        None => lower,
    }
}

fn fold_diacritic(c: char) -> char {
    match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => 'a',
        'ç' => 'c',
        'è' | 'é' | 'ê' | 'ë' => 'e',
        'ì' | 'í' | 'î' | 'ï' => 'i',
        'ñ' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' => 'o',
        'ù' | 'ú' | 'û' | 'ü' => 'u',
        'ý' | 'ÿ' => 'y',
        other => other,
    }
}
