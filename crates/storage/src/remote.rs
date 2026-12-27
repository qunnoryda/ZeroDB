//! Удалённые кандидаты: добавление записи поиска в БД и чтение строк кандидатов.
//! Временные записи поиска живут в памяти ядра (`crates/core/src/remote_search.rs`); в БД они
//! попадают только при «продвижении» — постановке в очередь, в избранное или загрузке.

use std::collections::HashMap;

use core_model::{CandidateId, RecordingId};
use rusqlite::{OptionalExtension, params};

use crate::{Db, Result, StorageError, normalize, now_ms};

/// Новая запись фонотеки, созданная из удалённого результата.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRemoteRecording {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub version_tag: String,
    pub duration_ms: Option<u32>,
    pub isrc: Option<String>,
    /// Значение `recordings.metadata_origin`, например `remote:jamendo`.
    pub origin: String,
}

/// Удалённая копия записи (строка `audio_candidates` без локального файла).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRemoteCandidate {
    /// Ключ провайдера в БД: `opensubsonic:<server_id>`, `jamendo`, `internet_archive`, `audius`.
    pub provider_key: String,
    pub provider_name: String,
    /// Идентификатор у провайдера (`RemoteTrack.remote_id`). Пара (provider, external_id) уникальна.
    pub external_id: String,
    pub origin: String,
    pub codec: Option<String>,
    pub bitrate_kbps: Option<u32>,
    pub license_url: Option<String>,
    pub license_label: Option<String>,
    pub download_allowed: bool,
    pub stream_allowed: bool,
    pub external_url: Option<String>,
}

/// Итог продвижения: запись и кандидаты в порядке входа.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromotedRecording {
    pub recording_id: RecordingId,
    pub candidates: Vec<CandidateId>,
}

/// Строка `audio_candidates` с данными для деталей и resolve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateRow {
    pub candidate_id: CandidateId,
    pub recording_id: RecordingId,
    /// Ключ провайдера в БД (`local` для локальных файлов).
    pub provider_key: String,
    pub provider_name: String,
    pub external_id: String,
    pub codec: Option<String>,
    pub bitrate_kbps: Option<u32>,
    pub license_url: Option<String>,
    pub license_label: Option<String>,
    pub download_allowed: bool,
    pub stream_allowed: bool,
    pub external_url: Option<String>,
    /// Путь локального файла (только для `local`).
    pub local_path: Option<String>,
    /// Частота дискретизации, если известна (после проверки загруженного файла).
    pub sample_rate_hz: Option<u32>,
}

const CANDIDATE_SELECT: &str = "SELECT c.id, c.recording_id, c.provider_id, c.provider_display_name, c.external_id,
        c.codec, c.bitrate_kbps, c.license_url, c.license_label, c.download_allowed, c.stream_allowed,
        c.external_url, lf.abs_path, c.sample_rate_hz
     FROM audio_candidates c LEFT JOIN local_files lf ON lf.candidate_id = c.id";

impl Db {
    /// Сохраняет удалённую запись и её кандидатов одной транзакцией («продвижение»).
    ///
    /// - `target = Some(id)`: кандидаты добавляются к существующей записи `id` (например, к локальной).
    /// - `target = None`: запись создаётся из `recording`, если ни один кандидат ещё не известен БД;
    ///   если кандидат (provider, external_id) уже есть, берётся его запись (дедупликация).
    ///
    /// Кандидат, уже сохранённый ранее (тот же provider + external_id), не дублируется: возвращается
    /// его `CandidateId`. Порядок результата совпадает с порядком `candidates`.
    pub fn promote_remote(
        &mut self,
        target: Option<RecordingId>,
        recording: Option<&NewRemoteRecording>,
        candidates: &[NewRemoteCandidate],
    ) -> Result<PromotedRecording> {
        let tx = self.conn.transaction()?;
        let mut existing: Vec<Option<(i64, i64)>> = Vec::with_capacity(candidates.len());
        for c in candidates {
            let found = tx
                .query_row(
                    "SELECT id, recording_id FROM audio_candidates WHERE provider_id = ?1 AND external_id = ?2",
                    params![c.provider_key, c.external_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            existing.push(found);
        }
        let rid = if let Some(t) = target {
            t.0
        } else if let Some(&(_, r)) = existing.iter().flatten().next() {
            r
        } else {
            let rec = recording
                .ok_or_else(|| StorageError::Invalid("нет данных записи для продвижения".into()))?;
            insert_recording(&tx, rec)?
        };
        let mut ids = Vec::with_capacity(candidates.len());
        for (c, found) in candidates.iter().zip(existing) {
            let id = match found {
                Some((id, _)) => id,
                None => insert_candidate(&tx, rid, c)?,
            };
            ids.push(CandidateId(id));
        }
        tx.commit()?;
        Ok(PromotedRecording { recording_id: RecordingId(rid), candidates: ids })
    }

    /// Строка кандидата по id (локального или удалённого).
    pub fn candidate_row(&self, id: CandidateId) -> Result<Option<CandidateRow>> {
        let sql = format!("{CANDIDATE_SELECT} WHERE c.id = ?1");
        Ok(self.conn.query_row(&sql, params![id.0], row_to_candidate).optional()?)
    }

    /// Сохранённый кандидат провайдера по его внешнему id и запись, к которой он привязан.
    pub fn candidate_by_external(&self, provider_key: &str, external_id: &str) -> Result<Option<(CandidateId, RecordingId)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, recording_id FROM audio_candidates WHERE provider_id = ?1 AND external_id = ?2",
                params![provider_key, external_id],
                |r| Ok((CandidateId(r.get(0)?), RecordingId(r.get(1)?))),
            )
            .optional()?)
    }

    /// Кандидаты по списку id одной пачкой (строки очереди). Отсутствующих в ответе нет.
    pub fn candidate_rows_by_ids(&self, ids: &[CandidateId]) -> Result<HashMap<CandidateId, CandidateRow>> {
        let mut out = HashMap::with_capacity(ids.len());
        for chunk in ids.chunks(crate::ID_CHUNK) {
            // Только целые числа: подстановка в `IN (...)` безопасна.
            let list = chunk.iter().map(|c| c.0.to_string()).collect::<Vec<_>>().join(",");
            let sql = format!("{CANDIDATE_SELECT} WHERE c.id IN ({list})");
            let mut stmt = self.conn.prepare(&sql)?;
            for row in stmt.query_map([], row_to_candidate)? {
                let row = row?;
                out.insert(row.candidate_id, row);
            }
        }
        Ok(out)
    }

    /// Все кандидаты записи, по возрастанию id.
    pub fn candidate_rows_for_recording(&self, id: RecordingId) -> Result<Vec<CandidateRow>> {
        let sql = format!("{CANDIDATE_SELECT} WHERE c.recording_id = ?1 ORDER BY c.id");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![id.0], row_to_candidate)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

/// Название источника и можно ли скачивать — для копии, о которой известны только провайдер и id
/// (синхронизация с телефона, резервная копия). Слушать такую копию можно всегда: окончательно решает
/// сам источник, когда отдаёт адрес. Скачивание — как у того же источника в поиске: SoundCloud только
/// слушают, у Audius и Internet Archive оно зависит от лицензии, а её здесь нет.
/// Те же значения — в миграции 14.
pub(crate) fn provider_defaults(provider_id: &str) -> (&str, bool) {
    match provider_id {
        "jamendo" => ("Jamendo", true),
        "audius" => ("Audius", false),
        "internet_archive" => ("Internet Archive", false),
        _ if provider_id.starts_with("adapter:") => match provider_id.rsplit('/').next().unwrap_or_default() {
            "youtube" => ("YouTube", true),
            "ytmusic" => ("YouTube Music", true),
            "soundcloud" => ("SoundCloud", false),
            "deezer" => ("Deezer", true),
            "spotify" => ("Spotify", true),
            _ => (provider_id, true),
        },
        _ => (provider_id, true),
    }
}

/// Страница трека, если её адрес однозначно следует из id.
pub(crate) fn track_page(provider_id: &str, external_id: &str) -> Option<String> {
    if !provider_id.starts_with("adapter:") {
        return None;
    }
    match provider_id.rsplit('/').next()? {
        "youtube" => Some(format!("https://www.youtube.com/watch?v={external_id}")),
        "ytmusic" => Some(format!("https://music.youtube.com/watch?v={external_id}")),
        "soundcloud" if external_id.starts_with("https://soundcloud.com/") => Some(external_id.to_owned()),
        "deezer" => Some(format!("https://www.deezer.com/track/{external_id}")),
        _ => None,
    }
}

fn insert_recording(tx: &rusqlite::Transaction<'_>, rec: &NewRemoteRecording) -> Result<i64> {
    let now = now_ms();
    tx.execute(
        "INSERT INTO recordings (title, title_norm, artist_display, artist_norm, album_title, version_tag,
            duration_ms, isrc, metadata_origin, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
        params![
            rec.title,
            normalize(&rec.title),
            rec.artist,
            normalize(&rec.artist),
            rec.album,
            rec.version_tag,
            rec.duration_ms.map(i64::from),
            rec.isrc,
            rec.origin,
            now,
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

fn insert_candidate(tx: &rusqlite::Transaction<'_>, rid: i64, c: &NewRemoteCandidate) -> Result<i64> {
    tx.execute(
        "INSERT INTO audio_candidates (recording_id, provider_id, provider_display_name, external_id,
            metadata_origin, codec, bitrate_kbps, license_label, license_url, download_allowed,
            stream_allowed, external_url)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            rid,
            c.provider_key,
            c.provider_name,
            c.external_id,
            c.origin,
            c.codec,
            c.bitrate_kbps.map(i64::from),
            c.license_label,
            c.license_url,
            i64::from(c.download_allowed),
            i64::from(c.stream_allowed),
            c.external_url,
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

fn row_to_candidate(r: &rusqlite::Row<'_>) -> rusqlite::Result<CandidateRow> {
    let bitrate: Option<i64> = r.get(6)?;
    Ok(CandidateRow {
        candidate_id: CandidateId(r.get(0)?),
        recording_id: RecordingId(r.get(1)?),
        provider_key: r.get(2)?,
        provider_name: r.get(3)?,
        external_id: r.get(4)?,
        codec: r.get(5)?,
        bitrate_kbps: bitrate.and_then(|b| u32::try_from(b).ok()),
        license_url: r.get(7)?,
        license_label: r.get(8)?,
        download_allowed: r.get::<_, i64>(9)? != 0,
        stream_allowed: r.get::<_, i64>(10)? != 0,
        external_url: r.get(11)?,
        local_path: r.get(12)?,
        sample_rate_hz: r.get::<_, Option<i64>>(13)?.and_then(|hz| u32::try_from(hz).ok()),
    })
}
