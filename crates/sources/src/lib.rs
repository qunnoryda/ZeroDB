//! Blocking clients for remote music sources: Subsonic/Navidrome (own server), Jamendo,
//! Internet Archive and Audius.
//!
//! This crate is a pure library: no database, no core integration. Callers own caching,
//! persistence and the decision what to show. Every result carries [`Actions`] computed
//! from the license rules: a track is downloadable
//! only where the provider and the license allow it.

pub mod audius;
pub mod error;
pub mod internet_archive;
pub mod jamendo;
pub mod license;
pub mod model;
pub mod source;
pub mod subsonic;

mod http;

pub use audius::Audius;
pub use error::{Result, SourceError};
pub use http::USER_AGENT;
pub use internet_archive::{InternetArchive, escape_lucene};
pub use jamendo::{Jamendo, JamendoConfig};
pub use model::{Actions, DownloadSpec, License, ProviderKind, RemoteTrack};
pub use source::Source;
pub use subsonic::{StreamOptions, Subsonic, SubsonicConfig};
