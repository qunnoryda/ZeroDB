//! Parsing of recorded API responses. No network.

use metadata::MetaError;
use metadata::coverart::CoverArtArchive;
use metadata::deezer::{self, Deezer};
use metadata::http::{Http, USER_AGENT};
use metadata::itunes::{self, upscale_artwork};
use metadata::lrclib::{self, parse_lrc};
use metadata::musicbrainz::{self, MusicBrainz};

const MB_SEARCH: &str = include_str!("fixtures/mb_recording_search.json");
const DZ_TRACK: &str = include_str!("fixtures/deezer_track_isrc.json");
const DZ_NODATA: &str = include_str!("fixtures/deezer_error_nodata.json");
const DZ_QUOTA: &str = include_str!("fixtures/deezer_error_quota.json");
const DZ_SEARCH: &str = include_str!("fixtures/deezer_search.json");
const IT_SEARCH: &str = include_str!("fixtures/itunes_search.json");
const LRC_GET: &str = include_str!("fixtures/lrclib_get.json");
const LRC_GET_INSTR: &str = include_str!("fixtures/lrclib_get_instrumental.json");
const LRC_SEARCH: &str = include_str!("fixtures/lrclib_search.json");
const LRC_SAMPLE: &str = include_str!("fixtures/lrc_sample.lrc");

#[test]
fn musicbrainz_search_fixture() {
    let recs = musicbrainz::parse_recording_search(MB_SEARCH).unwrap();
    assert_eq!(recs.len(), 2);

    let first = &recs[0];
    assert_eq!(first.id, "7a3f1c2e-5b8d-4e9a-9c1f-2d6e8b4a0f11");
    assert_eq!(first.title, "Harder, Better, Faster, Stronger");
    assert_eq!(first.artist_credit, "Daft Punk");
    assert_eq!(first.length_ms, Some(224_000));
    assert_eq!(first.score, 100);
    assert_eq!(first.isrcs, vec!["GBDUW0000059".to_string()]);
    assert_eq!(first.releases.len(), 2);
    assert_eq!(first.releases[0].title, "Discovery");
    assert_eq!(first.releases[0].date.as_deref(), Some("2001-03-07"));
    assert_eq!(
        first.releases[0].release_group_id.as_deref(),
        Some("b84ee12a-09ef-421b-82de-0441a926375b")
    );

    let second = &recs[1];
    assert_eq!(second.artist_credit, "Daft Punk & Pharrell Williams");
    assert!(second.isrcs.is_empty());
    // Empty date and null country: date becomes None, no release group.
    assert_eq!(second.releases[1].date, None);
    assert_eq!(second.releases[1].release_group_id, None);
}

#[test]
fn musicbrainz_empty_result() {
    let recs = musicbrainz::parse_recording_search(r#"{"count":0,"recordings":[]}"#).unwrap();
    assert!(recs.is_empty());
}

#[test]
fn deezer_track_by_isrc_fixture() {
    let t = deezer::parse_track(DZ_TRACK)
        .unwrap()
        .expect("track present");
    assert_eq!(t.id, 3_135_556);
    assert_eq!(t.title, "Harder, Better, Faster, Stronger");
    assert_eq!(t.artist, "Daft Punk");
    assert_eq!(t.album_title.as_deref(), Some("Discovery"));
    assert_eq!(t.duration_s, 224);
    assert_eq!(t.isrc.as_deref(), Some("GBDUW0000059"));
    assert!(t.cover_small.unwrap().contains("56x56"));
    assert!(t.cover_medium.unwrap().contains("250x250"));
    assert!(t.cover_big.unwrap().contains("500x500"));
    assert!(t.cover_xl.unwrap().contains("1000x1000"));
}

#[test]
fn deezer_no_data_error_is_none() {
    assert!(deezer::parse_track(DZ_NODATA).unwrap().is_none());
    assert!(deezer::parse_search(DZ_NODATA).unwrap().is_empty());
}

#[test]
fn deezer_other_error_is_api_error() {
    match deezer::parse_track(DZ_QUOTA) {
        Err(MetaError::Api(msg)) => assert!(msg.contains("Quota"), "{msg}"),
        other => panic!("expected Api error, got {other:?}"),
    }
}

#[test]
fn deezer_search_fixture() {
    let tracks = deezer::parse_search(DZ_SEARCH).unwrap();
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[0].id, 3_135_556);
    // Search results carry no ISRC.
    assert!(tracks.iter().all(|t| t.isrc.is_none()));
    assert_eq!(tracks[1].title, "Harder Better Faster Stronger (Live)");
    assert_eq!(tracks[1].album_title.as_deref(), Some("Alive 2007"));
    assert_eq!(tracks[1].duration_s, 259);
}

#[test]
fn itunes_search_fixture_and_artwork_upscale() {
    let tracks = itunes::parse_search(IT_SEARCH).unwrap();
    assert_eq!(tracks.len(), 2);
    let first = &tracks[0];
    assert_eq!(first.track_name, "Harder, Better, Faster, Stronger");
    assert_eq!(first.artist_name, "Daft Punk");
    assert_eq!(first.collection_name.as_deref(), Some("Discovery"));
    assert_eq!(first.track_time_millis, Some(224_160));

    let art = first.artwork_600().expect("artwork");
    assert!(art.ends_with("600x600bb.jpg"), "{art}");
    assert!(!art.contains("100x100bb"));
    assert_eq!(
        upscale_artwork("https://x/a/100x100bb.jpg"),
        "https://x/a/600x600bb.jpg"
    );
    assert_eq!(
        upscale_artwork("https://x/a/plain.jpg"),
        "https://x/a/plain.jpg"
    );
}

#[test]
fn lrclib_record_fixtures() {
    let rec = lrclib::parse_record(LRC_GET).unwrap();
    assert_eq!(rec.track_name, "Harder, Better, Faster, Stronger");
    assert!(!rec.instrumental);
    assert!(rec.plain_lyrics.unwrap().starts_with("Work it harder"));
    assert!(rec.synced_lyrics.unwrap().contains("[00:12.34]"));

    let instr = lrclib::parse_record(LRC_GET_INSTR).unwrap();
    assert!(instr.instrumental);
    assert!(instr.plain_lyrics.is_none() && instr.synced_lyrics.is_none());

    let list = lrclib::parse_search(LRC_SEARCH).unwrap();
    assert_eq!(list.len(), 3);
    assert!(list[1].synced_lyrics.is_some());
}

#[test]
fn lrc_synced_text_from_record() {
    let rec = lrclib::parse_record(LRC_GET).unwrap();
    let lines = parse_lrc(rec.synced_lyrics.as_deref().unwrap());
    let times: Vec<u64> = lines.iter().map(|(ms, _)| *ms).collect();
    assert_eq!(times, vec![0, 12_340, 16_800, 65_500]);
    assert_eq!(lines[0].1, "");
    assert_eq!(lines[1].1, "Work it harder, make it better");
}

#[test]
fn lrc_sample_file() {
    let lines = parse_lrc(LRC_SAMPLE);
    let got: Vec<(u64, &str)> = lines.iter().map(|(ms, s)| (*ms, s.as_str())).collect();
    assert_eq!(
        got,
        vec![
            (0, ""),
            (12_340, "Work it harder, make it better"),
            // [00:16.8] is centiseconds-free: ".8" = 800 ms. Same time as the later duplicate;
            // stable sort keeps file order.
            (16_800, "Do it faster, makes us stronger"),
            (16_800, "Duplicate time, later in file"),
            (65_500, "Harder, better, faster, stronger"),
            (130_500, "Harder, better, faster, stronger"),
            (601_123, "Ten minutes in"),
        ]
    );
}

#[test]
fn lrc_fraction_widths() {
    let lines = parse_lrc("[00:01.5] a\n[00:01.05] b\n[00:01.345] c\n[00:01] d");
    let got: Vec<u64> = lines.iter().map(|(ms, _)| *ms).collect();
    assert_eq!(got, vec![1000, 1050, 1345, 1500]);
}

#[test]
fn lrc_bom_and_crlf() {
    let text = "\u{feff}[00:02.00] first\r\n[00:01.00] zero\r\n";
    let lines = parse_lrc(text);
    assert_eq!(
        lines,
        vec![(1000, "zero".to_string()), (2000, "first".to_string())]
    );
}

#[test]
fn clients_reject_bad_input_without_network() {
    let http = Http::new();
    assert!(matches!(
        Deezer::new(http.clone()).track_by_isrc("GB-DUW bad"),
        Err(MetaError::InvalidArgument(_))
    ));
    assert!(matches!(
        MusicBrainz::new(http.clone()).recording_isrcs("not an mbid!"),
        Err(MetaError::InvalidArgument(_))
    ));
    assert!(matches!(
        CoverArtArchive::new(http).front_cover("0f6c-aa", 300),
        Err(MetaError::InvalidArgument(_))
    ));
}

#[test]
fn user_agent_has_no_personal_data() {
    assert!(USER_AGENT.starts_with("Phonotheque/"));
    assert!(USER_AGENT.contains("personal desktop music player"));
    assert!(!USER_AGENT.contains('@'));
}
