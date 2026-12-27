//! Загрузки и аудиокеш фонотеки: конвейер `queued → downloading → verifying → ready`, атомарная публикация
//! файла, LRU-вытеснение и сверка с диском.
//!
//! Модуль синхронный: потоки `std::thread`, без асинхронного рантайма.

mod disk;
mod fetch;
mod segmented;
mod index;
mod manager;
mod verify;

#[cfg(test)]
mod tests;

pub use disk::{DiskSpace, SystemDiskSpace};
pub use fetch::{DownloadRequest, FetchError, Fetcher, HttpFetcher, OpenedStream, USER_AGENT};
pub use index::{CacheIndex, DbCacheIndex};
pub use manager::{
    DEFAULT_EPHEMERAL_LIMIT_BYTES, DEFAULT_MAX_PARALLEL, DEFAULT_MIN_FREE_BYTES, EnqueueRequest, EvictionReport,
    ReconcileReport, TransferConfig, TransferError, TransferEvent, TransferManager,
};
pub use verify::{AudioVerifier, VerifyError, VerifyInfo, Verifier};
