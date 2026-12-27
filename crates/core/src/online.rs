//! Онлайн-данные исполнителя и релизов из публичного API Deezer (без ключа).
//!
//! Сеть и загрузка обложек идут в рабочем потоке ([`fetch_artist`], [`fetch_release`]); результат
//! возвращается ядру. Ядро превращает треки во временные записи поиска (`RemoteSearch::register_tracks`),
//! чтобы их можно было играть через сервис адаптера `deezer` (звук — с YouTube).

use core_model::i18n::{tr, trf};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use core_model::{CoverKey, OnlineAlbum, OnlinePlaylist, OnlineRelease, ReleaseKind};
use metadata::{Deezer, DzAlbum, DzPlaylist, DzTrack, Http, YtTrack};
use providers::covers::CoverStore;
use sources::{Actions, License, ProviderKind, RemoteTrack};

/// Альбомов в выдаче поиска.
pub const ALBUM_SEARCH_LIMIT: u32 = 12;
/// Популярных треков на странице исполнителя.
pub const TOP_LIMIT: u32 = 10;
/// Публичных плейлистов в выдаче поиска.
pub const PLAYLIST_SEARCH_LIMIT: u32 = 12;
/// Адаптер, через который импортируются плейлисты Deezer.
const DEEZER_ADAPTER: &str = "zerodb-ytdlp";
/// Потоков загрузки обложек.
const COVER_THREADS: usize = 6;

/// URL обложки → ключ в хранилище (общий для всех запросов, чтобы не качать повторно).
pub type CoverMemo = Arc<Mutex<HashMap<String, CoverKey>>>;

/// Исполнитель из сети, до регистрации треков в поиске.
#[derive(Debug)]
pub struct ArtistFetch {
    pub query: String,
    pub name: String,
    pub picture_key: Option<CoverKey>,
    pub fans: Option<u64>,
    pub top: Vec<RemoteTrack>,
    pub releases: Vec<OnlineRelease>,
    pub album_count: u32,
    pub track_count: Option<u32>,
    /// Скачанные обложки (URL → ключ) для треков: ядро подставляет их во временные записи.
    pub covers: Vec<(String, CoverKey)>,
}

/// Число треков дискографии: сумма `nb_tracks` по релизам без повторов (название и тип). Если хотя бы
/// у одного релиза числа нет — `None`.
pub fn discography_tracks(albums: &[DzAlbum]) -> Option<u32> {
    let mut seen = HashSet::new();
    let mut total: u32 = 0;
    for a in albums {
        if !seen.insert((a.record_type.as_str(), norm(&a.title))) {
            continue;
        }
        total = total.checked_add(a.nb_tracks?)?;
    }
    Some(total)
}

/// Наибольшее число релизов, у которых досчитываются треки (по запросу на релиз).
const COUNT_RELEASES_MAX: usize = 80;

/// Число треков по релизам дискографии: в списке альбомов исполнителя Deezer его не отдаёт, поэтому
/// спрашиваем каждый релиз. `None` — сеть не ответила или релизов слишком много.
pub fn fetch_discography_tracks(http: &Http, release_ids: &[u64]) -> Option<u32> {
    if release_ids.len() > COUNT_RELEASES_MAX {
        return None;
    }
    let dz = Deezer::new(http.clone());
    let mut total: u32 = 0;
    for id in release_ids {
        let detail = dz.album(*id).ok()??;
        let n = detail.album.nb_tracks.unwrap_or(detail.tracks.len() as u32);
        total = total.checked_add(n)?;
    }
    Some(total)
}

#[derive(Debug)]
pub struct ReleaseFetch {
    pub release: OnlineRelease,
    pub artist: String,
    pub tracks: Vec<RemoteTrack>,
    pub covers: Vec<(String, CoverKey)>,
}

fn norm(s: &str) -> String {
    s.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Первый исполнитель с тем же именем (без учёта регистра); иначе первый в выдаче.
pub fn pick_artist<'a>(name: &str, found: &'a [metadata::DzArtist]) -> Option<&'a metadata::DzArtist> {
    let want = norm(name);
    found.iter().find(|a| norm(&a.name) == want).or(found.first())
}

/// Релизы: новые сначала, повторы (одинаковые название и тип — например, explicit и clean) убраны.
pub fn releases_from(albums: Vec<DzAlbum>) -> Vec<(OnlineRelease, Option<String>)> {
    let mut out: Vec<(OnlineRelease, Option<String>)> = Vec::new();
    let mut sorted = albums;
    sorted.sort_by(|a, b| b.release_date.cmp(&a.release_date));
    for a in sorted {
        let kind = ReleaseKind::from_deezer(&a.record_type);
        if out.iter().any(|(r, _)| r.kind == kind && norm(&r.title) == norm(&a.title)) {
            continue;
        }
        // 250 px хватает плитке (256): страница открывается быстрее, чем с 500 px
        let url = a.cover_medium.clone().or(a.cover_big.clone()).or(a.cover_xl.clone());
        out.push((
            OnlineRelease { id: a.id, title: a.title, kind, release_date: a.release_date, cover_key: None },
            url,
        ));
    }
    out
}

/// Трек Deezer → `RemoteTrack` сервиса адаптера `deezer` (id — id трека в Deezer).
pub fn remote_track(t: &DzTrack) -> RemoteTrack {
    RemoteTrack {
        provider: ProviderKind::External,
        remote_id: t.id.to_string(),
        title: t.title.clone(),
        artist: t.artist.clone(),
        album: t.album_title.clone().filter(|a| !a.trim().is_empty()),
        duration_ms: (t.duration_s > 0).then(|| u64::from(t.duration_s) * 1000),
        isrc: t.isrc.clone(),
        // та же 250 px, что у плиток релизов (одна загрузка на альбом); обогащение потом найдёт крупнее
        cover_url: t.cover_medium.clone().or(t.cover_big.clone()).or(t.cover_xl.clone()),
        format: None,
        bitrate_kbps: None,
        license: License::default(),
        actions: Actions { stream: true, download: true, open_source_page: true },
        page_url: Some(format!("https://www.deezer.com/track/{}", t.id)),
    }
}

/// Чей предел частоты тратит обложка: серверы Google к Deezer не относятся.
fn cover_service(url: &str) -> metadata::Service {
    let google = ["googleusercontent.com/", "ytimg.com/", "ggpht.com/"].iter().any(|h| url.contains(h));
    if google { metadata::Service::YtMusic } else { metadata::Service::Deezer }
}

/// Трек каталога, который можно сыграть через адаптер.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
#[serde(untagged)]
pub enum NetTrack {
    Deezer(DzTrack),
    YtMusic(YtTrack),
}

impl From<DzTrack> for NetTrack {
    fn from(t: DzTrack) -> Self {
        Self::Deezer(t)
    }
}

impl From<YtTrack> for NetTrack {
    fn from(t: YtTrack) -> Self {
        Self::YtMusic(t)
    }
}

impl NetTrack {
    pub fn title(&self) -> &str {
        match self {
            Self::Deezer(t) => &t.title,
            Self::YtMusic(t) => &t.title,
        }
    }

    pub fn artist(&self) -> &str {
        match self {
            Self::Deezer(t) => &t.artist,
            Self::YtMusic(t) => &t.artist,
        }
    }

    pub fn duration_ms(&self) -> Option<u64> {
        let s = match self {
            Self::Deezer(t) => t.duration_s,
            Self::YtMusic(t) => t.duration_s,
        };
        (s > 0).then(|| u64::from(s) * 1000)
    }

    pub fn remote(&self) -> RemoteTrack {
        let t = match self {
            Self::Deezer(t) => return remote_track(t),
            Self::YtMusic(t) => t,
        };
        RemoteTrack {
            provider: ProviderKind::External,
            remote_id: t.video_id.clone(),
            title: t.title.clone(),
            artist: t.artist.clone(),
            album: t.album.clone(),
            duration_ms: self.duration_ms(),
            isrc: None,
            cover_url: t.cover.clone(),
            format: None,
            bitrate_kbps: None,
            license: License::default(),
            actions: Actions { stream: true, download: true, open_source_page: true },
            page_url: Some(format!("https://music.youtube.com/watch?v={}", t.video_id)),
        }
    }
}

/// Скачивает обложки по URL параллельно; уже известные берёт из `memo`. Ошибки пропускаются.
pub(crate) fn fetch_covers(http: &Http, store: Option<&CoverStore>, memo: &CoverMemo, urls: Vec<String>) -> HashMap<String, CoverKey> {
    let mut out = HashMap::new();
    let mut todo = Vec::new();
    {
        let known = memo.lock().unwrap_or_else(|e| e.into_inner());
        for u in urls {
            if out.contains_key(&u) || todo.contains(&u) {
                continue;
            }
            match known.get(&u) {
                Some(k) => {
                    out.insert(u, k.clone());
                }
                None => todo.push(u),
            }
        }
    }
    let Some(store) = store else { return out };
    let queue = Mutex::new(todo);
    let found = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..COVER_THREADS {
            s.spawn(|| {
                loop {
                    let Some(url) = queue.lock().unwrap_or_else(|e| e.into_inner()).pop() else { break };
                    let key = http
                        .get_image_as(cover_service(&url), &url)
                        .ok()
                        .flatten()
                        .and_then(|bytes| store.store(&bytes).ok())
                        .map(|(key, _)| key);
                    if let Some(key) = key {
                        found.lock().unwrap_or_else(|e| e.into_inner()).push((url, key));
                    }
                }
            });
        }
    });
    let found = found.into_inner().unwrap_or_default();
    let mut known = memo.lock().unwrap_or_else(|e| e.into_inner());
    for (u, k) in found {
        known.insert(u.clone(), k.clone());
        out.insert(u, k);
    }
    out
}

fn err_text(e: impl std::fmt::Display) -> String {
    trf("Deezer не ответил: {}", &[&e])
}

/// Исполнитель по имени: фото, популярные треки, релизы и их обложки.
pub fn fetch_artist(http: &Http, store: Option<&CoverStore>, memo: &CoverMemo, query: &str) -> Result<ArtistFetch, String> {
    let dz = Deezer::new(http.clone());
    let found = dz.search_artist(query).map_err(err_text)?;
    let artist = pick_artist(query, &found).ok_or_else(|| tr("Исполнителя нет в каталоге Deezer").to_owned())?.clone();
    let top = dz.artist_top(artist.id, TOP_LIMIT).map_err(err_text)?;
    let albums = dz.artist_albums(artist.id).map_err(err_text)?;
    let track_count = discography_tracks(&albums);
    let releases = releases_from(albums);
    let album_count = releases.iter().filter(|(r, _)| r.kind == ReleaseKind::Album).count() as u32;
    let top: Vec<RemoteTrack> = top.iter().map(remote_track).collect();

    let picture_url = artist.picture_xl.clone().or(artist.picture_big.clone());
    let mut urls: Vec<String> = picture_url.iter().cloned().collect();
    urls.extend(top.iter().filter_map(|t| t.cover_url.clone()));
    urls.extend(releases.iter().filter_map(|(_, u)| u.clone()));
    let covers = fetch_covers(http, store, memo, urls);

    let releases = releases
        .into_iter()
        .map(|(mut r, url)| {
            r.cover_key = url.and_then(|u| covers.get(&u).cloned());
            r
        })
        .collect();
    let track_covers =
        top.iter().filter_map(|t| t.cover_url.as_ref()).filter_map(|u| covers.get(u).map(|k| (u.clone(), k.clone()))).collect();
    Ok(ArtistFetch {
        query: query.to_owned(),
        name: artist.name,
        picture_key: picture_url.and_then(|u| covers.get(&u).cloned()),
        fans: artist.nb_fan,
        top,
        releases,
        album_count,
        track_count,
        covers: track_covers,
    })
}

/// Релиз с треклистом и обложкой.
pub fn fetch_release(http: &Http, store: Option<&CoverStore>, memo: &CoverMemo, id: u64) -> Result<ReleaseFetch, String> {
    let dz = Deezer::new(http.clone());
    let detail = dz.album(id).map_err(err_text)?.ok_or_else(|| tr("Релиз не найден").to_owned())?;
    let (mut release, url) = releases_from(vec![detail.album.clone()]).pop().ok_or_else(|| tr("Релиз не найден").to_owned())?;
    let tracks: Vec<RemoteTrack> = detail.tracks.iter().map(remote_track).collect();
    let covers = fetch_covers(http, store, memo, url.iter().cloned().collect());
    release.cover_key = url.as_ref().and_then(|u| covers.get(u).cloned());
    let covers = tracks
        .iter()
        .filter_map(|t| t.cover_url.as_ref())
        .filter_map(|u| covers.get(u).map(|k| (u.clone(), k.clone())))
        .collect();
    Ok(ReleaseFetch { release, artist: detail.artist, tracks, covers })
}

/// Альбомы каталога по запросу поиска (с обложками). Синглы в выдаче остаются: Deezer сам решает,
/// что релевантно; повторы (explicit/clean) убираются так же, как на странице исполнителя.
pub fn fetch_albums(http: &Http, store: Option<&CoverStore>, memo: &CoverMemo, query: &str) -> Result<Vec<OnlineAlbum>, String> {
    let dz = Deezer::new(http.clone());
    let hits = dz.search_album(query, ALBUM_SEARCH_LIMIT).map_err(err_text)?;
    let mut out: Vec<(OnlineAlbum, Option<String>)> = Vec::new();
    for (album, artist) in hits {
        let Some((release, url)) = releases_from(vec![album]).pop() else { continue };
        let dup = out.iter().any(|(a, _)| {
            a.release.kind == release.kind && norm(&a.release.title) == norm(&release.title) && norm(&a.artist) == norm(&artist)
        });
        if !dup {
            out.push((OnlineAlbum { release, artist }, url));
        }
    }
    let covers = fetch_covers(http, store, memo, out.iter().filter_map(|(_, u)| u.clone()).collect());
    Ok(out
        .into_iter()
        .map(|(mut a, url)| {
            a.release.cover_key = url.and_then(|u| covers.get(&u).cloned());
            a
        })
        .collect())
}

/// Публичные плейлисты Deezer по запросу поиска. Обложки качаются так же, как у альбомов.
pub fn fetch_playlists(http: &Http, store: Option<&CoverStore>, memo: &CoverMemo, query: &str) -> Result<Vec<OnlinePlaylist>, String> {
    let dz = Deezer::new(http.clone());
    let found = dz.search_playlist(query, PLAYLIST_SEARCH_LIMIT).map_err(err_text)?;
    Ok(playlists_from(found, |urls| fetch_covers(http, store, memo, urls)))
}

/// Плейлисты выдачи: без повторов по id; обложка — средняя (плитка 144 px), иначе крупнее.
/// Загрузку обложек передаём снаружи, чтобы разбор можно было проверить без сети.
fn playlists_from(found: Vec<DzPlaylist>, covers: impl FnOnce(Vec<String>) -> HashMap<String, CoverKey>) -> Vec<OnlinePlaylist> {
    let mut seen = HashSet::new();
    let items: Vec<(DzPlaylist, Option<String>)> = found
        .into_iter()
        .filter(|p| seen.insert(p.id))
        .map(|p| {
            let url = p.cover_medium.clone().or(p.cover_big.clone()).or(p.cover_xl.clone());
            (p, url)
        })
        .collect();
    let map = covers(items.iter().filter_map(|(_, u)| u.clone()).collect());
    items
        .into_iter()
        .map(|(p, url)| OnlinePlaylist {
            adapter_id: DEEZER_ADAPTER.to_owned(),
            service: "deezer".to_owned(),
            url: format!("https://www.deezer.com/playlist/{}", p.id),
            title: p.title,
            owner: p.owner,
            track_count: p.nb_tracks,
            cover_key: url.and_then(|u| map.get(&u).cloned()),
        })
        .collect()
}

/// Плейлисты, найденные сервисом адаптера (`adapter.search_playlists`): без повторов по ссылке,
/// обложки качаются так же, как у Deezer.
pub fn adapter_playlists(
    http: &Http,
    store: Option<&CoverStore>,
    memo: &CoverMemo,
    adapter_id: &str,
    service: &str,
    found: Vec<adapter_host::AdapterPlaylist>,
) -> Vec<OnlinePlaylist> {
    adapter_playlists_from(adapter_id, service, found, |urls| fetch_covers(http, store, memo, urls))
}

fn adapter_playlists_from(
    adapter_id: &str,
    service: &str,
    found: Vec<adapter_host::AdapterPlaylist>,
    covers: impl FnOnce(Vec<String>) -> HashMap<String, CoverKey>,
) -> Vec<OnlinePlaylist> {
    let mut seen = HashSet::new();
    let items: Vec<adapter_host::AdapterPlaylist> =
        found.into_iter().filter(|p| !p.url.trim().is_empty() && seen.insert(p.url.clone())).collect();
    let map = covers(items.iter().filter_map(|p| p.cover.clone()).collect());
    items
        .into_iter()
        .map(|p| OnlinePlaylist {
            adapter_id: adapter_id.to_owned(),
            service: service.to_owned(),
            cover_key: p.cover.and_then(|u| map.get(&u).cloned()),
            url: p.url,
            title: p.title,
            owner: p.owner,
            track_count: p.track_count,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use metadata::DzArtist;

    #[test]
    fn playlists_keep_order_drop_repeats_and_take_cover_by_url() {
        let pl = |id: u64, title: &str, cover: Option<&str>| DzPlaylist {
            id,
            title: title.into(),
            owner: "Deezer".into(),
            nb_tracks: Some(40),
            cover_medium: cover.map(str::to_owned),
            cover_big: None,
            cover_xl: None,
        };
        let found = vec![pl(1, "Lofi", Some("c1")), pl(2, "Jazz", None), pl(1, "Lofi", Some("c1"))];
        let out = playlists_from(found, |urls| {
            assert_eq!(urls, vec!["c1".to_string()], "без обложки ссылку не качаем");
            HashMap::from([("c1".to_string(), CoverKey("k1".into()))])
        });
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].url, "https://www.deezer.com/playlist/1");
        assert_eq!(out[0].service, "deezer");
        assert_eq!(out[0].cover_key, Some(CoverKey("k1".into())));
        assert_eq!(out[1].cover_key, None);
    }

    #[test]
    fn adapter_playlists_drop_repeats_and_empty_links() {
        let pl = |url: &str, cover: Option<&str>| adapter_host::AdapterPlaylist {
            url: url.into(),
            title: format!("t {url}"),
            owner: "o".into(),
            track_count: Some(3),
            cover: cover.map(str::to_owned),
        };
        let found = vec![pl("u1", Some("c1")), pl("", None), pl("u2", None), pl("u1", Some("c1"))];
        let out = adapter_playlists_from("zerodb-ytdlp", "youtube", found, |urls| {
            assert_eq!(urls, vec!["c1".to_string()]);
            HashMap::from([("c1".to_string(), CoverKey("k1".into()))])
        });
        assert_eq!(out.iter().map(|p| p.url.as_str()).collect::<Vec<_>>(), ["u1", "u2"]);
        assert_eq!(out[0].service, "youtube");
        assert_eq!(out[0].cover_key, Some(CoverKey("k1".into())));
    }

    fn artist(id: u64, name: &str) -> DzArtist {
        DzArtist { id, name: name.into(), picture_big: None, picture_xl: None, nb_fan: None, nb_album: None }
    }

    fn album(id: u64, title: &str, kind: &str, date: &str) -> DzAlbum {
        DzAlbum {
            id,
            title: title.into(),
            record_type: kind.into(),
            release_date: date.into(),
            nb_tracks: None,
            cover_medium: Some(format!("c{id}")),
            cover_big: None,
            cover_xl: None,
        }
    }

    #[test]
    fn discography_tracks_skips_editions_and_needs_every_count() {
        let with = |id: u64, title: &str, kind: &str, n: Option<u32>| DzAlbum { nb_tracks: n, ..album(id, title, kind, "2001-01-01") };
        let full = [with(1, "A", "album", Some(10)), with(2, "A", "album", Some(10)), with(3, "B", "single", Some(2))];
        assert_eq!(discography_tracks(&full), Some(12), "явный и чистый вариант одного альбома считаются один раз");
        let partial = [with(1, "A", "album", Some(10)), with(2, "B", "album", None)];
        assert_eq!(discography_tracks(&partial), None);
        assert_eq!(discography_tracks(&[]), Some(0));
    }

    #[test]
    fn picks_exact_name_first() {
        let found = [artist(1, "Kino Tribute"), artist(2, "кино"), artist(3, "Кино")];
        assert_eq!(pick_artist("Кино", &found).unwrap().id, 2);
        assert_eq!(pick_artist("Unknown", &found).unwrap().id, 1);
        assert!(pick_artist("x", &[]).is_none());
    }

    #[test]
    fn releases_newest_first_without_duplicates() {
        let r = releases_from(vec![
            album(1, "Discovery", "album", "2001-03-07"),
            album(2, "Random Access Memories", "album", "2013-05-17"),
            album(3, "Discovery", "album", "2001-03-07"),
            album(4, "Get Lucky", "single", "2013-04-19"),
        ]);
        let ids: Vec<u64> = r.iter().map(|(x, _)| x.id).collect();
        assert_eq!(ids, [2, 4, 1]);
        assert_eq!(r[1].0.kind, ReleaseKind::Single);
        assert_eq!(r[0].0.year(), "2013");
        assert_eq!(r[0].1.as_deref(), Some("c2"));
    }

    #[test]
    fn deezer_track_becomes_downloadable_remote_track() {
        let t = DzTrack {
            id: 3135556,
            title: "Harder".into(),
            artist: "Daft Punk".into(),
            album_title: Some("Discovery".into()),
            duration_s: 224,
            isrc: Some("GBDUW0000059".into()),
            cover_small: None,
            cover_medium: Some("m".into()),
            cover_big: Some("b".into()),
            cover_xl: None,
        };
        let r = remote_track(&t);
        assert_eq!(r.remote_id, "3135556");
        assert_eq!(r.duration_ms, Some(224_000));
        assert_eq!(r.cover_url.as_deref(), Some("m"));
        assert!(r.actions.download && r.actions.stream);
    }
}
