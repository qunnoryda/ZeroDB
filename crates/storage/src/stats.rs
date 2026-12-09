//! Статистика прослушиваний (экран «Статистика»): агрегаты по `play_history`. Только чтение.
//! Засчитывается прослушивание не короче `MIN_COUNTED_LISTEN_MS`. Дни и часы — локальные:
//! смещение от UTC передаётся в минутах (`tz_offset_min`, UTC+3 = 180).

use core_model::{RecordingId, StatsArtist, StatsSummary, StatsTrack};
use rusqlite::params;

use crate::{ARTIST_KEY, Db, Result, UNKNOWN_ARTIST};

/// Прослушивание короче этого порога в статистику не попадает (пропуски трека, случайные нажатия).
pub const MIN_COUNTED_LISTEN_MS: i64 = 30_000;
const DAY_MS: i64 = 86_400_000;
const HOUR_MS: i64 = 3_600_000;
/// Условие «засчитано» для всех запросов статистики.
const COUNTED: &str = "h.listened_ms >= ?1";

/// Переводит значение SQL-счётчика в `u32` (насыщая, на практике не понадобится).
fn to_u32(v: i64) -> u32 {
    u32::try_from(v).unwrap_or(u32::MAX)
}

impl Db {
    /// Сводка за период `[from_ms, to_ms)`. `now_ms` задаёт «последние 7 дней» (локальные дни),
    /// `top_n` — длина топов. Пустая база даёт нулевую сводку.
    pub fn stats_summary(
        &self,
        from_ms: i64,
        to_ms: i64,
        now_ms: i64,
        tz_offset_min: i32,
        top_n: u32,
    ) -> Result<StatsSummary> {
        let (listened_ms, plays) = self.stats_totals(from_ms, to_ms)?;
        Ok(StatsSummary {
            listened_ms,
            plays,
            top_tracks: self.stats_top_tracks(from_ms, to_ms, top_n)?,
            top_artists: self.stats_top_artists(from_ms, to_ms, top_n)?,
            week_ms: self.stats_week(now_ms, tz_offset_min)?,
            hours_ms: self.stats_hours(from_ms, to_ms, tz_offset_min)?,
        })
    }

    /// Всего прослушано (мс) и число засчитанных прослушиваний за период.
    pub fn stats_totals(&self, from_ms: i64, to_ms: i64) -> Result<(i64, u32)> {
        let sql = format!(
            "SELECT COALESCE(SUM(h.listened_ms), 0), COUNT(*) FROM play_history h
             WHERE {COUNTED} AND h.played_at >= ?2 AND h.played_at < ?3"
        );
        let (ms, n) = self.conn.query_row(&sql, params![MIN_COUNTED_LISTEN_MS, from_ms, to_ms], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })?;
        Ok((ms, to_u32(n)))
    }

    /// Самые слушаемые треки за период: по числу прослушиваний, затем по времени.
    pub fn stats_top_tracks(&self, from_ms: i64, to_ms: i64, limit: u32) -> Result<Vec<StatsTrack>> {
        let sql = format!(
            "SELECT r.id, r.title, r.artist_display, COUNT(*) AS plays, SUM(h.listened_ms) AS listened
             FROM play_history h
             JOIN recordings r ON r.id = h.recording_id
             WHERE {COUNTED} AND h.played_at >= ?2 AND h.played_at < ?3
             GROUP BY r.id
             ORDER BY plays DESC, listened DESC, r.id
             LIMIT ?4"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params![MIN_COUNTED_LISTEN_MS, from_ms, to_ms, i64::from(limit)],
            |r| {
                Ok(StatsTrack {
                    recording_id: RecordingId(r.get(0)?),
                    title: r.get(1)?,
                    artist: r.get(2)?,
                    plays: to_u32(r.get(3)?),
                    listened_ms: r.get(4)?,
                })
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Самые слушаемые исполнители за период. Группа — имя без учёта регистра; имя в строке —
    /// одно из написаний из базы (по нему открывается страница исполнителя).
    pub fn stats_top_artists(&self, from_ms: i64, to_ms: i64, limit: u32) -> Result<Vec<StatsArtist>> {
        let sql = format!(
            "SELECT MIN(k) AS name, COUNT(*) AS plays, SUM(listened) AS listened FROM (
                 SELECT {ARTIST_KEY} AS k, h.listened_ms AS listened
                 FROM play_history h
                 JOIN recordings r ON r.id = h.recording_id
                 WHERE {COUNTED} AND h.played_at >= ?2 AND h.played_at < ?3
             )
             WHERE k <> '' AND k <> ?4
             GROUP BY LOWER(k)
             ORDER BY plays DESC, listened DESC, name
             LIMIT ?5"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params![MIN_COUNTED_LISTEN_MS, from_ms, to_ms, UNKNOWN_ARTIST, i64::from(limit)],
            |r| {
                Ok(StatsArtist {
                    name: r.get(0)?,
                    plays: to_u32(r.get(1)?),
                    listened_ms: r.get(2)?,
                })
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Прослушано за каждый из последних 7 локальных дней (включая сегодня), мс.
    /// `[0]` — самый ранний день, `[6]` — сегодня.
    pub fn stats_week(&self, now_ms: i64, tz_offset_min: i32) -> Result<[i64; 7]> {
        let off = i64::from(tz_offset_min) * 60_000;
        let today = (now_ms + off).div_euclid(DAY_MS);
        let first = today - 6;
        let from_ms = first * DAY_MS - off;
        let to_ms = (today + 1) * DAY_MS - off;
        let sql = format!(
            "SELECT (h.played_at + ?3) / ?4 AS day, SUM(h.listened_ms)
             FROM play_history h
             WHERE {COUNTED} AND h.played_at >= ?2 AND h.played_at < ?5
             GROUP BY day"
        );
        let mut out = [0i64; 7];
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![MIN_COUNTED_LISTEN_MS, from_ms, off, DAY_MS, to_ms], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (day, ms) = row?;
            let idx = day - first;
            if (0..7).contains(&idx) {
                out[idx as usize] += ms;
            }
        }
        Ok(out)
    }

    /// Прослушано по часам суток (локальное время) за период, мс.
    pub fn stats_hours(&self, from_ms: i64, to_ms: i64, tz_offset_min: i32) -> Result<[i64; 24]> {
        let off = i64::from(tz_offset_min) * 60_000;
        let sql = format!(
            "SELECT ((h.played_at + ?3) % ?4) / ?5 AS hour, SUM(h.listened_ms)
             FROM play_history h
             WHERE {COUNTED} AND h.played_at >= ?2 AND h.played_at < ?6
             GROUP BY hour"
        );
        let mut out = [0i64; 24];
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![MIN_COUNTED_LISTEN_MS, from_ms, off, DAY_MS, HOUR_MS, to_ms], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (hour, ms) = row?;
            if (0..24).contains(&hour) {
                out[hour as usize] += ms;
            }
        }
        Ok(out)
    }
}
