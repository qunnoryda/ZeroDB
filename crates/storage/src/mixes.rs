//! Миксы «Главной»: история, избранное и фонотека для подбора. Только чтение.
//! Отбор и веса — в ядре (`core/src/service/mixes.rs`), здесь — быстрые выборки по индексам.

use core_model::{CandidateId, CoverKey, RecordingId};
use rusqlite::params;

use crate::library::PROVIDER_OPENED;
use crate::{Db, ID_CHUNK, Result, id_list};

/// Прослушивание из истории: что, когда, сколько и дослушано ли.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MixListen {
    pub recording_id: RecordingId,
    pub played_at_ms: i64,
    pub listened_ms: i64,
    pub completed: bool,
}

/// Запись для подбора и показа микса.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MixTrackRow {
    pub recording_id: RecordingId,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub genre: String,
    pub duration_ms: Option<u32>,
    pub cover_key: Option<CoverKey>,
    /// Когда добавлена в избранное, мс Unix.
    pub favorite_at_ms: Option<i64>,
    /// Копия, которую можно сыграть: локальный файл, иначе скачанная, иначе из сети. `None` — играть нечего.
    pub candidate_id: Option<CandidateId>,
    /// Название сервиса; `None` — локальный файл.
    pub source: Option<String>,
}

/// Запись с избранным и лучшей играбельной копией; дальше идёт `WHERE`. `?1` — провайдер `opened`.
const SELECT: &str = "SELECT r.id, r.title, r.artist_display, r.album_title, r.genre, r.duration_ms, r.cover_key,
        f.created_at, c.id, c.provider_id, c.provider_display_name
     FROM recordings r
     LEFT JOIN favorites f ON f.recording_id = r.id
     LEFT JOIN audio_candidates c ON c.id = (
         SELECT x.id FROM audio_candidates x
         LEFT JOIN cached_assets a ON a.candidate_id = x.id AND a.status = 'ready'
         WHERE x.recording_id = r.id
           AND (x.provider_id IN ('local', ?1) OR a.candidate_id IS NOT NULL
                OR x.stream_allowed <> 0 OR x.download_allowed <> 0)
         ORDER BY x.provider_id IN ('local', ?1) DESC, a.candidate_id IS NOT NULL DESC, x.id
         LIMIT 1)";

impl Db {
    /// Последние `limit` прослушиваний не позже `until_ms`, сначала новые (любой длины, включая пропуски).
    pub fn mix_listens(&self, until_ms: i64, limit: u32) -> Result<Vec<MixListen>> {
        let mut stmt = self.conn.prepare(
            "SELECT recording_id, played_at, listened_ms, completed FROM play_history
             WHERE played_at <= ?1 ORDER BY played_at DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![until_ms, i64::from(limit)], |r| {
            Ok(MixListen {
                recording_id: RecordingId(r.get(0)?),
                played_at_ms: r.get(1)?,
                listened_ms: r.get(2)?,
                completed: r.get::<_, i64>(3)? != 0,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Насколько полны история и избранное к моменту `until_ms`: засчитанные прослушивания и лайки.
    pub fn mix_basis(&self, until_ms: i64) -> Result<u64> {
        let count: i64 = self.conn.query_row(
            "SELECT (SELECT COUNT(*) FROM play_history WHERE played_at <= ?1 AND (completed <> 0 OR listened_ms >= 30000))
                  + (SELECT COUNT(*) FROM favorites WHERE created_at <= ?1)",
            params![until_ms],
            |r| r.get(0),
        )?;
        Ok(count.unsigned_abs())
    }

    /// Последние `limit` избранных, добавленных не позже `until_ms`, сначала новые.
    pub fn mix_favorites(&self, until_ms: i64, limit: u32) -> Result<Vec<RecordingId>> {
        let mut stmt = self.conn.prepare(
            "SELECT recording_id FROM favorites WHERE created_at <= ?1
             ORDER BY created_at DESC, recording_id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![until_ms, i64::from(limit)], |r| Ok(RecordingId(r.get(0)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Записи по id (удалённых в ответе нет), порядок — по id.
    pub fn mix_tracks(&self, ids: &[RecordingId]) -> Result<Vec<MixTrackRow>> {
        let mut out = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(ID_CHUNK) {
            // Только целые числа: подстановка в `IN (...)` безопасна.
            let mut stmt = self.conn.prepare(&format!("{SELECT} WHERE r.id IN ({}) ORDER BY r.id", id_list(chunk)))?;
            for row in stmt.query_map(params![PROVIDER_OPENED], row_to_mix_track)? {
                out.push(row?);
            }
        }
        Ok(out)
    }

    /// Треки фонотеки, у которых исполнитель начинается с `artist_norm` (нормализованное имя): и сам
    /// исполнитель, и «он feat. кто-то». Лишние совпадения («Кино» → «Кинопробы») отсеивает ядро.
    pub fn mix_artist_tracks(&self, artist_norm: &str, limit: u32) -> Result<Vec<MixTrackRow>> {
        let mut stmt = self.conn.prepare(&format!(
            "{SELECT} WHERE r.artist_norm >= ?2 AND r.artist_norm < ?3 AND c.provider_id = 'local'
             ORDER BY r.artist_norm, r.id LIMIT ?4"
        ))?;
        let end = format!("{artist_norm}\u{10FFFF}");
        let rows = stmt.query_map(params![PROVIDER_OPENED, artist_norm, end, i64::from(limit)], row_to_mix_track)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Треки фонотеки, у которых тег жанра начинается с `genre`. Порядок «случайный», но от `seed`
    /// зависит однозначно: у одного дня всегда одна выборка.
    pub fn mix_genre_tracks(&self, genre: &str, seed: u32, limit: u32) -> Result<Vec<MixTrackRow>> {
        // Сначала id одним проходом по таблице, копии ищутся уже только для выбранных.
        let mut stmt = self.conn.prepare(
            "SELECT r.id FROM recordings r
             WHERE r.genre <> '' AND substr(r.genre, 1, length(?1)) = ?1 COLLATE NOCASE
               AND EXISTS (SELECT 1 FROM audio_candidates c WHERE c.recording_id = r.id AND c.provider_id = 'local')
             ORDER BY (r.id * 7919 + ?2) * 104729 % 1000003, r.id LIMIT ?3",
        )?;
        let ids = stmt
            .query_map(params![genre, i64::from(seed), i64::from(limit)], |r| Ok(RecordingId(r.get(0)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        self.mix_tracks(&ids)
    }

    /// Случайные треки фонотеки (только свои файлы).
    pub fn wave_library(&self, limit: u32) -> Result<Vec<MixTrackRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT recording_id FROM audio_candidates WHERE provider_id = 'local' ORDER BY RANDOM() LIMIT ?1",
        )?;
        let ids = stmt
            .query_map(params![i64::from(limit)], |r| Ok(RecordingId(r.get(0)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        self.mix_tracks(&ids)
    }
}

fn row_to_mix_track(r: &rusqlite::Row<'_>) -> rusqlite::Result<MixTrackRow> {
    let provider: Option<String> = r.get(9)?;
    Ok(MixTrackRow {
        recording_id: RecordingId(r.get(0)?),
        title: r.get(1)?,
        artist: r.get(2)?,
        album: r.get(3)?,
        genre: r.get(4)?,
        duration_ms: r.get::<_, Option<i64>>(5)?.and_then(|d| u32::try_from(d).ok()),
        cover_key: r.get::<_, Option<String>>(6)?.map(CoverKey),
        favorite_at_ms: r.get(7)?,
        candidate_id: r.get::<_, Option<i64>>(8)?.map(CandidateId),
        source: provider.filter(|p| p != "local" && p != PROVIDER_OPENED).and(r.get::<_, Option<String>>(10)?),
    })
}

#[cfg(test)]
mod tests {
    use core_model::ScannedTrack;

    use super::*;
    use crate::{NewRemoteCandidate, NewRemoteRecording};

    fn library(tracks: &[(&str, &str, &str)]) -> Db {
        let mut db = Db::open_in_memory().expect("база");
        db.add_root("/m").expect("папка");
        let scanned: Vec<ScannedTrack> = tracks
            .iter()
            .map(|(title, artist, genre)| ScannedTrack {
                path: format!("/m/{artist}-{title}.mp3"),
                title: (*title).into(),
                artist: (*artist).into(),
                genre: (*genre).into(),
                ..Default::default()
            })
            .collect();
        db.upsert_local_tracks("/m", &scanned).expect("фонотека");
        db
    }

    fn remote(db: &mut Db, title: &str, stream: bool) -> RecordingId {
        let rec = NewRemoteRecording {
            title: title.into(),
            artist: "Сеть".into(),
            album: String::new(),
            version_tag: String::new(),
            duration_ms: None,
            isrc: None,
            origin: "remote:test".into(),
        };
        let cand = NewRemoteCandidate {
            provider_key: "adapter:x/deezer".into(),
            provider_name: "Deezer".into(),
            external_id: title.into(),
            origin: "remote:test".into(),
            codec: None,
            bitrate_kbps: None,
            license_url: None,
            license_label: None,
            download_allowed: false,
            stream_allowed: stream,
            external_url: None,
        };
        db.promote_remote(None, Some(&rec), &[cand]).expect("запись").recording_id
    }

    #[test]
    fn listens_are_limited_by_time_and_count() {
        let db = library(&[("a", "X", "")]);
        let id = db.mix_artist_tracks("x", 10).expect("треки")[0].recording_id;
        for t in [100, 200, 300, 400] {
            db.append_history_full(id, None, t, 5_000, t == 300).expect("история");
        }
        let got: Vec<(i64, bool)> =
            db.mix_listens(350, 2).expect("история").iter().map(|l| (l.played_at_ms, l.completed)).collect();
        assert_eq!(got, [(300, true), (200, false)]);
    }

    #[test]
    fn tracks_tell_what_can_be_played() {
        let mut db = library(&[("a", "X", "")]);
        let local = db.mix_artist_tracks("x", 10).expect("треки")[0].recording_id;
        let net = remote(&mut db, "сетевой", true);
        let dead = remote(&mut db, "запрещён", false);
        let rows = db.mix_tracks(&[local, net, dead, RecordingId(999)]).expect("записи");
        assert_eq!(rows.len(), 3, "удалённой записи нет в ответе");
        assert!(rows[0].candidate_id.is_some() && rows[0].source.is_none());
        assert_eq!(rows[1].source.as_deref(), Some("Deezer"));
        assert!(rows[2].candidate_id.is_none());
    }

    #[test]
    fn artist_and_genre_selections() {
        let db = library(&[
            ("a", "Кино", "Rock"),
            ("b", "КИНО feat. Гость", "rock; Pop"),
            ("c", "Алиса", "Rock"),
            ("d", "Аквариум", "Jazz"),
        ]);
        assert_eq!(db.mix_artist_tracks("кино", 10).expect("исполнитель").len(), 2);
        assert_eq!(db.wave_library(2).expect("выборка").len(), 2);
        let genre = |seed| db.mix_genre_tracks("ROCK", seed, 10).expect("жанр");
        assert_eq!(genre(1).len(), 3);
        assert_eq!(genre(5), genre(5));
        assert_eq!(db.mix_genre_tracks("Rock", 1, 2).expect("жанр").len(), 2);
    }

    /// Планы запросов: выборки идут по индексам, а не полным проходом.
    #[test]
    fn selections_use_indexes() {
        let db = library(&[]);
        let plan = |sql: &str| -> String {
            let mut stmt = db.conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).expect("план");
            let rows = stmt.query_map([], |r| r.get::<_, String>(3)).expect("план");
            rows.map(|r| r.expect("строка")).collect::<Vec<_>>().join("\n")
        };
        let artist = plan(&format!("{SELECT} WHERE r.artist_norm >= 'a' AND r.artist_norm < 'b'").replace("?1", "'opened'"));
        assert!(artist.contains("SEARCH r USING INDEX idx_recordings_browse"), "{artist}");
        let history = plan("SELECT * FROM play_history WHERE played_at <= 5 ORDER BY played_at DESC LIMIT 5");
        assert!(history.contains("idx_history_played_at") && !history.contains("TEMP B-TREE"), "{history}");
    }
}
