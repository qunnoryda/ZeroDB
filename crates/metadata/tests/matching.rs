//! Matching helpers. Pure, no network.

use metadata::matching::{
    AUTO_THRESHOLD, Candidate, DOUBTFUL_THRESHOLD, TrackQuery, Verdict, VersionTag, evaluate,
    isrc_match, match_score, normalize, strip_version, verdict_for_score, version_tag,
    version_tags,
};

fn q(title: &str, artist: &str, dur: Option<u64>, isrc: Option<&str>) -> TrackQuery {
    TrackQuery {
        title: title.into(),
        artist: artist.into(),
        duration_ms: dur,
        isrc: isrc.map(Into::into),
    }
}

fn c(title: &str, artist: &str, dur: Option<u64>, isrc: Option<&str>) -> Candidate {
    Candidate {
        title: title.into(),
        artist: artist.into(),
        duration_ms: dur,
        isrc: isrc.map(Into::into),
    }
}

fn approx(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-4
}

#[test]
fn thresholds_are_the_planned_values() {
    assert!(approx(AUTO_THRESHOLD, 0.85));
    assert!(approx(DOUBTFUL_THRESHOLD, 0.65));
}

#[test]
fn normalize_cases() {
    assert_eq!(normalize("Daft Punk feat. Pharrell Williams"), "daft punk");
    assert_eq!(normalize("Song (ft. Someone)"), "song");
    assert_eq!(normalize("Song - feat. X"), "song");
    assert_eq!(normalize("Café Déjà-Vu"), "cafe deja vu");
    assert_eq!(normalize("Don't Stop Me Now"), "dont stop me now");
    assert_eq!(normalize("AC/DC"), "ac dc");
    assert_eq!(normalize("  Lots   of   space  "), "lots of space");
    // "ft" inside a word must not cut the string.
    assert_eq!(normalize("Left Behind"), "left behind");
    assert_eq!(normalize("Ballet"), "ballet");
}

#[test]
fn version_tags_in_brackets_and_suffixes() {
    assert_eq!(
        version_tag("Song (Live at Wembley)"),
        Some(VersionTag::Live)
    );
    assert_eq!(
        version_tag("Song - Remastered 2011"),
        Some(VersionTag::Remaster)
    );
    assert_eq!(
        version_tag("Song [Radio Edit]"),
        Some(VersionTag::RadioEdit)
    );
    assert_eq!(
        version_tag("Track (Instrumental)"),
        Some(VersionTag::Instrumental)
    );
    assert_eq!(version_tag("Track (Club Remix)"), Some(VersionTag::Remix));
    assert_eq!(
        version_tag("Song (Acoustic Version)"),
        Some(VersionTag::Acoustic)
    );
    assert_eq!(
        version_tag("Song - Extended Mix"),
        Some(VersionTag::Extended)
    );
    assert_eq!(version_tag("Hey Jude"), None);
}

#[test]
fn plain_word_in_title_is_not_a_tag() {
    assert_eq!(version_tag("Live and Let Die"), None);
    assert_eq!(version_tag("Remix Of The Day"), None);
    assert!(version_tags("Acoustic Dreams").is_empty());
}

#[test]
fn version_tags_are_sorted_and_unique() {
    assert_eq!(
        version_tags("Song (Acoustic Version) - Live"),
        vec![VersionTag::Live, VersionTag::Acoustic]
    );
    assert_eq!(version_tags("Song (Live) [Live]"), vec![VersionTag::Live]);
}

#[test]
fn strip_version_for_similarity() {
    assert_eq!(strip_version("Hey Jude - Remastered 2015"), "Hey Jude");
    assert_eq!(strip_version("Hey Jude (Remastered)"), "Hey Jude");
    assert_eq!(strip_version("Song (feat. X)"), "Song (feat. X)");
    assert_eq!(strip_version("Song - Part - Live"), "Song - Part");
}

#[test]
fn exact_match_scores_one() {
    let local = q("Hey Jude", "The Beatles", Some(431_000), None);
    let cand = c("Hey Jude", "The Beatles", Some(431_000), None);
    assert!(approx(match_score(&local, &cand), 1.0));
    assert_eq!(evaluate(&local, &cand).verdict, Verdict::Auto);
}

#[test]
fn duration_curve() {
    let local = q("Hey Jude", "The Beatles", Some(431_000), None);
    // Title and artist exact: base 0.80, duration adds up to 0.20.
    let at = |delta_ms: u64| {
        let cand = c("Hey Jude", "The Beatles", Some(431_000 + delta_ms), None);
        match_score(&local, &cand)
    };
    assert!(approx(at(0), 1.0));
    assert!(approx(at(2_000), 1.0), "2 s is still full");
    assert!(approx(at(8_500), 0.90), "8.5 s is halfway");
    assert!(approx(at(15_000), 0.80), "15 s is zero");
    assert!(approx(at(40_000), 0.80), "beyond 15 s stays zero");
}

#[test]
fn unknown_duration_scores_zero_for_that_part() {
    let local = q("Hey Jude", "The Beatles", None, None);
    let cand = c("Hey Jude", "The Beatles", Some(431_000), None);
    assert!(approx(match_score(&local, &cand), 0.80));
    assert_eq!(verdict_for_score(0.80), Verdict::Doubtful);
}

#[test]
fn live_version_mismatch_is_penalised() {
    let local = q(
        "Harder, Better, Faster, Stronger",
        "Daft Punk",
        Some(224_000),
        None,
    );
    // Same title apart from the live tag, duration far off: 0.45 + 0.35 + 0 - 0.45 penalty.
    let cand = c(
        "Harder Better Faster Stronger (Live)",
        "Daft Punk",
        Some(259_000),
        None,
    );
    let s = match_score(&local, &cand);
    assert!(approx(s, 0.35), "got {s}");
    assert_eq!(verdict_for_score(s), Verdict::NoMatch);
}

#[test]
fn remaster_is_not_a_version_mismatch() {
    let local = q("Hey Jude", "The Beatles", Some(431_000), None);
    let cand = c(
        "Hey Jude - Remastered 2015",
        "The Beatles",
        Some(431_000),
        None,
    );
    assert!(approx(match_score(&local, &cand), 1.0));
}

#[test]
fn artist_feat_is_ignored() {
    let local = q(
        "One More Time",
        "Daft Punk feat. Romanthony",
        Some(320_000),
        None,
    );
    let cand = c("One More Time", "Daft Punk", Some(320_000), None);
    assert!(approx(match_score(&local, &cand), 1.0));
}

#[test]
fn small_typo_still_doubtful_or_auto() {
    let local = q(
        "Harder Better Faster Stronger",
        "Daft Punk",
        Some(224_000),
        None,
    );
    let cand = c(
        "Harder Better Faster Strongr",
        "Daft Punk",
        Some(224_000),
        None,
    );
    let s = match_score(&local, &cand);
    assert!(s >= AUTO_THRESHOLD, "got {s}");
}

#[test]
fn different_song_is_no_match() {
    let local = q("Hey Jude", "The Beatles", Some(431_000), None);
    let cand = c("Let It Be", "The Beatles", Some(243_000), None);
    assert_eq!(evaluate(&local, &cand).verdict, Verdict::NoMatch);
}

#[test]
fn score_is_clamped() {
    let local = q("", "", None, None);
    let cand = c("x", "y", None, None);
    let s = match_score(&local, &cand);
    assert!((0.0..=1.0).contains(&s));
}

#[test]
fn verdict_thresholds() {
    assert_eq!(verdict_for_score(0.85), Verdict::Auto);
    assert_eq!(verdict_for_score(0.849), Verdict::Doubtful);
    assert_eq!(verdict_for_score(0.65), Verdict::Doubtful);
    assert_eq!(verdict_for_score(0.649), Verdict::NoMatch);
}

#[test]
fn isrc_rule_with_duration_window() {
    let local = q("Anything", "Artist", Some(224_000), Some("GB-DUW-00-00059"));
    // Hyphens and case are ignored; Δ = 15 s is inclusive.
    let at_limit = c("Other Title", "Other", Some(239_000), Some("gbduw0000059"));
    assert!(isrc_match(&local, &at_limit));
    let r = evaluate(&local, &at_limit);
    assert_eq!(r.verdict, Verdict::Auto);
    assert!(r.via_isrc);

    let too_far = c("Other Title", "Other", Some(240_000), Some("GBDUW0000059"));
    assert!(!isrc_match(&local, &too_far));
    assert!(!evaluate(&local, &too_far).via_isrc);
}

#[test]
fn isrc_rule_needs_both_durations_and_equal_codes() {
    let local = q("Anything", "Artist", None, Some("GBDUW0000059"));
    let cand = c("Anything", "Artist", Some(224_000), Some("GBDUW0000059"));
    assert!(!isrc_match(&local, &cand));

    let local2 = q("Anything", "Artist", Some(224_000), Some("GBDUW0000059"));
    let cand2 = c("Anything", "Artist", Some(224_000), Some("USAAA0000001"));
    assert!(!isrc_match(&local2, &cand2));
}

#[test]
fn candidates_from_services() {
    use metadata::deezer::DzTrack;
    use metadata::itunes::ItTrack;

    let dz = DzTrack {
        id: 1,
        title: "T".into(),
        artist: "A".into(),
        album_title: None,
        duration_s: 200,
        isrc: Some("ABC".into()),
        cover_small: None,
        cover_medium: None,
        cover_big: None,
        cover_xl: None,
    };
    let cand: Candidate = (&dz).into();
    assert_eq!(cand.duration_ms, Some(200_000));
    assert_eq!(cand.isrc.as_deref(), Some("ABC"));

    let it = ItTrack {
        track_name: "T".into(),
        artist_name: "A".into(),
        collection_name: None,
        track_time_millis: Some(201_500),
        artwork_url_100: None,
    };
    let cand: Candidate = (&it).into();
    assert_eq!(cand.duration_ms, Some(201_500));
    assert_eq!(cand.isrc, None);
}
