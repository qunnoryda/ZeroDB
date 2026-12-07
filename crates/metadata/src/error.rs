/// Errors produced by the metadata clients.
#[derive(Debug, thiserror::Error)]
pub enum MetaError {
    /// Connection, DNS, TLS or timeout failure.
    #[error("network error: {0}")]
    Transport(#[from] ureq::Error),

    /// Non-success HTTP status that was not handled (404 is mapped to `None`).
    /// Status 429/503 surface here only after the retry budget is exhausted.
    #[error("unexpected HTTP status {0}")]
    Status(u16),

    /// Response body was not the JSON shape we expect.
    #[error("invalid JSON response: {0}")]
    Json(#[from] serde_json::Error),

    /// The service answered 200 but reported an error inside the body.
    #[error("API error: {0}")]
    Api(String),

    /// Caller passed a value that cannot be sent (e.g. malformed MBID).
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
}

pub type Result<T> = std::result::Result<T, MetaError>;
