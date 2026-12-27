//! CoreService: очередь, библиотека, воспроизведение.

pub mod account;
pub mod adapters;
pub mod devices;
pub mod downloads;
pub mod enrich;
pub mod online;
pub mod import_match;
pub mod queue;
pub mod remote_search;
pub mod replaygain;
pub mod scrobble;
pub mod sync;
pub mod service;
pub mod sources_cfg;
pub mod substitute;

pub use replaygain::{PREAMP_LIMIT_DB, parse_preamp_db, replay_gain_factor, sanitize_preamp_db};
pub use enrich::{HttpSource, MetadataSource};
pub use downloads::{DownloadDeps, FetchSpec, SpecResolver};
pub use remote_search::{RemoteOutcome, RemoteSearch, SEARCH_LIMIT, SEARCH_TIMEOUT};
pub use service::{
    CoreConfig, CoreHandle, EventSink, LIVE_START_BYTES, MixCatalog, PlayerEvent, PlayerPort, SourcesOptions, spawn,
    spawn_with_downloads,
    spawn_with_source, spawn_with_sources,
};
pub use sources_cfg::{
    BuildOutcome, ConfigSourceBuilder, CredentialStore, KeyringStore, MemoryCredentials, SourceBuilder,
    SourcesConfig, SubsonicServer, TestOutcome,
};
