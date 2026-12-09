//! Радио (2.0): выборки фонотеки для бесконечной очереди. Только чтение.

use core_model::LibraryTrackRow;
use rusqlite::{OptionalExtension, params};

use crate::{ARTIST_KEY, Db, Result, TRACK_COLUMNS, TRACK_JOINS, normalize};

impl Db {
    /// Локальный файл с тем же названием и исполнителем (сравнение без учёта регистра и пробелов).
    /// `None`, если такого трека в фонотеке нет.
    pub fn radio_local_match(&self, title: &str, artist: &str) -> Result<Option<LibraryTrackRow>> {
        let sql = format!(
            "SELECT {TRACK_COLUMNS} FROM recordings r {TRACK_JOINS}
             WHERE r.title_norm = ?1 AND r.artist_norm = ?2
             ORDER BY r.id LIMIT 1"
        );
        let row = self
            .conn
            .query_row(&sql, params![normalize(title), normalize(artist)], crate::row_to_track)
            .optional()?;
        Ok(row)
    }

    /// Самый частый жанр исполнителя в фонотеке (пусто, если тегов жанра нет).
    pub fn radio_artist_genre(&self, artist: &str) -> Result<Option<String>> {
        let sql = format!(
            "SELECT r.genre FROM recordings r {TRACK_JOINS}
             WHERE {ARTIST_KEY} = ?1 AND r.genre <> ''
             GROUP BY r.genre ORDER BY COUNT(*) DESC, r.genre LIMIT 1"
        );
        let genre = self.conn.query_row(&sql, params![artist], |r| r.get::<_, String>(0)).optional()?;
        Ok(genre)
    }

    /// Случайные треки фонотеки того же жанра у других исполнителей (не более `limit`).
    pub fn radio_genre_tracks(&self, genre: &str, not_artist: &str, limit: u32) -> Result<Vec<LibraryTrackRow>> {
        let sql = format!(
            "SELECT {TRACK_COLUMNS} FROM recordings r {TRACK_JOINS}
             WHERE r.genre = ?1 AND {ARTIST_KEY} <> ?2
             ORDER BY RANDOM() LIMIT ?3"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![genre, not_artist, i64::from(limit)], crate::row_to_track)?;
        let tracks = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(tracks)
    }

    /// Пары (название, исполнитель) в нормализованном виде, которые играли не раньше `since_ms`.
    pub fn radio_recent_keys(&self, since_ms: i64) -> Result<Vec<(String, String)>> {
        let sql = "SELECT DISTINCT r.title_norm, r.artist_norm FROM play_history h
                   JOIN recordings r ON r.id = h.recording_id
                   WHERE h.played_at >= ?1";
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![since_ms], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let keys = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(keys)
    }

}
