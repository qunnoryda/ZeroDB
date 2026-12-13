//! Умные плейлисты: один параметризованный SQL по правилам (`core_model::SmartPlaylist`).
//! Значения пользователя попадают в запрос только через `?`; строки в SQL не подставляются.

use core_model::{LibraryTrackRow, SmartPlaylist, SmartRule, SmartSort};
use rusqlite::types::Value;

use crate::stats::MIN_COUNTED_LISTEN_MS;
use crate::{COLLECTION_FILTER, COLLECTION_JOINS, Db, Result, TRACK_COLUMNS, normalize, row_to_collection_track};

const DAY_MS: i64 = 86_400_000;

impl Db {
    /// Треки умного плейлиста на момент `now_ms`: правила, порядок и лимит — из определения плейлиста.
    pub fn smart_tracks(&self, playlist: &SmartPlaylist, now_ms: i64) -> Result<Vec<LibraryTrackRow>> {
        let (sql, binds) = smart_query(playlist, now_ms);
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(binds.iter()), row_to_collection_track)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

/// SQL и значения привязки. Порядок значений совпадает с порядком `?` в тексте.
/// Выборка — коллекция (фонотека, сетевые записи из избранного и плейлистов); правила сужают её.
pub(crate) fn smart_query(playlist: &SmartPlaylist, now_ms: i64) -> (String, Vec<Value>) {
    let mut binds = Vec::new();
    // Правило без условия (пустая строка, пустой диапазон) пропускается.
    let clauses: Vec<String> =
        playlist.rules.iter().filter_map(|rule| rule_clause(rule, now_ms, &mut binds)).collect();
    let mut sql = format!(
        "SELECT {TRACK_COLUMNS}, c.provider_id, c.provider_display_name
         FROM recordings r {COLLECTION_JOINS} WHERE {COLLECTION_FILTER}"
    );
    if !clauses.is_empty() {
        let glue = if playlist.match_all { " AND " } else { " OR " };
        sql.push_str(" AND (");
        sql.push_str(&clauses.join(glue));
        sql.push(')');
    }
    sql.push_str(" ORDER BY ");
    sql.push_str(order_sql(playlist.sort));
    if let Some(limit) = playlist.limit {
        sql.push_str(" LIMIT ?");
        binds.push(Value::Integer(i64::from(limit)));
    }
    (sql, binds)
}

/// Условие одного правила; `None` — правило ничего не ограничивает.
fn rule_clause(rule: &SmartRule, now_ms: i64, binds: &mut Vec<Value>) -> Option<String> {
    match rule {
        SmartRule::Genre { contains } => {
            let needle = contains.trim();
            if needle.is_empty() {
                return None;
            }
            // lower() в SQLite понимает только ASCII, поэтому сравниваем и с исходным написанием.
            binds.push(Value::Text(needle.to_lowercase()));
            binds.push(Value::Text(needle.to_string()));
            Some("(instr(lower(r.genre), ?) > 0 OR instr(r.genre, ?) > 0)".into())
        }
        SmartRule::YearRange { from, to } => {
            let mut parts = Vec::new();
            if let Some(from) = from {
                parts.push("r.year >= ?");
                binds.push(Value::Integer(i64::from(*from)));
            }
            if let Some(to) = to {
                parts.push("r.year <= ?");
                binds.push(Value::Integer(i64::from(*to)));
            }
            (!parts.is_empty()).then(|| format!("({})", parts.join(" AND ")))
        }
        SmartRule::MinRating(stars) => {
            binds.push(Value::Integer(i64::from((*stars).min(5))));
            Some("(r.rating >= ?)".into())
        }
        SmartRule::NotPlayedForDays(days) => {
            // «Слушал» — только прослушивания не короче порога (как в статистике).
            binds.push(Value::Integer(MIN_COUNTED_LISTEN_MS));
            binds.push(Value::Integer(now_ms.saturating_sub(days_ms(*days))));
            Some(
                "NOT EXISTS (SELECT 1 FROM play_history ph WHERE ph.recording_id = r.id
                    AND ph.listened_ms >= ? AND ph.played_at >= ?)"
                    .into(),
            )
        }
        SmartRule::PlayedAtLeast(count) => {
            binds.push(Value::Integer(MIN_COUNTED_LISTEN_MS));
            binds.push(Value::Integer(i64::from(*count)));
            Some(
                "((SELECT COUNT(*) FROM play_history ph WHERE ph.recording_id = r.id
                    AND ph.listened_ms >= ?) >= ?)"
                    .into(),
            )
        }
        SmartRule::AddedWithinDays(days) => {
            binds.push(Value::Integer(now_ms.saturating_sub(days_ms(*days))));
            Some("(r.created_at >= ?)".into())
        }
        SmartRule::Artist { contains } => {
            let needle = normalize(contains);
            if needle.is_empty() {
                return None;
            }
            binds.push(Value::Text(needle));
            Some("(instr(r.artist_norm, ?) > 0)".into())
        }
    }
}

fn days_ms(days: u32) -> i64 {
    i64::from(days).saturating_mul(DAY_MS)
}

/// Порядок строк. Совпадает с порядками экрана «Треки» (presenter/tools.rs `sort_tracks`).
fn order_sql(sort: SmartSort) -> &'static str {
    match sort {
        SmartSort::Artist => "r.artist_norm, r.album_title, r.disc_no, r.track_no, r.title_norm, r.id",
        SmartSort::Title => "r.title_norm, r.id",
        SmartSort::Added => "r.created_at DESC, r.id DESC",
        SmartSort::Plays => "(SELECT COUNT(*) FROM play_history ph WHERE ph.recording_id = r.id) DESC, r.id",
        SmartSort::Year => "r.year IS NULL, r.year DESC, r.id",
        SmartSort::Rating => "r.rating DESC, r.id",
        SmartSort::Random => "random()",
    }
}
