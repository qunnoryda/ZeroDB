//! Blocking HTTP clients for metadata enrichment (MusicBrainz, Cover Art Archive,
//! Deezer, iTunes Search, LRCLIB, Genius, NetEase Cloud Music, lyrics.ovh) plus pure
//! matching helpers.
//!
//! This crate has no database and no core integration: callers own caching and
//! decide what to do with the results. Every client is cheap to clone-construct
//! around a shared [`Http`] handle, which carries the agent, the User-Agent and
//! the per-service rate limiters.

pub mod coverart;
pub mod deezer;
pub mod error;
pub mod genius;
pub mod http;
pub mod itunes;
pub mod lrclib;
pub mod matching;
pub mod musicbrainz;
pub mod netease;
pub mod oembed;
pub mod ovh;
pub mod ratelimit;
pub mod words;
pub mod ytmusic;

pub use coverart::CoverArtArchive;
pub use deezer::{Deezer, DzAlbum, DzAlbumDetail, DzArtist, DzPlaylist, DzRanked, DzSound, DzTrack};
pub use error::{MetaError, Result};
pub use genius::{Genius, GeniusSong};
pub use http::{Http, Service, USER_AGENT};
pub use itunes::{ItTrack, Itunes};
pub use lrclib::{LrcHit, Lrclib, Lyrics};
pub use netease::{NeLyric, NeSong, Netease};
pub use ovh::LyricsOvh;
pub use matching::{
    AUTO_THRESHOLD, Candidate, DOUBTFUL_THRESHOLD, MatchResult, TrackQuery, Verdict, VersionTag,
    evaluate, match_score, normalize, version_tag, version_tags,
};
pub use musicbrainz::{MbRecording, MbRelease, MusicBrainz, escape_lucene};
pub use ratelimit::RateLimiter;
pub use ytmusic::{YtMusic, YtTrack};
