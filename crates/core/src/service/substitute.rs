//! Загрузка трека из источника, который разрешает только слушать (SoundCloud): та же запись
//! ищется по названию, исполнителю и длительности в других источниках, найденная копия
//! прикрепляется к записи и скачивается вместо исходной.

use core_model::i18n::{tr, trf};
use std::thread;

use core_model::*;

use super::{Core, Msg};
use crate::substitute::{Substitute, find_substitute};

/// Ответ рабочего потока поиска замены.
pub(super) struct SubstituteMsg {
    recording: RecordingId,
    original: CandidateId,
    pin: bool,
    /// Загрузка из «Скачать всё» в плейлисте.
    bulk: bool,
    found: Option<Substitute>,
}

impl Core {
    /// Удалённая копия, которую источник не разрешает скачивать (но разрешает слушать).
    pub(super) fn download_forbidden(&self, candidate: CandidateId) -> bool {
        matches!(
            self.db.candidate_row(candidate),
            Ok(Some(row)) if row.provider_key != "local" && !row.download_allowed && row.stream_allowed
        )
    }

    /// Качает вместо `original` другую копию записи: уже известную, а если её нет — найденную
    /// поиском в других источниках (в рабочем потоке). `false` — поиск не запустить.
    pub(super) fn download_via_substitute(&mut self, recording: RecordingId, original: CandidateId, pin: bool, bulk: bool) -> bool {
        // У записи уже есть копия, которую можно скачать.
        let known = self.db.candidate_rows_for_recording(recording).ok().and_then(|rows| {
            rows.into_iter()
                .find(|r| {
                    r.candidate_id != original
                        && r.provider_key != "local"
                        && r.download_allowed
                        && self.remote.source_enabled(&r.provider_key)
                })
                .map(|r| r.candidate_id)
        });
        if let Some(candidate) = known {
            self.start_substitute_download(recording, original, candidate, pin, bulk);
            return true;
        }
        if !self.substituting.insert(original) {
            return true;
        }
        let Some(row) = self.db.candidate_row(original).ok().flatten() else {
            self.substituting.remove(&original);
            return false;
        };
        let Some(meta) = self.db.recording_meta(recording).ok().flatten() else {
            self.substituting.remove(&original);
            return false;
        };
        let sources = self.remote.substitute_sources(&row.provider_key);
        if sources.is_empty() {
            self.substituting.remove(&original);
            if !bulk {
                self.error(trf("{} не разрешает скачивание, а других источников для поиска нет", &[&row.provider_name]));
            }
            return false;
        }
        let tx = self.self_tx.clone();
        let spawned = thread::Builder::new().name("download-substitute".into()).spawn(move || {
            let found = find_substitute(&sources, &meta.title, &meta.artist, meta.duration_ms);
            let _ = tx.send(Msg::Substitute(SubstituteMsg { recording, original, pin, bulk, found }));
        });
        if let Err(e) = spawned {
            log::warn!("поиск замены не запущен: {e}");
            self.substituting.remove(&original);
            return false;
        }
        true
    }

    pub(super) fn finish_substitute(&mut self, msg: SubstituteMsg) {
        let SubstituteMsg { recording, original, pin, bulk, found } = msg;
        self.substituting.remove(&original);
        // «Скачать всё» отменили, пока шёл поиск.
        if bulk && !self.playlist_download_wants(original) {
            return;
        }
        let Some(sub) = found else {
            if bulk {
                self.playlist_download_progress(&[], &[original]);
            } else {
                self.error(tr("Источник не разрешает скачивание, а в других источниках этот трек не нашёлся"));
            }
            return;
        };
        let provider = sub.provider_name.clone();
        match self.remote.attach_remote(&mut self.db, recording, sub.track, sub.provider_id, sub.provider_name) {
            Ok(candidate) => {
                log::info!("замена для загрузки {original:?}: {candidate:?} из {provider}");
                self.start_substitute_download(recording, original, candidate, pin, bulk);
            }
            Err(e) => {
                log::warn!("замена не сохранена: {e}");
                if bulk {
                    self.playlist_download_progress(&[], &[original]);
                } else {
                    self.error(trf("Копия из другого источника не сохранена: {}", &[&e]));
                }
            }
        }
    }

    /// Загрузка копии-замены; в «Скачать всё» плейлист ждёт теперь её, а не исходную копию.
    fn start_substitute_download(&mut self, recording: RecordingId, original: CandidateId, candidate: CandidateId, pin: bool, bulk: bool) {
        if !bulk {
            self.start_download(candidate, pin);
            return;
        }
        if let Some(d) = self.playlists.download.as_mut()
            && d.waiting.remove(&original)
        {
            d.waiting.insert(candidate);
        }
        if self.db.local_path_for_candidate(candidate).ok().flatten().is_some() || self.downloads.is_cached(candidate) {
            self.pin_candidate(candidate, true);
            self.playlist_download_progress(&[candidate], &[]);
            return;
        }
        if !self.queue_pinned_download(candidate, recording) {
            self.playlist_download_progress(&[], &[candidate]);
        }
    }
}
