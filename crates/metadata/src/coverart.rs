//! Cover Art Archive (coverartarchive.org). Images are served by archive.org
//! after a redirect; `ureq` follows it. Rate limit: 2 requests per second.

use crate::error::{MetaError, Result};
use crate::http::{Http, Service};

const BASE: &str = "https://coverartarchive.org";

#[derive(Clone)]
pub struct CoverArtArchive {
    http: Http,
}

impl CoverArtArchive {
    pub fn new(http: Http) -> Self {
        Self { http }
    }

    /// Front cover of a release, `size` is 250, 500 or 1200 (px, longest side).
    /// `Ok(None)` when the archive has no front image for it.
    pub fn front_cover(&self, release_mbid: &str, size: u32) -> Result<Option<Vec<u8>>> {
        check_mbid(release_mbid)?;
        let url = format!("{BASE}/release/{release_mbid}/front-{}", check_size(size)?);
        self.fetch(&url)
    }

    /// Front cover of a release group, same sizes as [`Self::front_cover`].
    pub fn release_group_front_cover(
        &self,
        release_group_mbid: &str,
        size: u32,
    ) -> Result<Option<Vec<u8>>> {
        check_mbid(release_group_mbid)?;
        let url = format!(
            "{BASE}/release-group/{release_group_mbid}/front-{}",
            check_size(size)?
        );
        self.fetch(&url)
    }

    fn fetch(&self, url: &str) -> Result<Option<Vec<u8>>> {
        self.http
            .get_bytes(Service::CoverArtArchive, url, &[], "image/*")
    }
}

fn check_size(size: u32) -> Result<u32> {
    match size {
        250 | 500 | 1200 => Ok(size),
        other => Err(MetaError::InvalidArgument(format!(
            "cover size must be 250, 500 or 1200, got {other}"
        ))),
    }
}

fn check_mbid(id: &str) -> Result<()> {
    if !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        Ok(())
    } else {
        Err(MetaError::InvalidArgument(format!("bad MBID: {id:?}")))
    }
}
