//! Строки аудиокеша (`cached_assets`): публикация, LRU-выборка, уровни, суммы, двухфазное удаление.

use super::*;

fn candidate(db: &mut Db, path: &str) -> CandidateId {
    let track = ScannedTrack {
        path: path.to_string(),
        size_bytes: 1000,
        mtime_ms: 1_700_000_000_000,
        title: path.to_string(),
        artist: "Artist".to_string(),
        duration_ms: Some(180_000),
        ..Default::default()
    };
    db.upsert_local_track("/music", &track).unwrap().1
}

fn db_with_root() -> Db {
    let db = Db::open_in_memory().unwrap();
    db.add_root("/music").unwrap();
    db
}

fn asset(c: CandidateId, tier: CacheTier, bytes: u64) -> NewCachedAsset {
    NewCachedAsset {
        candidate_id: c,
        rel_path: format!("objects/{:02x}/{}.mp3", c.0 & 0xff, c.0),
        tier,
        byte_size: bytes,
        codec: "mp3".to_string(),
        duration_ms: Some(1234),
        blake3_hash: "ab".repeat(32),
        sample_rate_hz: None,
    }
}

#[test]
fn publish_then_get_round_trip() {
    let mut db = db_with_root();
    let c = candidate(&mut db, "/music/a.mp3");
    assert!(db.cached_asset_get(c).unwrap().is_none());

    db.cached_asset_publish(&asset(c, CacheTier::Ephemeral, 500)).unwrap();
    let row = db.cached_asset_get(c).unwrap().unwrap();
    assert_eq!(row.candidate_id, c);
    assert_eq!(row.tier, CacheTier::Ephemeral);
    assert_eq!(row.status, CacheStatus::Ready);
    assert_eq!(row.byte_size, 500);
    assert_eq!(row.duration_ms, Some(1234));
    assert_eq!(row.blake3_hash.len(), 64);
    assert_eq!(row.pinned_at_ms, None);
    assert_eq!(row.created_at_ms, row.last_accessed_at_ms);
    assert_eq!(db.cached_asset_list().unwrap(), vec![row]);
}

#[test]
fn publish_requires_existing_candidate() {
    let mut db = db_with_root();
    let missing = CandidateId(9_999);
    assert!(db.cached_asset_publish(&asset(missing, CacheTier::Ephemeral, 1)).is_err());
    assert!(db.cached_asset_list().unwrap().is_empty());
}

#[test]
fn publish_again_replaces_row() {
    let mut db = db_with_root();
    let c = candidate(&mut db, "/music/a.mp3");
    db.cached_asset_publish(&asset(c, CacheTier::Ephemeral, 500)).unwrap();
    db.cached_asset_set_status(c, CacheStatus::PendingDelete).unwrap();
    db.cached_asset_publish(&asset(c, CacheTier::Pinned, 700)).unwrap();
    let row = db.cached_asset_get(c).unwrap().unwrap();
    assert_eq!(row.status, CacheStatus::Ready);
    assert_eq!(row.tier, CacheTier::Pinned);
    assert_eq!(row.byte_size, 700);
    assert!(row.pinned_at_ms.is_some());
    assert_eq!(db.cached_asset_list().unwrap().len(), 1);
}

#[test]
fn touch_and_tier_change() {
    let mut db = db_with_root();
    let c = candidate(&mut db, "/music/a.mp3");
    db.cached_asset_publish(&asset(c, CacheTier::Ephemeral, 10)).unwrap();

    assert!(db.cached_asset_touch(c, 42).unwrap());
    assert_eq!(db.cached_asset_get(c).unwrap().unwrap().last_accessed_at_ms, 42);

    assert!(db.cached_asset_set_tier(c, CacheTier::Pinned, 50).unwrap());
    let row = db.cached_asset_get(c).unwrap().unwrap();
    assert_eq!(row.tier, CacheTier::Pinned);
    assert_eq!(row.pinned_at_ms, Some(50));

    assert!(db.cached_asset_set_tier(c, CacheTier::Ephemeral, 60).unwrap());
    let row = db.cached_asset_get(c).unwrap().unwrap();
    assert_eq!(row.tier, CacheTier::Ephemeral);
    assert_eq!(row.pinned_at_ms, None);

    // Несуществующая строка: ничего не меняется, без ошибки.
    assert!(!db.cached_asset_touch(CandidateId(12345), 1).unwrap());
    assert!(!db.cached_asset_set_tier(CandidateId(12345), CacheTier::Pinned, 1).unwrap());
}

#[test]
fn totals_split_by_tier_and_count_pending_delete() {
    let mut db = db_with_root();
    let a = candidate(&mut db, "/music/a.mp3");
    let b = candidate(&mut db, "/music/b.mp3");
    let c = candidate(&mut db, "/music/c.mp3");
    db.cached_asset_publish(&asset(a, CacheTier::Ephemeral, 100)).unwrap();
    db.cached_asset_publish(&asset(b, CacheTier::Pinned, 300)).unwrap();
    db.cached_asset_publish(&asset(c, CacheTier::Ephemeral, 50)).unwrap();
    db.cached_asset_set_status(c, CacheStatus::PendingDelete).unwrap();

    let t = db.cached_asset_totals().unwrap();
    assert_eq!(
        t,
        CacheTotals { ephemeral_bytes: 150, ephemeral_count: 2, pinned_bytes: 300, pinned_count: 1 }
    );
    assert_eq!(CacheTotals::default().ephemeral_bytes, 0);
}

#[test]
fn eviction_candidates_are_lru_ephemeral_ready_and_excluded() {
    let mut db = db_with_root();
    let a = candidate(&mut db, "/music/a.mp3");
    let b = candidate(&mut db, "/music/b.mp3");
    let c = candidate(&mut db, "/music/c.mp3");
    let p = candidate(&mut db, "/music/p.mp3");
    let d = candidate(&mut db, "/music/d.mp3");
    db.cached_asset_publish(&asset(a, CacheTier::Ephemeral, 1)).unwrap();
    db.cached_asset_publish(&asset(b, CacheTier::Ephemeral, 1)).unwrap();
    db.cached_asset_publish(&asset(c, CacheTier::Ephemeral, 1)).unwrap();
    db.cached_asset_publish(&asset(p, CacheTier::Pinned, 1)).unwrap();
    db.cached_asset_publish(&asset(d, CacheTier::Ephemeral, 1)).unwrap();
    db.cached_asset_touch(a, 30).unwrap();
    db.cached_asset_touch(b, 10).unwrap();
    db.cached_asset_touch(c, 20).unwrap();
    db.cached_asset_touch(p, 1).unwrap();
    db.cached_asset_set_status(d, CacheStatus::PendingDelete).unwrap();

    let none = HashSet::new();
    let order: Vec<CandidateId> = db
        .cached_asset_eviction_candidates(&none)
        .unwrap()
        .into_iter()
        .map(|r| r.candidate_id)
        .collect();
    assert_eq!(order, vec![b, c, a]);

    let excluded: HashSet<CandidateId> = [c].into_iter().collect();
    let order: Vec<CandidateId> = db
        .cached_asset_eviction_candidates(&excluded)
        .unwrap()
        .into_iter()
        .map(|r| r.candidate_id)
        .collect();
    assert_eq!(order, vec![b, a]);
}

#[test]
fn two_phase_delete_rows() {
    let mut db = db_with_root();
    let c = candidate(&mut db, "/music/a.mp3");
    db.cached_asset_publish(&asset(c, CacheTier::Ephemeral, 1)).unwrap();

    assert!(db.cached_asset_set_status(c, CacheStatus::PendingDelete).unwrap());
    assert_eq!(db.cached_asset_get(c).unwrap().unwrap().status, CacheStatus::PendingDelete);
    // Строка в pending_delete не попадает в выборку вытеснения.
    assert!(db.cached_asset_eviction_candidates(&HashSet::new()).unwrap().is_empty());

    assert!(db.cached_asset_delete(c).unwrap());
    assert!(db.cached_asset_get(c).unwrap().is_none());
    assert!(!db.cached_asset_delete(c).unwrap());
}

#[test]
fn deleting_candidate_cascades_to_cache_row() {
    let mut db = db_with_root();
    let c = candidate(&mut db, "/music/a.mp3");
    db.cached_asset_publish(&asset(c, CacheTier::Pinned, 1)).unwrap();
    db.remove_local_files_not_in("/music", &HashSet::new()).unwrap();
    assert!(db.cached_asset_get(c).unwrap().is_none());
}

#[test]
fn publish_saves_sample_rate_to_candidate() {
    let mut db = db_with_root();
    let c = candidate(&mut db, "/music/a.mp3");
    assert_eq!(db.candidate_row(c).unwrap().unwrap().sample_rate_hz, None);

    let mut a = asset(c, CacheTier::Ephemeral, 1);
    a.sample_rate_hz = Some(44_100);
    db.cached_asset_publish(&a).unwrap();
    assert_eq!(db.candidate_row(c).unwrap().unwrap().sample_rate_hz, Some(44_100));

    // Без частоты в проверке существующее значение не затирается.
    let no_rate = asset(c, CacheTier::Ephemeral, 1);
    db.cached_asset_publish(&no_rate).unwrap();
    assert_eq!(db.candidate_row(c).unwrap().unwrap().sample_rate_hz, Some(44_100));
}
