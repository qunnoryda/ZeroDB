//! Единый поиск, временные записи, продвижение в БД и настройки источников.
//! Сети нет: фейковые источники (`sources::Source`) отвечают из памяти, секреты — в `MemoryCredentials`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use core_model::*;
use metadata::deezer::DzTrack;
use metadata::genius::GeniusSong;
use metadata::itunes::ItTrack;
use metadata::musicbrainz::MbRecording;
use phono_core::enrich::{LyricsQuery, LyricsSummary, MetadataSource};
use phono_core::{
    BuildOutcome, CoreConfig, CoreHandle, CredentialStore, DownloadDeps, MemoryCredentials, PlayerPort,
    SourceBuilder, SourcesConfig, SourcesOptions, spawn_with_sources,
};
use sources::{Actions, DownloadSpec, License, ProviderKind, RemoteTrack, Source, SourceError};
use storage::Db;

type Events = Arc<Mutex<Vec<CoreEvent>>>;

const TIMEOUT: Duration = Duration::from_secs(8);
const SECRET: &str = "PW-s3cret-XYZ-123";

// ------------------------------------------------------------------ фейки

/// Фейковый источник: возвращает свои треки, может задерживать ответ по подстроке запроса или падать.
struct FakeSource {
    kind: ProviderKind,
    tracks: Vec<RemoteTrack>,
    delays: Vec<(&'static str, Duration)>,
    fail: bool,
}

impl FakeSource {
    fn arc(kind: ProviderKind, tracks: Vec<RemoteTrack>) -> Arc<dyn Source> {
        Arc::new(Self { kind, tracks, delays: Vec::new(), fail: false })
    }
    fn delayed(kind: ProviderKind, tracks: Vec<RemoteTrack>, delays: Vec<(&'static str, Duration)>) -> Arc<dyn Source> {
        Arc::new(Self { kind, tracks, delays, fail: false })
    }
    fn failing(kind: ProviderKind) -> Arc<dyn Source> {
        Arc::new(Self { kind, tracks: Vec::new(), delays: Vec::new(), fail: true })
    }
}

fn spec() -> DownloadSpec {
    DownloadSpec {
        url: "https://files.example.test/track.mp3".into(),
        headers: Vec::new(),
        ext: "mp3".into(),
        expected_size: None,
        supports_range: false,
        layout: Default::default(),
    }
}

impl Source for FakeSource {
    fn kind(&self) -> ProviderKind {
        self.kind
    }
    fn search(&self, query: &str, limit: usize) -> sources::Result<Vec<RemoteTrack>> {
        for (needle, delay) in &self.delays {
            if query.contains(needle) {
                thread::sleep(*delay);
            }
        }
        if self.fail {
            return Err(SourceError::Unavailable { provider: self.kind, reason: "тест".into() });
        }
        Ok(self.tracks.iter().take(limit).cloned().collect())
    }
    fn resolve_stream(&self, _t: &RemoteTrack) -> sources::Result<DownloadSpec> {
        Ok(spec())
    }
    fn resolve_download(&self, _t: &RemoteTrack) -> sources::Result<DownloadSpec> {
        Ok(spec())
    }
}

/// Построитель с фейками: строит только те, что включены в настройках (как боевой построитель).
struct FakeBuilder {
    fakes: HashMap<ProviderId, Arc<dyn Source>>,
}

impl SourceBuilder for FakeBuilder {
    fn build(&self, cfg: &SourcesConfig, creds: &dyn CredentialStore) -> Vec<BuildOutcome> {
        self.fakes
            .iter()
            .filter(|(pid, _)| match pid {
                ProviderId::OpenSubsonic { server_id } => {
                    cfg.subsonic.iter().any(|s| &s.server_id == server_id && s.enabled)
                        && creds.get(&format!("subsonic:{server_id}")).ok().flatten().is_some()
                }
                ProviderId::Jamendo => cfg.jamendo_active(),
                ProviderId::InternetArchive => cfg.internet_archive_enabled,
                ProviderId::Audius => cfg.audius_enabled,
                _ => false,
            })
            .map(|(pid, source)| (pid.clone(), Ok(source.clone())))
            .collect()
    }
}

/// Пустой источник метаданных: сеть не используется.
struct NullSource;

impl MetadataSource for NullSource {
    fn lyrics(&self, _: &LyricsQuery) -> anyhow::Result<Option<LyricsSummary>> {
        Ok(None)
    }
    fn mb_search(&self, _: &str, _: &str, _: Option<u64>) -> anyhow::Result<Vec<MbRecording>> {
        Ok(Vec::new())
    }
    fn caa_front(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(None)
    }
    fn dz_by_isrc(&self, _: &str) -> anyhow::Result<Option<DzTrack>> {
        Ok(None)
    }
    fn dz_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<DzTrack>> {
        Ok(Vec::new())
    }
    fn itunes_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<ItTrack>> {
        Ok(Vec::new())
    }
    fn genius_search(&self, _: &str, _: &str) -> anyhow::Result<Vec<GeniusSong>> {
        Ok(Vec::new())
    }
    fn genius_lyrics(&self, _: &str) -> anyhow::Result<Option<String>> {
        Ok(None)
    }
    fn download(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(None)
    }
}

struct NullPlayer;

impl PlayerPort for NullPlayer {
    fn open(&mut self, _: &Path) -> anyhow::Result<u64> {
        Ok(1)
    }
    fn play(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn pause(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn stop(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn seek(&mut self, _: u64) -> anyhow::Result<()> {
        Ok(())
    }
    fn set_volume(&mut self, _: f32) {}
    fn set_muted(&mut self, _: bool) {}
}

// ------------------------------------------------------------------ обвязка

struct Harness {
    core: CoreHandle,
    events: Events,
    creds: Arc<MemoryCredentials>,
    db_path: PathBuf,
    _dir: tempfile::TempDir,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.core.send(UiCommand::Shutdown);
    }
}

fn start(fakes: Vec<(ProviderId, Arc<dyn Source>)>, search_timeout: Duration) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("data").join("lib.db");
    let config = CoreConfig { db_path: db_path.clone(), covers_dir: dir.path().join("covers") };
    let events: Events = Arc::default();
    let sink_events = events.clone();
    let creds = Arc::new(MemoryCredentials::default());
    let options = SourcesOptions {
        credentials: creds.clone(),
        builder: Arc::new(FakeBuilder { fakes: fakes.into_iter().collect() }),
        search_timeout,
        sync_api: None,
        mix_catalog: None,
    };
    let (core, join) = spawn_with_sources(
        config,
        Box::new(NullPlayer),
        Box::new(move |e| sink_events.lock().unwrap().push(e)),
        Box::new(NullSource),
        DownloadDeps::system(),
        options,
    )
    .unwrap();
    drop(join);
    Harness { core, events, creds, db_path, _dir: dir }
}

/// Добавляет локальные записи. Корень регистрируется после старта ядра, поэтому скан не запускается.
fn add_local(h: &Harness, tracks: &[(&str, &str, u32)]) {
    let root = "/library-test";
    let mut db = Db::open(&h.db_path).unwrap();
    db.add_root(root).unwrap();
    let scanned: Vec<ScannedTrack> = tracks
        .iter()
        .enumerate()
        .map(|(i, (title, artist, duration))| ScannedTrack {
            path: format!("{root}/{i}-{title}.mp3"),
            size_bytes: 1000,
            mtime_ms: 1,
            title: (*title).into(),
            artist: (*artist).into(),
            album: "Local Album".into(),
            duration_ms: Some(*duration),
            codec: Some("mp3".into()),
            ..Default::default()
        })
        .collect();
    db.upsert_local_tracks(root, &scanned).unwrap();
}

fn wait_for<T>(events: &Events, what: &str, mut pick: impl FnMut(&CoreEvent) -> Option<T>) -> T {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(v) = events.lock().unwrap().iter().find_map(|e| pick(e)) {
            return v;
        }
        assert!(Instant::now() < deadline, "не дождались: {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// Как `wait_for`, но смотрит только на события, пришедшие после позиции `from`.
fn wait_after<T>(events: &Events, from: usize, what: &str, mut pick: impl FnMut(&CoreEvent) -> Option<T>) -> T {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(v) = events.lock().unwrap().iter().skip(from).find_map(|e| pick(e)) {
            return v;
        }
        assert!(Instant::now() < deadline, "не дождались: {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

#[derive(Clone, Debug)]
struct Batch {
    request: u64,
    provider: ProviderId,
    done: bool,
    rows: Vec<SearchRecordingRow>,
    warning: Option<SearchSourceWarning>,
}

fn batches(events: &Events) -> Vec<Batch> {
    events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            CoreEvent::SearchBatch { request_id, provider_id, all_providers_done, rows, warning, .. } => Some(Batch {
                request: request_id.0,
                provider: provider_id.clone(),
                done: *all_providers_done,
                rows: rows.clone(),
                warning: warning.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// Ждёт пачку с `all_providers_done` для запроса `request`.
fn wait_done(events: &Events, request: u64) {
    wait_for(events, "итоговая пачка поиска", |e| match e {
        CoreEvent::SearchBatch { request_id, all_providers_done: true, .. } if request_id.0 == request => Some(()),
        _ => None,
    });
}

fn search(h: &Harness, request: u64, query: &str, provider_filter: Option<ProviderId>, local_only: bool) {
    h.core.send(UiCommand::StartSearch {
        request_id: SearchRequestId(request),
        query: query.into(),
        provider_filter,
        local_only,
    });
}

fn remote(kind: ProviderKind, id: &str, title: &str, artist: &str, duration_ms: u64) -> RemoteTrack {
    RemoteTrack {
        provider: kind,
        remote_id: id.into(),
        title: title.into(),
        artist: artist.into(),
        album: Some("Remote Album".into()),
        duration_ms: Some(duration_ms),
        isrc: None,
        cover_url: None,
        format: Some("mp3".into()),
        bitrate_kbps: Some(320),
        license: License {
            url: Some("https://creativecommons.org/licenses/by/4.0/".into()),
            name: Some("CC BY 4.0".into()),
            attribution: None,
        },
        actions: Actions { stream: true, download: true, open_source_page: true },
        page_url: Some(format!("https://jamendo.example.test/track/{id}")),
    }
}

fn enable_jamendo(h: &Harness) {
    h.core.send(UiCommand::Sources(SourcesCommand::SetJamendoClientId { client_id: "test-client".into() }));
    wait_for(&h.events, "Jamendo готов", |e| match e {
        CoreEvent::SourcesState { sources } => sources
            .iter()
            .any(|s| s.provider_id == ProviderId::Jamendo && s.status == SourceStatus::Ok)
            .then_some(()),
        _ => None,
    });
}

// ------------------------------------------------------------------ тесты поиска

#[test]
fn local_results_come_first_then_remote_batches() {
    let jamendo = FakeSource::arc(
        ProviderKind::Jamendo,
        vec![remote(ProviderKind::Jamendo, "j1", "Yesterday", "Other Band", 200_000)],
    );
    let h = start(vec![(ProviderId::Jamendo, jamendo)], TIMEOUT);
    enable_jamendo(&h);
    add_local(&h, &[("Yesterday", "The Beatles", 125_000)]);

    search(&h, 1, "yesterday", None, false);
    wait_done(&h.events, 1);

    let got = batches(&h.events);
    let local_at = got.iter().position(|b| b.provider == ProviderId::LocalLibrary).unwrap();
    let remote_at = got.iter().position(|b| b.provider == ProviderId::Jamendo).unwrap();
    assert!(local_at < remote_at, "локальная выдача должна прийти раньше удалённой");
    assert!(!got[local_at].done, "пока ждём Jamendo, локальная пачка не итоговая");
    assert_eq!(got[local_at].rows.len(), 1);
    assert!(got[local_at].rows[0].recording_id.0 > 0);
    let remote_batch = &got[remote_at];
    assert!(remote_batch.done);
    assert!(remote_batch.warning.is_none());
    assert_eq!(remote_batch.rows.len(), 1);
    assert!(remote_batch.rows[0].recording_id.0 < 0, "неизвестная локально запись — временная");
    assert_eq!(remote_batch.rows[0].badge, AvailabilityBadge::Downloadable);
}

#[test]
fn stale_request_results_are_dropped() {
    let track = remote(ProviderKind::Jamendo, "s1", "Song", "Band", 180_000);
    let jamendo = FakeSource::delayed(ProviderKind::Jamendo, vec![track], vec![("slow", Duration::from_millis(600))]);
    let h = start(vec![(ProviderId::Jamendo, jamendo)], TIMEOUT);
    enable_jamendo(&h);

    search(&h, 1, "slow", Some(ProviderId::Jamendo), false);
    search(&h, 2, "fast", Some(ProviderId::Jamendo), false);
    wait_done(&h.events, 2);
    thread::sleep(Duration::from_millis(900));

    let stale = batches(&h.events)
        .into_iter()
        .filter(|b| b.request == 1 && b.provider == ProviderId::Jamendo)
        .count();
    assert_eq!(stale, 0, "ответ устаревшего запроса не должен попасть в выдачу");
}

#[test]
fn slow_source_gives_timeout_warning() {
    let track = remote(ProviderKind::Jamendo, "h1", "Hang", "Band", 180_000);
    let jamendo = FakeSource::delayed(ProviderKind::Jamendo, vec![track], vec![("hang", Duration::from_millis(1500))]);
    let h = start(vec![(ProviderId::Jamendo, jamendo)], Duration::from_millis(200));
    enable_jamendo(&h);

    search(&h, 7, "hang", Some(ProviderId::Jamendo), false);
    wait_done(&h.events, 7);

    let got = batches(&h.events);
    let jam = got.iter().find(|b| b.request == 7 && b.provider == ProviderId::Jamendo).unwrap();
    let warning = jam.warning.as_ref().expect("таймаут должен дать предупреждение");
    assert_eq!(warning.reason_code, ReasonCode::NetworkTimeout);
    assert_eq!(warning.provider_id, ProviderId::Jamendo);
    assert!(jam.rows.is_empty());
}

#[test]
fn failing_source_gives_warning_and_other_results_survive() {
    let audius = FakeSource::failing(ProviderKind::Audius);
    let jamendo = FakeSource::arc(
        ProviderKind::Jamendo,
        vec![remote(ProviderKind::Jamendo, "f1", "Works", "Band", 180_000)],
    );
    let h = start(vec![(ProviderId::Jamendo, jamendo), (ProviderId::Audius, audius)], TIMEOUT);
    enable_jamendo(&h);

    search(&h, 3, "works", None, false);
    wait_done(&h.events, 3);

    let got = batches(&h.events);
    let audius_batch = got.iter().find(|b| b.request == 3 && b.provider == ProviderId::Audius).unwrap();
    assert_eq!(audius_batch.warning.as_ref().unwrap().reason_code, ReasonCode::NetworkError);
    let jam = got.iter().find(|b| b.request == 3 && b.provider == ProviderId::Jamendo).unwrap();
    assert_eq!(jam.rows.len(), 1);
    assert!(jam.warning.is_none());
}

#[test]
fn copies_of_one_song_are_grouped_and_live_stays_separate() {
    let jamendo = FakeSource::arc(
        ProviderKind::Jamendo,
        vec![
            remote(ProviderKind::Jamendo, "g1", "Hey Jude", "The Beatles", 431_000),
            remote(ProviderKind::Jamendo, "g2", "Hey Jude (Live)", "The Beatles", 431_000),
        ],
    );
    let h = start(vec![(ProviderId::Jamendo, jamendo)], TIMEOUT);
    enable_jamendo(&h);
    add_local(&h, &[("Hey Jude", "The Beatles", 431_000)]);

    search(&h, 4, "hey", None, false);
    wait_done(&h.events, 4);

    let got = batches(&h.events);
    let local_id = got
        .iter()
        .find(|b| b.request == 4 && b.provider == ProviderId::LocalLibrary)
        .unwrap()
        .rows[0]
        .recording_id;
    assert!(local_id.0 > 0);
    let jam = got.iter().find(|b| b.request == 4 && b.provider == ProviderId::Jamendo).unwrap();
    assert_eq!(jam.rows.len(), 2, "копия объединяется, Live — отдельная строка");

    let copy = jam.rows.iter().find(|r| r.recording_id == local_id).expect("копия сгруппирована с локальной");
    assert_eq!(copy.candidate_count, 2);
    assert_eq!(copy.preferred_candidate_id.map(|c| c.0 > 0), Some(true), "предпочтительна локальная копия");

    let live = jam.rows.iter().find(|r| r.recording_id != local_id).unwrap();
    assert!(live.recording_id.0 < 0);
    assert_eq!(live.candidate_count, 1);
    assert_eq!(live.version_tag, "Live");
}

#[test]
fn local_only_and_provider_filter_are_respected() {
    let jamendo = FakeSource::arc(
        ProviderKind::Jamendo,
        vec![remote(ProviderKind::Jamendo, "o1", "Filter Me", "Band", 180_000)],
    );
    let h = start(vec![(ProviderId::Jamendo, jamendo)], TIMEOUT);
    enable_jamendo(&h);

    search(&h, 5, "filter", None, true);
    wait_done(&h.events, 5);
    thread::sleep(Duration::from_millis(200));
    let only_local = batches(&h.events);
    assert!(only_local.iter().filter(|b| b.request == 5).all(|b| b.provider == ProviderId::LocalLibrary));

    search(&h, 6, "filter", Some(ProviderId::Jamendo), false);
    wait_done(&h.events, 6);
    let got = batches(&h.events);
    assert!(got.iter().filter(|b| b.request == 6).all(|b| b.provider == ProviderId::Jamendo));
}

// ------------------------------------------------------------------ продвижение и детали

#[test]
fn enqueue_promotes_transient_record_and_keeps_ids_resolvable() {
    let jamendo = FakeSource::arc(
        ProviderKind::Jamendo,
        vec![remote(ProviderKind::Jamendo, "unique-1", "Unique Tune", "Solo Artist", 200_000)],
    );
    let h = start(vec![(ProviderId::Jamendo, jamendo)], TIMEOUT);
    enable_jamendo(&h);

    search(&h, 8, "unique", None, false);
    wait_done(&h.events, 8);
    let row = batches(&h.events)
        .into_iter()
        .find(|b| b.request == 8 && b.provider == ProviderId::Jamendo)
        .unwrap()
        .rows
        .remove(0);
    let transient = row.recording_id;
    let candidate = row.preferred_candidate_id.unwrap();
    assert!(transient.0 < 0 && candidate.0 < 0);

    h.core.send(UiCommand::EnqueueRecording {
        recording_id: transient,
        candidate_id: Some(candidate),
        mode: EnqueueMode::AppendEnd,
    });
    let (persistent, mapped) = wait_for(&h.events, "RecordingPromoted", |e| match e {
        CoreEvent::RecordingPromoted { transient_recording_id, persistent_recording_id, candidate_id_map }
            if *transient_recording_id == transient =>
        {
            candidate_id_map.iter().find(|(from, _)| *from == candidate).map(|(_, to)| (*persistent_recording_id, *to))
        }
        _ => None,
    });
    assert!(persistent.0 > 0 && mapped.0 > 0);

    // Старые временные id продолжают работать и отдают постоянные данные.
    h.core.send(UiCommand::GetRecordingDetails { recording_id: transient });
    let candidates = wait_for(&h.events, "детали записи", |e| match e {
        CoreEvent::RecordingDetailsLoaded { recording_id, candidates, .. } if *recording_id == transient => {
            Some(candidates.clone())
        }
        _ => None,
    });
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].candidate_id, mapped);
    assert_eq!(candidates[0].provider_id, ProviderId::Jamendo);
    assert!(matches!(candidates[0].source_availability, SourceAvailability::Downloadable { .. }));
    assert!(candidates[0].allowed_actions.can_download_and_play);
    assert_eq!(candidates[0].external_url.as_deref(), Some("https://jamendo.example.test/track/unique-1"));

    // Продвижение не повторяется.
    h.core.send(UiCommand::GetCandidateDetails { candidate_id: candidate });
    wait_for(&h.events, "детали кандидата после продвижения", |e| match e {
        CoreEvent::CandidateDetailsLoaded { details } if details.candidate_id == mapped => Some(()),
        _ => None,
    });

    // В БД запись и кандидат сохранены с ключом провайдера.
    let db = Db::open(&h.db_path).unwrap();
    let stored = db.candidate_row(mapped).unwrap().expect("кандидат записан в БД");
    assert_eq!(stored.provider_key, "jamendo");
    assert_eq!(stored.external_id, "unique-1");
    assert_eq!(stored.recording_id, persistent);
    assert!(stored.download_allowed);
    assert_eq!(stored.license_url.as_deref(), Some("https://creativecommons.org/licenses/by/4.0/"));
}

// ------------------------------------------------------------------ настройки источников

#[test]
fn stream_only_track_can_play_but_not_download_or_pin() {
    let mut track = remote(ProviderKind::Jamendo, "listen-1", "Listen Only", "Quiet Artist", 180_000);
    track.actions = Actions { stream: true, download: false, open_source_page: true };
    let jamendo = FakeSource::arc(ProviderKind::Jamendo, vec![track]);
    let h = start(vec![(ProviderId::Jamendo, jamendo)], TIMEOUT);
    enable_jamendo(&h);

    search(&h, 9, "listen", None, false);
    wait_done(&h.events, 9);
    let row = batches(&h.events)
        .into_iter()
        .find(|b| b.request == 9 && b.provider == ProviderId::Jamendo)
        .unwrap()
        .rows
        .remove(0);
    assert_eq!(row.badge, AvailabilityBadge::Downloadable, "только слушать — всё равно играет");
    let candidate = row.preferred_candidate_id.expect("предпочтительная копия");

    h.core.send(UiCommand::GetCandidateDetails { candidate_id: candidate });
    let details = wait_for(&h.events, "детали копии «только слушать»", |e| match e {
        CoreEvent::CandidateDetailsLoaded { details } if details.candidate_id == candidate => Some(details.clone()),
        _ => None,
    });
    assert!(matches!(details.source_availability, SourceAvailability::StreamOnly { .. }));
    let a = details.allowed_actions;
    assert!(a.can_stream_and_play);
    assert!(!a.can_download_and_play && !a.can_pin_offline);

    // После продвижения флаги восстанавливаются из БД.
    h.core.send(UiCommand::EnqueueRecording {
        recording_id: row.recording_id,
        candidate_id: Some(candidate),
        mode: EnqueueMode::AppendEnd,
    });
    let mapped = wait_for(&h.events, "RecordingPromoted", |e| match e {
        CoreEvent::RecordingPromoted { candidate_id_map, .. } => {
            candidate_id_map.iter().find(|(from, _)| *from == candidate).map(|(_, to)| *to)
        }
        _ => None,
    });
    h.core.send(UiCommand::GetCandidateDetails { candidate_id: mapped });
    let stored = wait_for(&h.events, "детали сохранённой копии", |e| match e {
        CoreEvent::CandidateDetailsLoaded { details } if details.candidate_id == mapped => Some(details.clone()),
        _ => None,
    });
    assert!(matches!(stored.source_availability, SourceAvailability::StreamOnly { .. }));
    assert!(stored.allowed_actions.can_stream_and_play && !stored.allowed_actions.can_pin_offline);
}

#[test]
fn subsonic_form_is_tested_without_saving() {
    let h = start(Vec::new(), TIMEOUT);
    let form = |password: Option<&str>, base_url: &str| {
        UiCommand::Sources(SourcesCommand::TestSubsonicForm {
            server_id: None,
            base_url: base_url.into(),
            username: "tester".into(),
            password: password.map(Into::into),
        })
    };
    let results = |h: &Harness| -> Vec<Result<(), String>> {
        h.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                CoreEvent::SubsonicFormTested { result } => Some(result.clone()),
                _ => None,
            })
            .collect()
    };

    // Нет пароля и нет сохранённого сервера.
    h.core.send(form(None, "http://127.0.0.1:9"));
    wait_for(&h.events, "ответ без пароля", |e| match e {
        CoreEvent::SubsonicFormTested { result: Err(m) } if m.contains("пароль") => Some(()),
        _ => None,
    });

    // Закрытый локальный порт: соединения нет, ошибка без адреса и пароля.
    h.core.send(form(Some("form-secret-123"), "http://127.0.0.1:9"));
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while results(&h).len() < 2 {
        assert!(std::time::Instant::now() < deadline, "нет ответа по закрытому порту");
        thread::sleep(Duration::from_millis(20));
    }
    let second = results(&h).remove(1);
    let message = second.expect_err("соединения быть не должно");
    assert!(!message.contains("127.0.0.1") && !message.contains("form-secret-123"), "{message}");

    // Ничего не сохранено: серверов Subsonic в состоянии нет.
    let db = Db::open(&h.db_path).unwrap();
    assert!(db.get_setting("sources.subsonic").unwrap().is_none_or(|v| !v.contains("127.0.0.1")));
}

#[test]
fn network_result_can_be_favorited() {
    let jamendo = FakeSource::arc(
        ProviderKind::Jamendo,
        vec![remote(ProviderKind::Jamendo, "fav-1", "Loved Tune", "Fan", 200_000)],
    );
    let h = start(vec![(ProviderId::Jamendo, jamendo)], TIMEOUT);
    enable_jamendo(&h);
    search(&h, 31, "loved", None, false);
    wait_done(&h.events, 31);
    let row = batches(&h.events).into_iter().find(|b| b.request == 31 && b.provider == ProviderId::Jamendo).unwrap().rows.remove(0);

    h.core.send(UiCommand::Library(LibraryCommand::SetFavorite { recording_id: row.recording_id, favorite: true }));
    let persistent = wait_for(&h.events, "RecordingPromoted", |e| match e {
        CoreEvent::RecordingPromoted { transient_recording_id, persistent_recording_id, .. }
            if *transient_recording_id == row.recording_id => Some(*persistent_recording_id),
        _ => None,
    });
    let favs = wait_for(&h.events, "избранное с сетевой записью", |e| match e {
        CoreEvent::Library(LibraryEvent::Favorites { rows }) if rows.iter().any(|r| r.recording_id == persistent) => {
            Some(rows.clone())
        }
        _ => None,
    });
    let fav = favs.iter().find(|r| r.recording_id == persistent).unwrap();
    assert_eq!(fav.title, "Loved Tune");
    assert!(fav.is_favorite);

    // В новой выдаче сохранённая запись уже с сердечком.
    search(&h, 32, "loved", None, false);
    wait_done(&h.events, 32);
    let again = batches(&h.events).into_iter().find(|b| b.request == 32 && b.provider == ProviderId::Jamendo).unwrap().rows;
    assert!(again[0].is_favorite);
}

#[test]
fn repeated_search_reuses_saved_copy() {
    let jamendo = FakeSource::arc(
        ProviderKind::Jamendo,
        vec![remote(ProviderKind::Jamendo, "saved-1", "Saved Tune", "Keeper", 200_000)],
    );
    let h = start(vec![(ProviderId::Jamendo, jamendo)], TIMEOUT);
    enable_jamendo(&h);

    search(&h, 21, "saved", None, false);
    wait_done(&h.events, 21);
    let row = batches(&h.events).into_iter().find(|b| b.request == 21 && b.provider == ProviderId::Jamendo).unwrap().rows.remove(0);
    let candidate = row.preferred_candidate_id.unwrap();
    h.core.send(UiCommand::EnqueueRecording {
        recording_id: row.recording_id,
        candidate_id: Some(candidate),
        mode: EnqueueMode::AppendEnd,
    });
    let (persistent, mapped) = wait_for(&h.events, "RecordingPromoted", |e| match e {
        CoreEvent::RecordingPromoted { persistent_recording_id, candidate_id_map, .. } => {
            candidate_id_map.iter().find(|(from, _)| *from == candidate).map(|(_, to)| (*persistent_recording_id, *to))
        }
        _ => None,
    });

    // Тот же трек в новой выдаче — это уже сохранённая запись и копия, а не новые временные.
    search(&h, 22, "saved", None, false);
    wait_done(&h.events, 22);
    let again = batches(&h.events).into_iter().find(|b| b.request == 22 && b.provider == ProviderId::Jamendo).unwrap().rows;
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].recording_id, persistent);
    assert_eq!(again[0].preferred_candidate_id, Some(mapped));

    h.core.send(UiCommand::GetRecordingDetails { recording_id: persistent });
    let candidates = wait_for(&h.events, "детали сохранённой записи", |e| match e {
        CoreEvent::RecordingDetailsLoaded { recording_id, candidates, .. } if *recording_id == persistent => Some(candidates.clone()),
        _ => None,
    });
    assert_eq!(candidates.len(), 1, "копия не задвоена");
    assert_eq!(candidates[0].candidate_id, mapped);
}

#[test]
fn sources_state_is_emitted_and_password_never_leaks() {
    let subsonic = FakeSource::arc(ProviderKind::Subsonic, Vec::new());
    let h = start(vec![(ProviderId::OpenSubsonic { server_id: "srv1".into() }, subsonic)], TIMEOUT);

    wait_for(&h.events, "стартовое состояние источников", |e| match e {
        CoreEvent::SourcesState { sources } => (sources.len() == 3).then_some(()),
        _ => None,
    });

    h.core.send(UiCommand::Sources(SourcesCommand::SetSubsonic {
        server_id: Some("srv1".into()),
        display_name: "Home".into(),
        base_url: "https://music.example.test/".into(),
        username: "alice".into(),
        password: Some(SECRET.into()),
    }));
    let server = wait_for(&h.events, "сервер Subsonic сохранён", |e| match e {
        CoreEvent::SourcesState { sources } => sources
            .iter()
            .find(|s| s.provider_id == (ProviderId::OpenSubsonic { server_id: "srv1".into() }) && s.has_secret)
            .cloned(),
        _ => None,
    });
    assert_eq!(server.base_url.as_deref(), Some("https://music.example.test"));
    assert_eq!(server.username.as_deref(), Some("alice"));
    assert_eq!(server.status, SourceStatus::Ok);
    assert_eq!(h.creds.get("subsonic:srv1").unwrap().as_deref(), Some(SECRET));

    assert_no_secret(&h);

    let before = h.events.lock().unwrap().len();
    h.core.send(UiCommand::Sources(SourcesCommand::RemoveSubsonic { server_id: "srv1".into() }));
    wait_after(&h.events, before, "сервер удалён", |e| match e {
        CoreEvent::SourcesState { sources } => {
            (!sources.iter().any(|s| matches!(s.provider_id, ProviderId::OpenSubsonic { .. }))).then_some(())
        }
        _ => None,
    });
    assert_eq!(h.creds.get("subsonic:srv1").unwrap(), None);
}

fn assert_no_secret(h: &Harness) {
    let dump = format!("{:?}", h.events.lock().unwrap());
    assert!(!dump.contains(SECRET), "пароль попал в события");
    for suffix in ["", "-wal", "-shm"] {
        let mut name = h.db_path.as_os_str().to_owned();
        name.push(suffix);
        if let Ok(bytes) = fs::read(&name) {
            assert!(!bytes.windows(SECRET.len()).any(|w| w == SECRET.as_bytes()), "пароль записан в БД");
        }
    }
}

#[test]
fn test_source_reports_testing_then_result() {
    let jamendo = FakeSource::arc(ProviderKind::Jamendo, Vec::new());
    let audius = FakeSource::failing(ProviderKind::Audius);
    let h = start(vec![(ProviderId::Jamendo, jamendo), (ProviderId::Audius, audius)], TIMEOUT);
    enable_jamendo(&h);

    h.core.send(UiCommand::Sources(SourcesCommand::TestSource { provider_id: ProviderId::Jamendo }));
    wait_for(&h.events, "Jamendo в состоянии Testing", |e| match e {
        CoreEvent::SourcesState { sources } => sources
            .iter()
            .any(|s| s.provider_id == ProviderId::Jamendo && s.status == SourceStatus::Testing)
            .then_some(()),
        _ => None,
    });
    wait_for(&h.events, "Jamendo проверен", |e| match e {
        CoreEvent::SourcesState { sources } => sources
            .iter()
            .any(|s| s.provider_id == ProviderId::Jamendo && s.status == SourceStatus::Ok)
            .then_some(()),
        _ => None,
    });

    h.core.send(UiCommand::Sources(SourcesCommand::TestSource { provider_id: ProviderId::Audius }));
    wait_for(&h.events, "Audius с ошибкой", |e| match e {
        CoreEvent::SourcesState { sources } => sources
            .iter()
            .any(|s| s.provider_id == ProviderId::Audius && s.status == SourceStatus::Error("тест".into()))
            .then_some(()),
        _ => None,
    });
}

#[test]
fn default_config_enables_internet_archive_and_audius_only() {
    let h = start(Vec::new(), TIMEOUT);
    let state = wait_for(&h.events, "состояние по умолчанию", |e| match e {
        CoreEvent::SourcesState { sources } => Some(sources.clone()),
        _ => None,
    });
    let find = |pid: &ProviderId| state.iter().find(|s| &s.provider_id == pid).unwrap().clone();
    assert!(find(&ProviderId::InternetArchive).enabled);
    assert!(find(&ProviderId::Audius).enabled);
    assert!(!find(&ProviderId::Jamendo).enabled);
    assert_eq!(find(&ProviderId::Jamendo).status, SourceStatus::NotConfigured);
}

/// Источник, который долго готовит ссылку (как адаптер: сам качает файл) и в конце отказывает.
struct SlowResolve(RemoteTrack);

const SLOW_RESOLVE: Duration = Duration::from_secs(2);

impl Source for SlowResolve {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Jamendo
    }
    fn search(&self, _: &str, _: usize) -> sources::Result<Vec<RemoteTrack>> {
        Ok(vec![self.0.clone()])
    }
    fn resolve_stream(&self, t: &RemoteTrack) -> sources::Result<DownloadSpec> {
        self.resolve_download(t)
    }
    fn resolve_download(&self, _: &RemoteTrack) -> sources::Result<DownloadSpec> {
        thread::sleep(SLOW_RESOLVE);
        Err(SourceError::Unavailable { provider: ProviderKind::Jamendo, reason: "медленный отказ".into() })
    }
}

#[test]
fn single_download_does_not_block_core_while_source_resolves() {
    let slow = Arc::new(SlowResolve(remote(ProviderKind::Jamendo, "slow-1", "Slow Tune", "Solo Artist", 200_000)));
    let h = start(vec![(ProviderId::Jamendo, slow)], TIMEOUT);
    enable_jamendo(&h);
    search(&h, 9, "slow", None, false);
    wait_done(&h.events, 9);
    let candidate = batches(&h.events)
        .into_iter()
        .find(|b| b.request == 9 && b.provider == ProviderId::Jamendo)
        .unwrap()
        .rows[0]
        .preferred_candidate_id
        .unwrap();

    let from = h.events.lock().unwrap().len();
    let started = Instant::now();
    h.core.send(UiCommand::StartCandidateDownload { candidate_id: candidate, pin_offline: false });
    h.core.send(UiCommand::RequestFreshSnapshot);
    wait_after(&h.events, from, "снимок во время ожидания ссылки", |e| {
        matches!(e, CoreEvent::FullSnapshot { .. }).then_some(())
    });
    assert!(started.elapsed() < SLOW_RESOLVE / 2, "ядро ждало источник: {:?}", started.elapsed());
    // отказ источника всё равно доходит до пользователя
    wait_after(&h.events, from, "ошибка загрузки", |e| match e {
        CoreEvent::Error { message } if message.contains("медленный отказ") => Some(()),
        _ => None,
    });
}

/// «Повторить» у упавшего источника: те, кто ещё отвечает, не прерываются, выдача та же.
#[test]
fn retry_of_one_source_keeps_the_others_running() {
    let track = remote(ProviderKind::Jamendo, "j1", "Slow Song", "Someone", 200_000);
    let jamendo = FakeSource::delayed(ProviderKind::Jamendo, vec![track], vec![("slow", Duration::from_millis(1200))]);
    let audius = FakeSource::failing(ProviderKind::Audius);
    let h = start(vec![(ProviderId::Jamendo, jamendo), (ProviderId::Audius, audius)], TIMEOUT);
    enable_jamendo(&h);
    search(&h, 1, "slow song", None, false);
    let audius_batches = |e: &Events| batches(e).iter().filter(|b| b.request == 1 && b.provider == ProviderId::Audius).count();
    wait_for(&h.events, "Audius упал", |e| match e {
        CoreEvent::SearchBatch { provider_id: ProviderId::Audius, warning: Some(_), .. } => Some(()),
        _ => None,
    });
    h.core.send(UiCommand::RetrySearchSource { request_id: SearchRequestId(1), provider_id: ProviderId::Audius });
    wait_for(&h.events, "Jamendo ответил после повтора другого источника", |e| match e {
        CoreEvent::SearchBatch { request_id: SearchRequestId(1), provider_id: ProviderId::Jamendo, rows, .. } if !rows.is_empty() => Some(()),
        _ => None,
    });
    wait_done(&h.events, 1);
    assert_eq!(audius_batches(&h.events), 2, "упавший источник опрошен ещё раз");
}

/// «Найти» в отчёте импорта, пока идёт основной поиск: обе выдачи доходят до конца.
#[test]
fn match_search_does_not_stop_the_main_search() {
    let track = remote(ProviderKind::Jamendo, "j1", "Slow Song", "Someone", 200_000);
    let delays = vec![("slow", Duration::from_millis(1200)), ("Local", Duration::from_millis(300))];
    let jamendo = FakeSource::delayed(ProviderKind::Jamendo, vec![track], delays);
    let h = start(vec![(ProviderId::Jamendo, jamendo)], TIMEOUT);
    enable_jamendo(&h);
    add_local(&h, &[("Local Song", "Artist", 200_000)]);
    let recording = Db::open(&h.db_path).unwrap().search("Local", 5).unwrap()[0].recording_id;
    h.core.send(UiCommand::Playlist(PlaylistCommand::Create { name: "П".into(), recordings: vec![(recording, None)] }));
    let playlist_id = wait_for(&h.events, "плейлист", |e| match e {
        CoreEvent::Playlist(PlaylistEvent::Created { playlist_id }) => Some(*playlist_id),
        _ => None,
    });
    h.core.send(UiCommand::Playlist(PlaylistCommand::Open { playlist_id }));
    let item_id = wait_for(&h.events, "строки плейлиста", |e| match e {
        CoreEvent::Playlist(PlaylistEvent::Detail { items, .. }) => items.first().map(|i| i.item_id),
        _ => None,
    });

    search(&h, 1, "slow song", None, false);
    h.core.send(UiCommand::Playlist(PlaylistCommand::FindMatches { item_id }));
    wait_for(&h.events, "варианты для строки", |e| match e {
        CoreEvent::Playlist(PlaylistEvent::MatchOptions { done: true, .. }) => Some(()),
        _ => None,
    });
    wait_done(&h.events, 1);
    let got = batches(&h.events);
    assert!(got.iter().any(|b| b.request == 1 && b.provider == ProviderId::Jamendo), "основной поиск прерван");
}
