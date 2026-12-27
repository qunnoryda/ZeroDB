use std::sync::atomic::AtomicBool;

use crate::error::{Result, SourceError};
use crate::model::{DownloadSpec, ProviderKind, RemoteTrack};

/// A remote music source. Implementations are blocking and may be shared across threads.
pub trait Source: Send + Sync {
    fn kind(&self) -> ProviderKind;

    /// Searches the provider. Returns at most `limit` tracks, each with its computed actions.
    fn search(&self, query: &str, limit: usize) -> Result<Vec<RemoteTrack>>;

    /// Like `search`, but may stop early once `cancel` is set. Sources that answer quickly ignore the flag.
    fn search_cancellable(&self, query: &str, limit: usize, _cancel: &AtomicBool) -> Result<Vec<RemoteTrack>> {
        self.search(query, limit)
    }

    /// Resolves a URL for streaming. Fails with `NotAllowed` unless `actions.stream` is set.
    fn resolve_stream(&self, t: &RemoteTrack) -> Result<DownloadSpec>;

    /// Resolves a URL for downloading. Fails with `NotAllowed` unless `actions.download` is set.
    fn resolve_download(&self, t: &RemoteTrack) -> Result<DownloadSpec>;

    /// Like `resolve_download` / `resolve_stream`, but may stop early once `cancel` is set.
    /// Sources that answer quickly ignore the flag.
    fn resolve_cancellable(&self, t: &RemoteTrack, for_download: bool, _cancel: &AtomicBool) -> Result<DownloadSpec> {
        if for_download { self.resolve_download(t) } else { self.resolve_stream(t) }
    }
}

/// Rejects a track that belongs to another provider.
pub(crate) fn expect_provider(t: &RemoteTrack, kind: ProviderKind) -> Result<()> {
    if t.provider == kind {
        Ok(())
    } else {
        Err(SourceError::InvalidArgument(format!(
            "track belongs to {:?}, not {:?}",
            t.provider, kind
        )))
    }
}
