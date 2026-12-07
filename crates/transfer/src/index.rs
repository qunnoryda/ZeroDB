//! Индекс кеша: то, что менеджеру нужно от SQLite. Реализация `DbCacheIndex` держит `storage::Db` за мьютексом.

use std::collections::HashSet;
use std::sync::Mutex;

use core_model::CandidateId;
use storage::{CacheStatus, CacheTier, CacheTotals, CachedAsset, Db, NewCachedAsset, Result};

/// Операции над строками аудиокеша. Все методы синхронные и потокобезопасные.
pub trait CacheIndex: Send + Sync {
    /// Публикует готовый файл (строка появляется в статусе `ready`, одна транзакция).
    fn publish(&self, asset: &NewCachedAsset) -> Result<()>;
    fn get(&self, candidate: CandidateId) -> Result<Option<CachedAsset>>;
    fn list(&self) -> Result<Vec<CachedAsset>>;
    fn touch(&self, candidate: CandidateId, at_ms: i64) -> Result<bool>;
    fn set_tier(&self, candidate: CandidateId, tier: CacheTier, at_ms: i64) -> Result<bool>;
    fn set_status(&self, candidate: CandidateId, status: CacheStatus) -> Result<bool>;
    fn delete(&self, candidate: CandidateId) -> Result<bool>;
    fn totals(&self) -> Result<CacheTotals>;
    /// Эфемерные готовые строки от самой давно использованной; `exclude` не возвращается.
    fn eviction_candidates(&self, exclude: &HashSet<CandidateId>) -> Result<Vec<CachedAsset>>;
}

/// `CacheIndex` поверх `storage::Db`.
pub struct DbCacheIndex {
    db: Mutex<Db>,
}

impl DbCacheIndex {
    pub fn new(db: Db) -> Self {
        Self { db: Mutex::new(db) }
    }

    /// Выполняет замыкание с доступом к БД (для операций, которых нет в трейте, например, `upsert_local_track`).
    pub fn with_db<T>(&self, f: impl FnOnce(&mut Db) -> T) -> T {
        let mut guard = self.db.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut guard)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Db> {
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl CacheIndex for DbCacheIndex {
    fn publish(&self, asset: &NewCachedAsset) -> Result<()> {
        self.lock().cached_asset_publish(asset)
    }

    fn get(&self, candidate: CandidateId) -> Result<Option<CachedAsset>> {
        self.lock().cached_asset_get(candidate)
    }

    fn list(&self) -> Result<Vec<CachedAsset>> {
        self.lock().cached_asset_list()
    }

    fn touch(&self, candidate: CandidateId, at_ms: i64) -> Result<bool> {
        self.lock().cached_asset_touch(candidate, at_ms)
    }

    fn set_tier(&self, candidate: CandidateId, tier: CacheTier, at_ms: i64) -> Result<bool> {
        self.lock().cached_asset_set_tier(candidate, tier, at_ms)
    }

    fn set_status(&self, candidate: CandidateId, status: CacheStatus) -> Result<bool> {
        self.lock().cached_asset_set_status(candidate, status)
    }

    fn delete(&self, candidate: CandidateId) -> Result<bool> {
        self.lock().cached_asset_delete(candidate)
    }

    fn totals(&self) -> Result<CacheTotals> {
        self.lock().cached_asset_totals()
    }

    fn eviction_candidates(&self, exclude: &HashSet<CandidateId>) -> Result<Vec<CachedAsset>> {
        self.lock().cached_asset_eviction_candidates(exclude)
    }
}
