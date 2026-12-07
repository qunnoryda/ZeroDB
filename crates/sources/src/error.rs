use crate::model::ProviderKind;

/// Errors produced by the source clients.
#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    /// The source is switched off by configuration (for example, no Jamendo client id).
    #[error("{provider:?} is disabled: {reason}")]
    Disabled {
        provider: ProviderKind,
        reason: &'static str,
    },

    /// Non-success HTTP status after any retries.
    #[error("{provider:?}: HTTP status {status}")]
    Http { provider: ProviderKind, status: u16 },

    /// The provider answered, but reported an error inside the response body.
    #[error("{provider:?}: API error ({code:?}): {message}")]
    Api {
        provider: ProviderKind,
        code: Option<i64>,
        message: String,
    },

    /// The provider could not be reached or no discovery host works.
    #[error("{provider:?} is unavailable: {reason}")]
    Unavailable {
        provider: ProviderKind,
        reason: String,
    },

    /// The licence or the provider rules do not allow the requested action.
    #[error("not allowed: {0}")]
    NotAllowed(String),

    /// The caller passed a value that cannot be used (empty query, foreign track, bad URL).
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// The response did not have the expected shape.
    #[error("unexpected response: {0}")]
    Parse(String),

    /// Connection, DNS, TLS or timeout failure.
    #[error("network error: {0}")]
    Transport(#[from] ureq::Error),

    /// Response body was not valid JSON.
    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),

    /// The operating system random source failed (needed for Subsonic salts).
    #[error("random source failed: {0}")]
    Random(String),
}

pub type Result<T> = std::result::Result<T, SourceError>;
