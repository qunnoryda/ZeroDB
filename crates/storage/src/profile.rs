//! Страница «Профиль»: сводка по `play_history` и `favorites`. Только чтение. Считается в Rust, а не в SQL:
//! `LOWER` в SQLite не знает кириллицы, а порядок при равном числе прослушиваний должен совпасть с телефоном.

use std::collections::{HashMap, HashSet};

use core_model::{CoverKey, ProfileArtist, ProfileQuery, ProfileSummary, ProfileTrack, RecordingId};
use rusqlite::params;

use crate::stats::MIN_COUNTED_LISTEN_MS;
use crate::{Db, Result, is_unknown_artist, normalize};

/// При меньшем числе прослушиваний за 30 дней о вкусе они не говорят: берётся вся история.
const ENOUGH_PLAYS: usize = 10;
const TOP_ARTISTS: usize = 10;
const TOP_TRACKS: usize = 5;

/// Одна песня из разных источников — одна песня: у таких записей общий ISRC.
const SONG_KEY: &str = "COALESCE(NULLIF(r.isrc, ''), 'id:' || r.id)";

struct Play {
    song: String,
    recording: i64,
    title: String,
    artist: String,
    cover: Option<String>,
    at: i64,
    listened: i64,
}

impl Db {
    pub fn profile_summary(&self, q: &ProfileQuery) -> Result<ProfileSummary> {
        let sql = format!(
            "SELECT {SONG_KEY}, r.id, r.title, r.artist_display, r.cover_key, h.played_at, h.listened_ms
             FROM play_history h
             JOIN recordings r ON r.id = h.recording_id
             WHERE h.listened_ms >= ?1 AND h.played_at <= ?2
             ORDER BY h.played_at DESC, h.id DESC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![MIN_COUNTED_LISTEN_MS, q.now_ms], |r| {
            Ok(Play {
                song: r.get(0)?,
                recording: r.get(1)?,
                title: r.get(2)?,
                artist: r.get(3)?,
                cover: r.get(4)?,
                at: r.get(5)?,
                listened: r.get(6)?,
            })
        })?;
        let mut plays = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        // одно прослушивание могло прийти с двух устройств под разными записями одной песни
        let mut seen = HashSet::new();
        plays.retain(|p| seen.insert((p.song.clone(), p.at)));

        let likes: i64 = self.conn.query_row(
            &format!("SELECT COUNT(DISTINCT {SONG_KEY}) FROM favorites f JOIN recordings r ON r.id = f.recording_id"),
            [],
            |r| r.get(0),
        )?;

        let mut week_ms = [0i64; 7];
        for p in &plays {
            if let Some(day) = q.week_starts_ms.iter().rposition(|start| p.at >= *start) {
                week_ms[day] += p.listened;
            }
        }
        // от новых к старым: последние дни — начало списка
        let lately = plays.partition_point(|p| p.at >= q.recent_from_ms);
        let recent = lately >= ENOUGH_PLAYS;
        let counted = if recent { &plays[..lately] } else { &plays[..] };
        Ok(ProfileSummary {
            listened_ms: plays.iter().map(|p| p.listened).sum(),
            plays: u32::try_from(plays.len()).unwrap_or(u32::MAX),
            likes: u32::try_from(likes).unwrap_or(u32::MAX),
            first_played_ms: plays.last().map(|p| p.at),
            week_ms,
            recent,
            artists: top_artists(counted),
            tracks: top_tracks(counted),
        })
    }
}

/// Имена сравниваются без учёта регистра и лишних пробелов; показывается самое свежее написание.
fn top_artists(plays: &[Play]) -> Vec<ProfileArtist> {
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<ProfileArtist> = Vec::new();
    for p in plays {
        let key = normalize(&p.artist);
        if key.is_empty() || key == "<unknown>" || is_unknown_artist(p.artist.trim()) {
            continue;
        }
        let i = *index.entry(key).or_insert_with(|| {
            out.push(ProfileArtist { name: p.artist.clone(), plays: 0, cover_key: None });
            out.len() - 1
        });
        out[i].plays += 1;
        if out[i].cover_key.is_none() {
            out[i].cover_key = p.cover.clone().map(CoverKey);
        }
    }
    // сортировка устойчивая: при равенстве выше тот, кого слушали позже
    out.sort_by_key(|a| std::cmp::Reverse(a.plays));
    out.truncate(TOP_ARTISTS);
    out
}

fn top_tracks(plays: &[Play]) -> Vec<ProfileTrack> {
    let mut index: HashMap<&str, usize> = HashMap::new();
    let mut out: Vec<ProfileTrack> = Vec::new();
    for p in plays {
        let i = *index.entry(p.song.as_str()).or_insert_with(|| {
            out.push(ProfileTrack {
                recording_id: RecordingId(p.recording),
                title: p.title.clone(),
                artist: p.artist.clone(),
                plays: 0,
                cover_key: None,
            });
            out.len() - 1
        });
        out[i].plays += 1;
        if out[i].cover_key.is_none() {
            out[i].cover_key = p.cover.clone().map(CoverKey);
        }
    }
    out.sort_by_key(|t| std::cmp::Reverse(t.plays));
    out.truncate(TOP_TRACKS);
    out
}
