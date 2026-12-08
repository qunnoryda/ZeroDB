//! Онлайн-страница исполнителя и релизы (`OnlineCommand`): сеть в рабочем потоке, треки —
//! временные записи поиска через сервис адаптера `deezer`.

use std::thread;

use core_model::*;
use providers::covers::CoverStore;

use super::{Core, Msg};
use crate::online::{ArtistFetch, ReleaseFetch, fetch_artist, fetch_release};

/// Сервис адаптера, через который играются треки каталога Deezer.
const DEEZER_SERVICE: &str = "deezer";

/// Ответ рабочего потока.
pub(super) enum OnlineMsg {
    Artist { query: String, result: Result<ArtistFetch, String> },
    Release { id: u64, result: Result<ReleaseFetch, String> },
}

impl Core {
    pub(super) fn handle_online(&mut self, cmd: OnlineCommand) {
        if !self.online_metadata {
            let message = "Запросы в сеть выключены в настройках".to_owned();
            let event = match cmd {
                OnlineCommand::Artist { name } => OnlineEvent::ArtistFailed { query: name, message },
                OnlineCommand::OpenRelease { release_id } => OnlineEvent::ReleaseFailed { release_id, message },
            };
            return self.emit(CoreEvent::Online(event));
        }
        let (http, memo, tx, dir) = (self.online_http.clone(), self.online_memo.clone(), self.self_tx.clone(), self.covers_dir.clone());
        let spawned = thread::Builder::new().name("online-artist".into()).spawn(move || {
            let store = CoverStore::new(&dir).ok();
            let msg = match cmd {
                OnlineCommand::Artist { name } => {
                    let result = fetch_artist(&http, store.as_ref(), &memo, &name);
                    OnlineMsg::Artist { query: name, result }
                }
                OnlineCommand::OpenRelease { release_id } => {
                    let result = fetch_release(&http, store.as_ref(), &memo, release_id);
                    OnlineMsg::Release { id: release_id, result }
                }
            };
            let _ = tx.send(Msg::Online(msg));
        });
        if let Err(e) = spawned {
            log::warn!("поток онлайн-данных не запущен: {e}");
        }
    }

    /// Провайдер треков каталога: сервис `deezer` адаптера, если он установлен.
    fn deezer_provider(&self) -> (ProviderId, String, bool) {
        match self.remote.adapter_service(DEEZER_SERVICE) {
            Some((pid, name)) => (pid, name, true),
            // Без адаптера строки всё равно показываем, но слушать их нельзя (UI выключает кнопки).
            None => (adapter_provider_id("zerodb-ytdlp", DEEZER_SERVICE), "Deezer".to_owned(), false),
        }
    }

    pub(super) fn finish_online(&mut self, msg: OnlineMsg) {
        let event = match msg {
            OnlineMsg::Artist { query, result: Err(message) } => OnlineEvent::ArtistFailed { query, message },
            OnlineMsg::Artist { result: Ok(a), .. } => {
                let (pid, name, playable) = self.deezer_provider();
                let top = self.remote.register_tracks(&self.db, a.top, &pid, &name, a.covers);
                OnlineEvent::Artist(ArtistOnline {
                    query: a.query,
                    name: a.name,
                    picture_key: a.picture_key,
                    fans: a.fans,
                    top,
                    releases: a.releases,
                    playable,
                })
            }
            OnlineMsg::Release { id, result: Err(message) } => OnlineEvent::ReleaseFailed { release_id: id, message },
            OnlineMsg::Release { result: Ok(r), .. } => {
                let (pid, name, playable) = self.deezer_provider();
                let tracks = self.remote.register_tracks(&self.db, r.tracks, &pid, &name, r.covers);
                OnlineEvent::Release(OnlineReleaseDetail { release: r.release, artist: r.artist, tracks, playable })
            }
        };
        self.emit(CoreEvent::Online(event));
    }
}
