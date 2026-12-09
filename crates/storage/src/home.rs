//! «Главная» (2.0): выборка «давно не слушали». Только чтение.

use core_model::LibraryTrackRow;
use rusqlite::params;

use crate::stats::MIN_COUNTED_LISTEN_MS;
use crate::{Db, Result, row_to_track};

impl Db {
    /// Записи фонотеки, которые засчитано слушали не реже `min_plays` раз, но последний раз
    /// не позже `quiet_before_ms` (мс Unix). Порядок случайный; не больше `limit` строк.
    /// Учитываются только записи с локальным файлом. `plays` строки — всего засчитанных прослушиваний.
    pub fn forgotten_tracks(&self, min_plays: u32, quiet_before_ms: i64, limit: u32) -> Result<Vec<LibraryTrackRow>> {
        let sql = "SELECT r.id,
                    (SELECT c.id FROM audio_candidates c WHERE c.recording_id = r.id AND c.provider_id = 'local'
                     ORDER BY c.id LIMIT 1),
                    r.title, r.artist_display, r.album_title, r.duration_ms, r.cover_key,
                    EXISTS (SELECT 1 FROM favorites f WHERE f.recording_id = r.id),
                    COUNT(*)
             FROM play_history h
             JOIN recordings r ON r.id = h.recording_id
             WHERE h.listened_ms >= ?1
               AND EXISTS (SELECT 1 FROM audio_candidates c WHERE c.recording_id = r.id AND c.provider_id = 'local')
             GROUP BY r.id
             HAVING COUNT(*) >= ?2 AND MAX(h.played_at) <= ?3
             ORDER BY RANDOM()
             LIMIT ?4";
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(
            params![MIN_COUNTED_LISTEN_MS, i64::from(min_plays), quiet_before_ms, i64::from(limit)],
            |r| {
                let mut track = row_to_track(r)?;
                track.plays = u32::try_from(r.get::<_, i64>(8)?).unwrap_or(u32::MAX);
                Ok(track)
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

#[cfg(test)]
mod tests {
    use core_model::RecordingId;

    use super::*;

    /// Записи фонотеки с одной локальной копией: id, название.
    fn add_track(db: &Db, title: &str) -> RecordingId {
        db.conn
            .execute(
                "INSERT INTO recordings (title, title_norm, artist_display, artist_norm, metadata_origin, created_at, updated_at)
                 VALUES (?1, ?1, 'Артист', 'артист', 'LocalFileTags', 1, 1)",
                params![title],
            )
            .expect("запись");
        let id = db.conn.last_insert_rowid();
        db.conn
            .execute(
                "INSERT INTO audio_candidates (recording_id, provider_id, provider_display_name, external_id,
                     metadata_origin, download_allowed, last_checked_at)
                 VALUES (?1, 'local', 'Локально', ?2, 'LocalFileTags', 0, 1)",
                params![id, format!("/music/{title}.mp3")],
            )
            .expect("копия");
        RecordingId(id)
    }

    fn listen(db: &Db, id: RecordingId, played_at: i64) {
        db.append_history(id, played_at, 120_000).expect("история");
    }

    #[test]
    fn picks_only_old_frequent_local_tracks() {
        let db = Db::open_in_memory().expect("база");
        let old = add_track(&db, "давно");
        let fresh = add_track(&db, "недавно");
        let rare = add_track(&db, "редко");
        let quiet_before = 1_000_000;
        for t in [100_000, 200_000, 300_000] {
            listen(&db, old, t);
        }
        for t in [100_000, 200_000, 2_000_000] {
            listen(&db, fresh, t);
        }
        for t in [100_000, 200_000] {
            listen(&db, rare, t);
        }
        let rows = db.forgotten_tracks(3, quiet_before, 10).expect("выборка");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].recording_id, old);
        assert_eq!(rows[0].plays, 3);
    }

    #[test]
    fn short_listens_do_not_count() {
        let db = Db::open_in_memory().expect("база");
        let id = add_track(&db, "короткие");
        for t in [100_000, 200_000, 300_000] {
            db.append_history(id, t, 5_000).expect("история");
        }
        assert!(db.forgotten_tracks(3, 1_000_000, 10).expect("выборка").is_empty());
    }
}
