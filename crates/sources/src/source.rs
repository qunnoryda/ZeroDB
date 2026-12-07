use crate::error::{Result, SourceError};
use crate::model::{DownloadSpec, ProviderKind, RemoteTrack};

/// A remote music source. Implementations are blocking and may be shared across threads.
pub trait Source: Send + Sync {
    fn kind(&self) -> ProviderKind;

    /// Searches the provider. Returns at most `limit` tracks, each with its computed actions.
    fn search(&self, query: &str, limit: usize) -> Result<Vec<RemoteTrack>>;

    /// Resolves a URL for streaming. Fails with `NotAllowed` unless `actions.stream` is set.
    fn resolve_stream(&self, t: &RemoteTrack) -> Result<DownloadSpec>;

    /// Resolves a URL for downloading. Fails with `NotAllowed` unless `actions.download` is set.
    fn resolve_download(&self, t: &RemoteTrack) -> Result<DownloadSpec>;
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
