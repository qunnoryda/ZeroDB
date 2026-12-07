//! iTunes Search API (itunes.apple.com/search). No key. Rate limit: ~20 requests per minute.

use serde::Deserialize;

use crate::error::Result;
use crate::http::{Http, Service};

const BASE: &str = "https://itunes.apple.com/search";
const SMALL_ART: &str = "100x100bb";
const LARGE_ART: &str = "600x600bb";

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, Deserialize)]
pub struct ItTrack {
    #[serde(rename = "trackName", default)]
    pub track_name: String,
    #[serde(rename = "artistName", default)]
    pub artist_name: String,
    #[serde(rename = "collectionName", default)]
    pub collection_name: Option<String>,
    #[serde(rename = "trackTimeMillis", default)]
    pub track_time_millis: Option<u64>,
    #[serde(rename = "artworkUrl100", default)]
    pub artwork_url_100: Option<String>,
}

impl ItTrack {
    /// Artwork URL upscaled to 600x600, if the result has artwork.
    pub fn artwork_600(&self) -> Option<String> {
        self.artwork_url_100.as_deref().map(upscale_artwork)
    }
}

/// Rewrite an iTunes artwork URL from its 100x100 variant to 600x600.
/// URLs without the `100x100bb` token are returned unchanged.
pub fn upscale_artwork(url: &str) -> String {
    url.replace(SMALL_ART, LARGE_ART)
}

#[derive(Clone)]
pub struct Itunes {
    http: Http,
}

impl Itunes {
    pub fn new(http: Http) -> Self {
        Self { http }
    }

    /// Song search by `"<artist> <title>"` term. Returns up to 10 results.
    pub fn search_song(&self, title: &str, artist: &str) -> Result<Vec<ItTrack>> {
        let term = format!("{artist} {title}");
        let params = [
            ("term", term.as_str()),
            ("entity", "song"),
            ("media", "music"),
            ("limit", "10"),
        ];
        match self.http.get_text(Service::ITunes, BASE, &params)? {
            Some(body) => parse_search(&body),
            None => Ok(Vec::new()),
        }
    }
}

#[derive(Deserialize)]
struct RawSearch {
    #[serde(default)]
    results: Vec<ItTrack>,
}

/// Parse an iTunes search response body.
pub fn parse_search(json: &str) -> Result<Vec<ItTrack>> {
    Ok(serde_json::from_str::<RawSearch>(json)?.results)
}
