//! Онлайн-страница исполнителя и релизы (`OnlineCommand`): сеть в рабочем потоке, треки —
//! временные записи поиска через сервис адаптера `deezer`.

use core_model::i18n::{tr};
use std::thread;

use core_model::*;
use providers::covers::CoverStore;

use super::{Core, Msg};
use crate::online::{NetTrack, 
    ArtistFetch, ReleaseFetch, fetch_albums, fetch_artist, fetch_discography_tracks, fetch_playlists, fetch_release, adapter_playlists, PLAYLIST_SEARCH_LIMIT,
};

/// Ключ `kv_settings` со списком сохранённых релизов (JSON).
const SAVED_RELEASES_KEY: &str = "online.saved_releases";

/// Сервис адаптера, через который играются треки каталога Deezer.
const DEEZER_SERVICE: &str = "deezer";
const YTMUSIC_SERVICE: &str = "ytmusic";

/// Ответ рабочего потока.
pub(super) enum OnlineMsg {
    Artist { query: String, result: Result<ArtistFetch, String> },
    Release { id: u64, result: Result<ReleaseFetch, String> },
    Albums { query: String, albums: Vec<OnlineAlbum> },
    Playlists { query: String, playlists: Vec<OnlinePlaylist> },
    /// Треки дискографии досчитаны (после `Artist`).
    ArtistTracks { query: String, album_count: u32, track_count: u32 },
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

/// `uid` сохранённого альбома для синхронизации.
fn release_uid(id: u64) -> String {
    format!("deezer:{id}")
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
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
        // Что добавили и что убрали здесь — для синхронизации (по одному альбому).
        let old = self.saved_releases();
        let now = now_ms();
        for a in &list {
            if !old.iter().any(|o| o.release.id == a.release.id) {
                self.record_saved_release(a, false, now);
            }
        }
        for o in &old {
            if !list.iter().any(|a| a.release.id == o.release.id) {
                self.record_saved_release(o, true, now);
            }
        }
        self.save_setting(SAVED_RELEASES_KEY, &saved_json(&list));
        self.emit(CoreEvent::Online(OnlineEvent::SavedReleases(list)));
    }

    fn record_saved_release(&self, album: &OnlineAlbum, deleted: bool, at: i64) {
        let data = saved_json(std::slice::from_ref(album));
        let one = data.trim_start_matches('[').trim_end_matches(']');
        if let Err(e) = self.db.sync_record_saved_release(&release_uid(album.release.id), one, deleted, at) {
            log::warn!("сохранённый альбом не отмечен для синхронизации: {e}");
        }
    }

    /// Альбомы, сохранённые до синхронизации: отмечаются временем 1 — уйдут при первой синхронизации,
    /// но уступят любому настоящему изменению на другом устройстве.
    pub(super) fn seed_saved_release_sync(&self) {
        let known: Vec<String> = self.db.sync_saved_releases().unwrap_or_default().into_iter().map(|r| r.uid).collect();
        for a in self.saved_releases() {
            if !known.contains(&release_uid(a.release.id)) {
                self.record_saved_release(&a, false, 1);
            }
        }
    }

    /// Альбомы с других устройств: добавленные — в начало списка, убранные — из списка.
    pub(super) fn apply_synced_releases(&mut self, changes: Vec<crate::sync::SavedChange>) {
        let mut list = self.saved_releases();
        for c in changes {
            let Some(id) = c.uid.strip_prefix("deezer:").and_then(|v| v.parse::<u64>().ok()) else { continue };
            if c.deleted {
                list.retain(|a| a.release.id != id);
            } else if !list.iter().any(|a| a.release.id == id)
                && let Some(album) = parse_saved(&format!("[{}]", c.data)).into_iter().next()
            {
                list.insert(0, album);
            }
        }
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
                OnlineCommand::SearchPlaylists { query } => OnlineEvent::Playlists { query, playlists: Vec::new() },
                OnlineCommand::SaveRelease(_) | OnlineCommand::ForgetRelease { .. } => return,
            };
            return self.emit(CoreEvent::Online(event));
        }
        let (http, memo, tx, dir) = (self.online_http.clone(), self.online_memo.clone(), self.self_tx.clone(), self.covers_dir.clone());
        // Плейлисты ищут ещё и сервисы адаптеров (YouTube…): каждый в своём потоке, ответ — своим событием.
        if let OnlineCommand::SearchPlaylists { query } = &cmd {
            for (adapter_id, service, adapter) in self.adapters.playlist_search_targets() {
                let (http, memo, tx, dir, query) = (http.clone(), memo.clone(), tx.clone(), dir.clone(), query.clone());
                let spawned = thread::Builder::new().name("adapter-playlists".into()).spawn(move || {
                    let found = adapter.search_playlists(&service, &query, PLAYLIST_SEARCH_LIMIT as usize).unwrap_or_else(|e| {
                        log::info!("поиск плейлистов {service}: {e}");
                        Vec::new()
                    });
                    let store = CoverStore::new(&dir).ok();
                    let playlists = adapter_playlists(&http, store.as_ref(), &memo, &adapter_id, &service, found);
                    let _ = tx.send(Msg::Online(OnlineMsg::Playlists { query, playlists }));
                });
                if let Err(e) = spawned {
                    log::warn!("поток поиска плейлистов не запущен: {e}");
                }
            }
        }
        let spawned = thread::Builder::new().name("online-artist".into()).spawn(move || {
            let store = CoverStore::new(&dir).ok();
            let msg = match cmd {
                OnlineCommand::Artist { name } => {
                    let result = fetch_artist(&http, store.as_ref(), &memo, &name);
                    // Страница открывается сразу; треки дискографии досчитываются следом.
                    let follow = match &result {
                        Ok(a) if a.track_count.is_none() => {
                            Some((a.album_count, a.releases.iter().map(|r| r.id).collect::<Vec<_>>()))
                        }
                        _ => None,
                    };
                    let _ = tx.send(Msg::Online(OnlineMsg::Artist { query: name.clone(), result }));
                    let Some((album_count, ids)) = follow else { return };
                    let Some(track_count) = fetch_discography_tracks(&http, &ids) else { return };
                    OnlineMsg::ArtistTracks { query: name, album_count, track_count }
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
                OnlineCommand::SearchPlaylists { query } => {
                    let playlists = fetch_playlists(&http, store.as_ref(), &memo, &query).unwrap_or_else(|e| {
                        log::info!("поиск плейлистов: {e}");
                        Vec::new()
                    });
                    OnlineMsg::Playlists { query, playlists }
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
        self.catalog_provider(DEEZER_SERVICE, "Deezer")
    }

    /// Провайдер треков радио песни: сервис `ytmusic` того же адаптера.
    pub(super) fn ytmusic_provider(&self) -> (ProviderId, String, bool) {
        self.catalog_provider(YTMUSIC_SERVICE, "YouTube Music")
    }

    /// Через кого играет трек каталога.
    pub(super) fn net_provider(&self, t: &NetTrack) -> (ProviderId, String, bool) {
        match t {
            NetTrack::Deezer(_) => self.deezer_provider(),
            NetTrack::YtMusic(_) => self.ytmusic_provider(),
        }
    }

    fn catalog_provider(&self, service: &str, title: &str) -> (ProviderId, String, bool) {
        match self.remote.adapter_service(service) {
            Some((pid, name)) => (pid, name, true),
            // Без адаптера строки всё равно показываем, но слушать их нельзя (UI выключает кнопки).
            None => (adapter_provider_id("zerodb-ytdlp", service), title.to_owned(), false),
        }
    }

    pub(super) fn finish_online(&mut self, msg: OnlineMsg) {
        let event = match msg {
            OnlineMsg::Artist { query, result: Err(message) } => OnlineEvent::ArtistFailed { query, message },
            OnlineMsg::Artist { result: Ok(a), .. } => {
                let (pid, name, playable) = self.deezer_provider();
                let top = self.remote.register_tracks(&self.db, a.top, &pid, &name, a.covers);
                // Счётчики каталога — в кеш (список исполнителей считает только коллекцию, без каталога).
                if let Err(e) = self.db.store_artist_online_counts(&a.query, a.album_count, a.track_count) {
                    log::warn!("счётчики исполнителя не сохранены: {e}");
                }
                OnlineEvent::Artist(ArtistOnline {
                    query: a.query,
                    name: a.name,
                    picture_key: a.picture_key,
                    fans: a.fans,
                    top,
                    releases: a.releases,
                    album_count: a.album_count,
                    track_count: a.track_count,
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
            OnlineMsg::Playlists { query, playlists } => OnlineEvent::Playlists { query, playlists },
            OnlineMsg::ArtistTracks { query, album_count, track_count } => {
                if let Err(e) = self.db.store_artist_online_counts(&query, album_count, Some(track_count)) {
                    log::warn!("счётчики исполнителя не сохранены: {e}");
                }
                OnlineEvent::ArtistTracks { query, track_count }
            }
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
