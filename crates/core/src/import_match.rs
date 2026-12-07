//! Matching of imported playlist lines against the local library.
//!
//! Pure logic: no database, no threads, no UI. The caller loads the pool and path index from
//! storage, builds a [`LocalIndex`] once, and runs [`match_all`] per import.
//!
//! Order per line: local path, then ISRC, then fuzzy title/artist/duration scoring via
//! `metadata::matching::evaluate`. Fuzzy candidates come from an inverted token index, so a
//! line never compares against the whole pool.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use core_model::{CandidateId, ImportedTrackLine, MatchMethod, MatchStatus, RecordingId};
use metadata::matching::{Candidate, DOUBTFUL_THRESHOLD, TrackQuery, evaluate, normalize};
use storage::{MatchPoolEntry, TrackMapping, match_status};

/// ISRC acceptance: both durations known and |Δ| above this rejects the ISRC match.
const ISRC_MAX_DELTA_MS: u64 = 15_000;
/// Tokens present in more entries than this are skipped unless nothing else is available.
const COMMON_TOKEN_LIMIT: usize = 5_000;
/// Number of rarest query tokens used when every token is common.
const QUERY_TOKENS: usize = 3;
/// Fuzzy candidates evaluated per line: the entries sharing the most (rarity-weighted) query tokens.
/// `evaluate` is the expensive part; ranking first keeps a line at a few hundred evaluations even
/// when its words ("song", "love", the artist's name) occur thousands of times.
const MAX_CANDIDATES: usize = 300;
/// Progress is reported every this many lines.
const PROGRESS_EVERY: u32 = 25;

/// Result of matching one import line.
#[derive(Clone, Debug, PartialEq)]
pub struct LineMatch {
    /// `None` when nothing was found.
    pub method: MatchMethod,
    /// 1.0 for path and ISRC; the fuzzy score otherwise; best score seen for `None` (may be 0).
    pub confidence: f32,
    /// `None` when `method == None`.
    pub recording_id: Option<RecordingId>,
    /// Local candidate, when known.
    pub candidate_id: Option<CandidateId>,
    /// True only when reused from a verified `track_mappings` row.
    pub verified_by_user: bool,
    /// True when it came from an existing `track_mappings` row.
    pub reused: bool,
}

impl LineMatch {
    fn not_found(confidence: f32) -> Self {
        Self {
            method: MatchMethod::None,
            confidence,
            recording_id: None,
            candidate_id: None,
            verified_by_user: false,
            reused: false,
        }
    }
}

/// Prepared lookup structures over the local library.
pub struct LocalIndex {
    pool: Vec<MatchPoolEntry>,
    /// Normalized path -> (recording, candidate).
    by_path: HashMap<String, (RecordingId, CandidateId)>,
    /// Normalized ISRC -> pool indices.
    by_isrc: HashMap<String, Vec<u32>>,
    /// Token -> pool indices (ascending), from title + artist.
    postings: HashMap<String, Vec<u32>>,
    /// Recording -> first local candidate, used for reused mappings.
    candidate_of: HashMap<RecordingId, CandidateId>,
}

impl LocalIndex {
    pub fn new(pool: Vec<MatchPoolEntry>, paths: Vec<(String, RecordingId, CandidateId)>) -> Self {
        let mut by_path = HashMap::with_capacity(paths.len());
        for (path, rec, cand) in paths {
            by_path.entry(path_key(&path)).or_insert((rec, cand));
        }

        let mut by_isrc: HashMap<String, Vec<u32>> = HashMap::new();
        let mut postings: HashMap<String, Vec<u32>> = HashMap::new();
        let mut candidate_of = HashMap::with_capacity(pool.len());
        for (idx, e) in pool.iter().enumerate() {
            let idx = idx as u32;
            candidate_of.entry(e.recording_id).or_insert(e.candidate_id);
            if let Some(key) = e.isrc.as_deref().map(isrc_key).filter(|k| !k.is_empty()) {
                by_isrc.entry(key).or_default().push(idx);
            }
            for tok in tokens_of(&format!("{} {}", e.title, e.artist)) {
                postings.entry(tok).or_default().push(idx);
            }
        }

        Self { pool, by_path, by_isrc, postings, candidate_of }
    }

    /// Path, then ISRC, then fuzzy.
    pub fn match_line(&self, line: &ImportedTrackLine) -> LineMatch {
        if let Some(path) = line.path.as_deref()
            && let Some(&(rec, cand)) = self.by_path.get(&path_key(path)) {
                return LineMatch {
                    method: MatchMethod::LocalPath,
                    confidence: 1.0,
                    recording_id: Some(rec),
                    candidate_id: Some(cand),
                    verified_by_user: false,
                    reused: false,
                };
            }
        if let Some(m) = self.isrc_hit(line) {
            return m;
        }
        self.fuzzy(line)
    }

    /// Entry with the same ISRC whose duration is closest, if the duration rule allows it.
    fn isrc_hit(&self, line: &ImportedTrackLine) -> Option<LineMatch> {
        let key = isrc_key(line.isrc.as_deref()?);
        if key.is_empty() {
            return None;
        }
        let idxs = self.by_isrc.get(&key)?;
        let e = idxs
            .iter()
            .map(|&i| &self.pool[i as usize])
            .filter_map(|e| {
                let delta = delta_ms(line.duration_ms, e.duration_ms);
                match delta {
                    Some(d) if d > ISRC_MAX_DELTA_MS => None,
                    _ => Some((delta.unwrap_or(u64::MAX), e.recording_id.0, e)),
                }
            })
            .min_by_key(|(d, id, _)| (*d, *id))
            .map(|(_, _, e)| e)?;
        Some(LineMatch {
            method: MatchMethod::Isrc,
            confidence: 1.0,
            recording_id: Some(e.recording_id),
            candidate_id: Some(e.candidate_id),
            verified_by_user: false,
            reused: false,
        })
    }

    /// Fuzzy scoring over the candidates from the token index.
    fn fuzzy(&self, line: &ImportedTrackLine) -> LineMatch {
        if line.title.trim().is_empty() {
            return LineMatch::not_found(0.0);
        }
        let artists = artist_variants(&line.artist);
        let mut query = TrackQuery {
            title: line.title.clone(),
            artist: artists[0].clone(),
            duration_ms: line.duration_ms.map(u64::from),
            isrc: line.isrc.clone(),
        };

        // (score, |Δ duration|, recording id, pool index)
        let mut best: Option<(f32, u64, i64, usize)> = None;
        for idx in self.candidates(&format!("{} {}", line.title, line.artist)) {
            let e = &self.pool[idx];
            let cand = Candidate {
                title: e.title.clone(),
                artist: e.artist.clone(),
                duration_ms: e.duration_ms.map(u64::from),
                isrc: e.isrc.clone(),
            };
            let mut score = 0.0_f32;
            for artist in &artists {
                query.artist.clone_from(artist);
                score = score.max(evaluate(&query, &cand).score);
            }
            let delta = delta_ms(line.duration_ms, e.duration_ms).unwrap_or(u64::MAX);
            let better = match best {
                None => true,
                Some((bs, bd, bid, _)) => score > bs || (score == bs && (delta, e.recording_id.0) < (bd, bid)),
            };
            if better {
                best = Some((score, delta, e.recording_id.0, idx));
            }
        }

        match best {
            Some((score, _, _, idx)) if score >= DOUBTFUL_THRESHOLD => {
                let e = &self.pool[idx];
                LineMatch {
                    method: MatchMethod::FuzzyLocal,
                    confidence: score,
                    recording_id: Some(e.recording_id),
                    candidate_id: Some(e.candidate_id),
                    verified_by_user: false,
                    reused: false,
                }
            }
            Some((score, ..)) => LineMatch::not_found(score),
            None => LineMatch::not_found(0.0),
        }
    }

    /// Pool indices sharing one of the rarest query tokens, capped at [`MAX_CANDIDATES`].
    fn candidates(&self, text: &str) -> Vec<usize> {
        let mut lists: Vec<&Vec<u32>> = tokens_of(text)
            .iter()
            .filter_map(|t| self.postings.get(t))
            .collect();
        lists.sort_by_key(|l| l.len());
        let rare: Vec<&Vec<u32>> = lists
            .iter()
            .copied()
            .filter(|l| l.len() <= COMMON_TOKEN_LIMIT)
            .collect();
        let chosen: Vec<&Vec<u32>> = if rare.is_empty() {
            lists.into_iter().take(QUERY_TOKENS).collect()
        } else {
            rare
        };

        // Weight of a shared token falls with its frequency (rare tokens identify the track).
        let mut weights: HashMap<u32, f32> = HashMap::new();
        for list in chosen {
            let w = 1.0 / (2.0 + list.len() as f32).ln();
            for &i in list {
                *weights.entry(i).or_default() += w;
            }
        }
        let mut ranked: Vec<(u32, f32)> = weights.into_iter().collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        ranked.truncate(MAX_CANDIDATES);
        ranked.into_iter().map(|(i, _)| i as usize).collect()
    }

    /// A reused `track_mappings` row as a match result.
    fn reuse(&self, prev: &TrackMapping) -> LineMatch {
        let found = prev.method != MatchMethod::None;
        LineMatch {
            method: prev.method,
            confidence: prev.confidence,
            recording_id: found.then_some(prev.recording_id),
            candidate_id: if found { self.candidate_of.get(&prev.recording_id).copied() } else { None },
            verified_by_user: prev.verified_by_user,
            reused: true,
        }
    }
}

/// Counters over the whole import.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub processed: u32,
    pub total: u32,
    pub found: u32,
    pub doubtful: u32,
    pub not_found: u32,
}

/// Matches all lines. `existing[keys[i]]` is reused instead of recomputing, except an unverified
/// mapping with method `None` (the library may have grown since). Verified mappings are always
/// reused as-is. Returns `None` if `cancel` became true.
pub fn match_all(
    index: &LocalIndex,
    lines: &[ImportedTrackLine],
    keys: &[String],
    existing: &HashMap<String, TrackMapping>,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Progress),
) -> Option<Vec<LineMatch>> {
    let total = lines.len() as u32;
    let mut prog = Progress { total, ..Progress::default() };
    let mut out = Vec::with_capacity(lines.len());

    for (i, line) in lines.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let m = match keys.get(i).and_then(|k| existing.get(k)) {
            Some(prev) if prev.verified_by_user || prev.method != MatchMethod::None => index.reuse(prev),
            _ => index.match_line(line),
        };

        let status = match_status(m.method, m.confidence, m.verified_by_user);
        if status.is_found() {
            prog.found += 1;
        } else if status == MatchStatus::Doubtful {
            prog.doubtful += 1;
        } else {
            prog.not_found += 1;
        }
        out.push(m);

        prog.processed += 1;
        if prog.processed.is_multiple_of(PROGRESS_EVERY) && prog.processed < total {
            progress(&prog);
        }
    }
    progress(&prog);
    Some(out)
}

// ---- helpers ----------------------------------------------------------------

/// Lowercase path with `\` turned into `/`.
fn path_key(path: &str) -> String {
    path.replace('\\', "/").to_lowercase()
}

/// Uppercase ISRC without hyphens and whitespace.
fn isrc_key(isrc: &str) -> String {
    isrc.chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .flat_map(char::to_uppercase)
        .collect()
}

/// Absolute duration difference, when both are known.
fn delta_ms(a: Option<u32>, b: Option<u32>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(u64::from(x.abs_diff(y))),
        _ => None,
    }
}

/// Distinct tokens (at least two characters) of the normalized text.
fn tokens_of(text: &str) -> Vec<String> {
    let mut out: Vec<String> = normalize(text)
        .split(' ')
        .filter(|t| t.chars().count() >= 2)
        .map(str::to_owned)
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// The full artist string, then the first artist when it differs ("A, B", " & ", " feat. ").
fn artist_variants(artist: &str) -> Vec<String> {
    let mut out = vec![artist.to_owned()];
    let normalized = artist.replace(" feat. ", ", ").replace(" & ", ", ");
    if let Some(first) = normalized.split(", ").map(str::trim).find(|s| !s.is_empty())
        && first != artist.trim() {
            out.push(first.to_owned());
        }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(rec: i64, title: &str, artist: &str, duration_ms: Option<u32>, isrc: Option<&str>) -> MatchPoolEntry {
        MatchPoolEntry {
            recording_id: RecordingId(rec),
            candidate_id: CandidateId(rec + 1000),
            title: title.to_owned(),
            artist: artist.to_owned(),
            album: String::new(),
            duration_ms,
            isrc: isrc.map(str::to_owned),
        }
    }

    fn line(title: &str, artist: &str, duration_ms: Option<u32>, isrc: Option<&str>, path: Option<&str>) -> ImportedTrackLine {
        ImportedTrackLine {
            line_no: 1,
            title: title.to_owned(),
            artist: artist.to_owned(),
            album: String::new(),
            duration_ms,
            isrc: isrc.map(str::to_owned),
            path: path.map(str::to_owned),
            url: None,
        }
    }

    fn status(m: &LineMatch) -> MatchStatus {
        match_status(m.method, m.confidence, m.verified_by_user)
    }

    #[test]
    fn path_hit_ignores_case_and_slashes() {
        let index = LocalIndex::new(
            vec![],
            vec![(r"C:\Music\Foo.mp3".to_owned(), RecordingId(7), CandidateId(8))],
        );
        let m = index.match_line(&line("x", "y", None, None, Some("c:/music/FOO.mp3")));
        assert_eq!(m.method, MatchMethod::LocalPath);
        assert_eq!(m.confidence, 1.0);
        assert_eq!(m.recording_id, Some(RecordingId(7)));
        assert_eq!(m.candidate_id, Some(CandidateId(8)));
        assert!(!m.reused);
    }

    #[test]
    fn isrc_hit_ignores_hyphens_and_case() {
        let index = LocalIndex::new(vec![entry(1, "Song", "Band", Some(200_000), Some("US-RC1-76-07839"))], vec![]);
        let m = index.match_line(&line("Song", "Band", Some(205_000), Some("usrc1760783 9"), None));
        assert_eq!(m.method, MatchMethod::Isrc);
        assert_eq!(m.recording_id, Some(RecordingId(1)));
        assert_eq!(status(&m), MatchStatus::Auto);
    }

    #[test]
    fn isrc_rejected_when_duration_differs_by_more_than_15s() {
        let index = LocalIndex::new(vec![entry(1, "Song", "Band", Some(200_000), Some("USRC17607839"))], vec![]);
        let m = index.match_line(&line("Song", "Band", Some(230_000), Some("USRC17607839"), None));
        assert_eq!(m.method, MatchMethod::FuzzyLocal);
        assert_eq!(status(&m), MatchStatus::Doubtful);
    }

    #[test]
    fn exact_title_and_artist_is_auto_fuzzy() {
        let index = LocalIndex::new(vec![entry(1, "Hey Jude", "The Beatles", Some(431_000), None)], vec![]);
        let m = index.match_line(&line("Hey Jude", "The Beatles", Some(431_000), None, None));
        assert_eq!(m.method, MatchMethod::FuzzyLocal);
        assert_eq!(m.recording_id, Some(RecordingId(1)));
        assert_eq!(status(&m), MatchStatus::Auto);
    }

    #[test]
    fn live_version_is_not_auto_matched_to_studio() {
        let index = LocalIndex::new(vec![entry(1, "Song", "Band", Some(200_000), None)], vec![]);
        let m = index.match_line(&line("Song (Live)", "Band", Some(200_000), None, None));
        assert_ne!(status(&m), MatchStatus::Auto);
    }

    #[test]
    fn slightly_different_title_is_doubtful() {
        let index = LocalIndex::new(vec![entry(1, "Bohemian Rhapsody", "Queen", Some(354_000), None)], vec![]);
        let m = index.match_line(&line("Bohemian Rapsody", "Queen", None, None, None));
        assert_eq!(m.method, MatchMethod::FuzzyLocal);
        assert!((DOUBTFUL_THRESHOLD..0.85).contains(&m.confidence), "confidence {}", m.confidence);
        assert_eq!(status(&m), MatchStatus::Doubtful);
    }

    #[test]
    fn unknown_track_is_none() {
        let index = LocalIndex::new(vec![entry(1, "Hey Jude", "The Beatles", Some(431_000), None)], vec![]);
        let m = index.match_line(&line("Zzzqq Plmnr", "Nobody", Some(100_000), None, None));
        assert_eq!(m.method, MatchMethod::None);
        assert_eq!(m.recording_id, None);
        assert_eq!(m.candidate_id, None);
        assert_eq!(status(&m), MatchStatus::NotFound);
    }

    #[test]
    fn cyrillic_title_matches() {
        let index = LocalIndex::new(vec![entry(1, "Группа крови", "Кино", Some(300_000), None)], vec![]);
        let m = index.match_line(&line("Группа крови", "Кино", Some(300_000), None, None));
        assert_eq!(m.method, MatchMethod::FuzzyLocal);
        assert_eq!(m.recording_id, Some(RecordingId(1)));
        assert_eq!(status(&m), MatchStatus::Auto);
    }

    #[test]
    fn multi_artist_line_matches_first_artist() {
        let index = LocalIndex::new(vec![entry(1, "Song", "Alpha", Some(200_000), None)], vec![]);
        let m = index.match_line(&line("Song", "Alpha, Beta", Some(200_000), None, None));
        assert_eq!(m.method, MatchMethod::FuzzyLocal);
        assert_eq!(m.recording_id, Some(RecordingId(1)));
        assert_eq!(status(&m), MatchStatus::Auto);
    }

    #[test]
    fn verified_mapping_is_reused_untouched() {
        let index = LocalIndex::new(vec![entry(1, "Song", "Alpha", Some(200_000), None)], vec![]);
        let lines = [line("Song", "Alpha", Some(200_000), None, None)];
        let keys = ["k1".to_owned()];
        let existing = HashMap::from([(
            "k1".to_owned(),
            TrackMapping {
                source_key: "k1".to_owned(),
                recording_id: RecordingId(999),
                confidence: 0.7,
                method: MatchMethod::FuzzyLocal,
                verified_by_user: true,
            },
        )]);
        let cancel = AtomicBool::new(false);
        let out = match_all(&index, &lines, &keys, &existing, &cancel, &mut |_| {}).unwrap();
        assert!(out[0].reused);
        assert!(out[0].verified_by_user);
        assert_eq!(out[0].recording_id, Some(RecordingId(999)));
        assert_eq!(out[0].confidence, 0.7);
        assert_eq!(out[0].method, MatchMethod::FuzzyLocal);
    }

    #[test]
    fn unverified_none_mapping_is_recomputed() {
        let index = LocalIndex::new(vec![entry(1, "Song", "Alpha", Some(200_000), None)], vec![]);
        let lines = [line("Song", "Alpha", Some(200_000), None, None)];
        let keys = ["k2".to_owned()];
        let existing = HashMap::from([(
            "k2".to_owned(),
            TrackMapping {
                source_key: "k2".to_owned(),
                recording_id: RecordingId(0),
                confidence: 0.0,
                method: MatchMethod::None,
                verified_by_user: false,
            },
        )]);
        let cancel = AtomicBool::new(false);
        let out = match_all(&index, &lines, &keys, &existing, &cancel, &mut |_| {}).unwrap();
        assert!(!out[0].reused);
        assert_eq!(out[0].method, MatchMethod::FuzzyLocal);
        assert_eq!(out[0].recording_id, Some(RecordingId(1)));
    }

    #[test]
    fn cancel_returns_none() {
        let index = LocalIndex::new(vec![entry(1, "Song", "Alpha", None, None)], vec![]);
        let lines = [line("Song", "Alpha", None, None, None)];
        let keys = ["k".to_owned()];
        let cancel = AtomicBool::new(true);
        assert!(match_all(&index, &lines, &keys, &HashMap::new(), &cancel, &mut |_| {}).is_none());
    }

    #[test]
    fn progress_is_reported_every_25_lines_and_at_end() {
        let index = LocalIndex::new(vec![], vec![]);
        let lines: Vec<ImportedTrackLine> = (0..30).map(|i| line(&format!("Nothing {i}"), "", None, None, None)).collect();
        let keys: Vec<String> = (0..30).map(|i| format!("k{i}")).collect();
        let cancel = AtomicBool::new(false);
        let mut seen = Vec::new();
        let out = match_all(&index, &lines, &keys, &HashMap::new(), &cancel, &mut |p| seen.push(*p)).unwrap();
        assert_eq!(out.len(), 30);
        let processed: Vec<u32> = seen.iter().map(|p| p.processed).collect();
        assert_eq!(processed, vec![25, 30]);
        assert_eq!(seen.last().unwrap().not_found, 30);
    }

    #[test]
    fn performance_50k_pool_500_lines() {
        let n: u32 = 50_000;
        let pool: Vec<MatchPoolEntry> = (0..n)
            .map(|i| MatchPoolEntry {
                recording_id: RecordingId(i64::from(i) + 1),
                candidate_id: CandidateId(i64::from(i) + 1),
                title: format!("Track {i:05} word{}", i % 500),
                artist: format!("Artist {}", i % 2000),
                album: String::new(),
                duration_ms: Some(180_000 + (i % 60) * 1000),
                isrc: None,
            })
            .collect();
        let index = LocalIndex::new(pool, vec![]);

        let mut lines = Vec::new();
        let mut present = 0;
        for j in 0..500u32 {
            if j % 2 == 0 {
                let i = (j / 2) * 100;
                lines.push(line(
                    &format!("Track {i:05} word{}", i % 500),
                    &format!("Artist {}", i % 2000),
                    Some(180_000 + (i % 60) * 1000),
                    None,
                    None,
                ));
                present += 1;
            } else {
                lines.push(line(&format!("Unknown x{j} word{}", j % 500), "Nobody Else", Some(180_000), None, None));
            }
        }
        let keys: Vec<String> = (0..lines.len()).map(|i| format!("k{i}")).collect();
        let cancel = AtomicBool::new(false);

        let started = std::time::Instant::now();
        let out = match_all(&index, &lines, &keys, &HashMap::new(), &cancel, &mut |_| {}).unwrap();
        let elapsed = started.elapsed();
        println!("import_match performance: 50 000 entries x 500 lines in {elapsed:?}");

        assert!(elapsed.as_secs_f32() < 20.0, "too slow: {elapsed:?}");
        let found = out.iter().filter(|m| status(m) == MatchStatus::Auto).count();
        assert_eq!(found, present);
    }
}
