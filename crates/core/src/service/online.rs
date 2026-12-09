//! Онлайн-страница исполнителя и релизы (`OnlineCommand`): сеть в рабочем потоке, треки —
//! временные записи поиска через сервис адаптера `deezer`.

use core_model::i18n::{tr};
use std::thread;

use core_model::*;
use providers::covers::CoverStore;

use super::{Core, Msg};
use crate::online::{ArtistFetch, ReleaseFetch, fetch_albums, fetch_artist, fetch_release};

/// Ключ `kv_settings` со списком сохранённых релизов (JSON).
const SAVED_RELEASES_KEY: &str = "online.saved_releases";

/// Сервис адаптера, через который играются треки каталога Deezer.
const DEEZER_SERVICE: &str = "deezer";

/// Ответ рабочего потока.
pub(super) enum OnlineMsg {
    Artist { query: String, result: Result<ArtistFetch, String> },
    Release { id: u64, result: Result<ReleaseFetch, String> },
    Albums { query: String, albums: Vec<OnlineAlbum> },
}

/// Сохранённый релиз в `kv_settings` (поля плоские, чтобы формат не зависел от контракта UI).
#[derive(serde::Serialize, serde::Deserialize)]
struct SavedRelease {
    id: u64,
    title: String,
    artist: String,
    kind: String,
    #[serde(default)]
    date: String,
    #[serde(default)]
    cover: Option<String>,
}

fn kind_code(k: ReleaseKind) -> &'static str {
    match k {
        ReleaseKind::Album => "album",
        ReleaseKind::Single => "single",
        ReleaseKind::Ep => "ep",
        ReleaseKind::Compilation => "compile",
    }
}

pub(super) fn parse_saved(json: &str) -> Vec<OnlineAlbum> {
    let list: Vec<SavedRelease> = serde_json::from_str(json).unwrap_or_default();
    list.into_iter()
        .map(|r| OnlineAlbum {
            release: OnlineRelease {
                id: r.id,
                title: r.title,
                kind: ReleaseKind::from_deezer(&r.kind),
                release_date: r.date,
                cover_key: r.cover.map(CoverKey),
            },
            artist: r.artist,
        })
        .collect()
}

pub(super) fn saved_json(list: &[OnlineAlbum]) -> String {
    let rows: Vec<SavedRelease> = list
        .iter()
        .map(|a| SavedRelease {
            id: a.release.id,
            title: a.release.title.clone(),
            artist: a.artist.clone(),
            kind: kind_code(a.release.kind).to_owned(),
            date: a.release.release_date.clone(),
            cover: a.release.cover_key.as_ref().map(|k| k.0.clone()),
        })
        .collect();
    serde_json::to_string(&rows).unwrap_or_else(|_| "[]".to_owned())
}

impl Core {
    /// Сохранённые релизы из `kv_settings`.
    pub(super) fn saved_releases(&self) -> Vec<OnlineAlbum> {
        self.db.get_setting(SAVED_RELEASES_KEY).ok().flatten().map(|j| parse_saved(&j)).unwrap_or_default()
    }

    pub(super) fn emit_saved_releases(&mut self) {
        let list = self.saved_releases();
        self.emit(CoreEvent::Online(OnlineEvent::SavedReleases(list)));
    }

    fn set_saved_releases(&mut self, list: Vec<OnlineAlbum>) {
        self.save_setting(SAVED_RELEASES_KEY, &saved_json(&list));
        self.emit(CoreEvent::Online(OnlineEvent::SavedReleases(list)));
    }

    pub(super) fn handle_online(&mut self, cmd: OnlineCommand) {
        // Сохранение релизов сеть не трогает.
        let cmd = match cmd {
            OnlineCommand::SaveRelease(album) => {
                let mut list = self.saved_releases();
                list.retain(|a| a.release.id != album.release.id);
                list.insert(0, album);
                return self.set_saved_releases(list);
            }
            OnlineCommand::ForgetRelease { release_id } => {
                let mut list = self.saved_releases();
                list.retain(|a| a.release.id != release_id);
                return self.set_saved_releases(list);
            }
            other => other,
        };
        if !self.online_metadata {
            let message = tr("Запросы в сеть выключены в настройках").to_owned();
            let event = match cmd {
                OnlineCommand::Artist { name } => OnlineEvent::ArtistFailed { query: name, message },
                OnlineCommand::OpenRelease { release_id } => OnlineEvent::ReleaseFailed { release_id, message },
                OnlineCommand::SearchAlbums { query } => OnlineEvent::Albums { query, albums: Vec::new() },
                OnlineCommand::SaveRelease(_) | OnlineCommand::ForgetRelease { .. } => return,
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
                OnlineCommand::SearchAlbums { query } => {
                    let albums = fetch_albums(&http, store.as_ref(), &memo, &query).unwrap_or_else(|e| {
                        log::info!("поиск альбомов: {e}");
                        Vec::new()
                    });
                    OnlineMsg::Albums { query, albums }
                }
                OnlineCommand::SaveRelease(_) | OnlineCommand::ForgetRelease { .. } => return,
            };
            let _ = tx.send(Msg::Online(msg));
        });
        if let Err(e) = spawned {
            log::warn!("поток онлайн-данных не запущен: {e}");
        }
    }

    /// Провайдер треков каталога: сервис `deezer` адаптера, если он установлен.
    pub(super) fn deezer_provider(&self) -> (ProviderId, String, bool) {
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
            OnlineMsg::Albums { query, albums } => OnlineEvent::Albums { query, albums },
        };
        self.emit(CoreEvent::Online(event));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_releases_round_trip() {
        let a = OnlineAlbum {
            release: OnlineRelease {
                id: 302127,
                title: "Discovery".into(),
                kind: ReleaseKind::Ep,
                release_date: "2001-03-07".into(),
                cover_key: Some(CoverKey("abc".into())),
            },
            artist: "Daft Punk".into(),
        };
        let json = saved_json(std::slice::from_ref(&a));
        assert_eq!(parse_saved(&json), vec![a]);
        assert!(parse_saved("не json").is_empty());
    }
}
