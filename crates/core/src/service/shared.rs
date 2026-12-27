//! Общее для всех устройств аккаунта состояние волны и миксов (ADR 0005): документы и описания треков.
//!
//! Документ — JSON, разрезанный на строки `kv_settings` с ключами `<вид>0`, `<вид>1`, …: строка синхронизации не больше
//! 16 КБ. Каждая часть начинается с «момент/число частей/»: части разных записей документа не смешиваются.
//! Формат тот же, что в `SharedState.kt` приложения для телефона.

use cloud::SharedTrack;
use core_model::DAY_MS;
use metadata::ytmusic::is_video_id;
use metadata::{DzTrack, YtTrack};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::{Core, unix_ms};
use super::mixes::StoredItem;
use super::wave::Reaction;
use crate::online::NetTrack;
use crate::sources_cfg::provider_key;
use crate::sync::AfterSync;

/// Миксы дня; микс времени суток; ближайшие треки волны.
pub(super) const MIX_SET: &str = "mix.set.";
pub(super) const MIX_PART: &str = "mix.part.";
pub(super) const WAVE_NEXT: &str = "wave.next.";
/// Реакция слушателя: по строке на каждую.
pub(super) const REACTION: &str = "wave.r.";

/// Знаков в части: даже по 4 байта на знак она меньше 16 КБ.
const PART_CHARS: usize = 3_500;
const PARTS_MAX: usize = 64;
/// Дольше волна не ждёт продолжения на другом устройстве.
pub(super) const NEXT_TTL_MS: i64 = DAY_MS;

fn split(prefix: &str, stamp: i64, text: &str) -> Option<Vec<(String, String)>> {
    let chars: Vec<char> = text.chars().collect();
    let parts: Vec<String> = chars.chunks(PART_CHARS).map(|c| c.iter().collect()).collect();
    let count = parts.len();
    let row = |(i, part): (usize, String)| (format!("{prefix}{i}"), format!("{stamp}/{count}/{part}"));
    (1..=PARTS_MAX).contains(&count).then(|| parts.into_iter().enumerate().map(row).collect())
}

/// Момент записи и текст; `None` — части нет или она от другой записи (остальное ещё в пути).
fn join(part: impl Fn(usize) -> Option<String>) -> Option<(i64, String)> {
    let read = |i| -> Option<(i64, usize, String)> {
        let value = part(i)?;
        let mut fields = value.splitn(3, '/');
        Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?, fields.next()?.to_owned()))
    };
    let (stamp, count, mut text) = read(0)?;
    if !(1..=PARTS_MAX).contains(&count) {
        return None;
    }
    for i in 1..count {
        let (at, _, more) = read(i).filter(|p| (p.0, p.1) == (stamp, count))?;
        debug_assert_eq!(at, stamp);
        text.push_str(&more);
    }
    Some((stamp, text))
}

/// Трек каталога по описанию с другого устройства.
fn net_track(t: &SharedTrack) -> Option<NetTrack> {
    let (service, id) = (t.provider.as_deref()?.rsplit('/').next()?, t.external_id.as_deref()?);
    let duration_s = t.duration_ms.map_or(0, |d| u32::try_from(d / 1000).unwrap_or(0));
    let (title, artist) = (t.title.clone(), t.artist.clone());
    match service {
        "deezer" => Some(NetTrack::Deezer(DzTrack {
            id: id.parse().ok()?,
            title,
            artist,
            album_title: t.album.clone(),
            duration_s,
            isrc: t.isrc.clone(),
            cover_small: None,
            cover_medium: t.cover_url.clone(),
            cover_big: None,
            cover_xl: None,
        })),
        "ytmusic" | "youtube" if is_video_id(id) => Some(NetTrack::YtMusic(YtTrack {
            video_id: id.to_owned(),
            title,
            artist,
            album: t.album.clone(),
            duration_s,
            cover: t.cover_url.clone(),
        })),
        _ => None,
    }
}

impl Core {
    /// Записывает документ; возвращает его момент, 0 — не записан.
    pub(super) fn shared_write(&mut self, prefix: &str, doc: &impl Serialize) -> i64 {
        let old = join(|i| self.db.get_setting(&format!("{prefix}{i}")).ok().flatten()).map_or(0, |d| d.0);
        let stamp = unix_ms().max(old + 1);
        let rows = serde_json::to_string(doc).ok().and_then(|text| split(prefix, stamp, &text));
        let Some(rows) = rows else {
            log::warn!("общее состояние {prefix} слишком велико");
            return 0;
        };
        match self.db.set_settings(&rows) {
            Ok(()) => stamp,
            Err(e) => {
                log::warn!("общее состояние {prefix} не сохранено: {e}");
                0
            }
        }
    }

    pub(super) fn shared_read<T: DeserializeOwned>(&self, prefix: &str) -> Option<(i64, T)> {
        let (stamp, text) = join(|i| self.db.get_setting(&format!("{prefix}{i}")).ok().flatten())?;
        let doc = serde_json::from_str(&text).inspect_err(|e| log::warn!("общее состояние {prefix} не разобрано: {e}")).ok()?;
        Some((stamp, doc))
    }

    /// Пришло с других устройств: реакции, настройки волны, миксы.
    pub(super) fn shared_changed(&mut self, after: &AfterSync) {
        if after.shared_changed {
            self.reactions_restore();
            self.wave_adopt();
        }
        // И без новых строк: удачный обмен разрешает отдать свой набор.
        if self.mixes_share() {
            self.mixes_emit();
        }
    }

    /// Описание трека из сети для других устройств.
    pub(super) fn shared_net_track(&self, track: &NetTrack) -> SharedTrack {
        let provider = provider_key(&self.net_provider(track).0);
        let t = track.remote();
        SharedTrack {
            uid: None,
            provider: Some(provider),
            external_id: Some(t.remote_id),
            isrc: t.isrc,
            title: t.title,
            artist: t.artist,
            album: t.album,
            duration_ms: t.duration_ms,
            cover_url: t.cover_url,
        }
    }

    /// Трек другого устройства здесь: своя играющая копия, иначе тот же трек каталога, иначе запись без копии
    /// (её найдёт поиск копий).
    pub(super) fn shared_item(&mut self, t: &SharedTrack) -> Option<StoredItem> {
        if t.title.trim().is_empty() {
            return None;
        }
        let copy = t.provider.as_deref().zip(t.external_id.as_deref());
        let known = self.db.find_shared_recording(t.uid.as_deref(), copy, t.isrc.as_deref()).ok().flatten();
        let own = known.filter(|id| self.playable_copy(*id).is_some()).or_else(|| self.library_match(&t.title, &t.artist));
        if let Some(id) = own {
            return Some(StoredItem::Record(id.0));
        }
        if let Some(track) = net_track(t) {
            return Some(StoredItem::Remote { track, cover: None });
        }
        self.own_recording(t).inspect_err(|e| log::warn!("общий трек не записан: {e}")).ok().map(|id| StoredItem::Record(id.0))
    }
}

/// Строка реакции: «момент⇥сигнал⇥название⇥исполнитель»; без сигнала — просто звучал. Дальше — то, что знала волна:
/// «⇥энергия⇥знакомый (1 или 0)⇥процент⇥секунды» и пары «⇥название⇥исполнитель» ориентиров; незачем — их нет.
pub(super) fn reaction_line(r: &Reaction) -> String {
    let plain = |s: &str| s.replace(['\t', '\n', '\r'], " ");
    let signal = r.signal.map(|s| format!("{s:?}")).unwrap_or_default();
    let mut line = format!("{}\t{signal}\t{}\t{}", r.at, plain(&r.title), plain(&r.artist));
    let number = |n: Option<u32>| n.map(|n| n.to_string()).unwrap_or_default();
    let more = [r.energy.map(u32::from), r.known.map(u32::from), r.part.map(u32::from), r.seconds];
    if more.iter().any(Option::is_some) || !r.sources.is_empty() {
        let sources = r.sources.iter().flat_map(|(title, artist)| [plain(title), plain(artist)]);
        for field in more.into_iter().map(number).chain(sources) {
            line.push('\t');
            line.push_str(&field);
        }
    }
    line
}

pub(super) fn parse_reaction(line: &str) -> Option<Reaction> {
    use super::wave::Signal::*;
    let mut parts = line.split('\t');
    let at = parts.next()?.parse().ok()?;
    let signal = match parts.next()? {
        "" => None,
        code => Some([Like, Dislike, Skip, Finish].into_iter().find(|s| format!("{s:?}") == code)?),
    };
    let (title, artist) = (parts.next()?.to_owned(), parts.next()?.to_owned());
    let mut number = || parts.next().and_then(|v| v.parse::<u32>().ok());
    let percent = |n: Option<u32>| n.and_then(|n| u8::try_from(n).ok()).filter(|n| *n <= 100);
    let (energy, known, part, seconds) = (percent(number()), number().map(|n| n == 1), percent(number()), number());
    let mut sources = Vec::new();
    while let (Some(title), Some(artist)) = (parts.next(), parts.next()) {
        sources.push((title.to_owned(), artist.to_owned()));
    }
    Some(Reaction { at, signal, title, artist, energy, known, part, seconds, sources })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::wave::Signal;

    #[test]
    fn document_survives_cutting() {
        let text = "Ж😀/".repeat(4_000);
        let mut rows = split("mix.set.", 7, &text).unwrap();
        assert_eq!(rows.len(), 4);
        assert!(rows.iter().all(|r| r.1.len() < 16_000));
        let read = |rows: &[(String, String)]| join(|i| rows.iter().find(|r| r.0 == format!("mix.set.{i}")).map(|r| r.1.clone()));
        assert_eq!(read(&rows), Some((7, text)));
        assert_eq!(read(&rows[..3]), None, "часть ещё в пути");
        rows[2] = split("mix.set.", 8, &"а".repeat(12_000)).unwrap().swap_remove(2);
        assert_eq!(read(&rows), None, "часть другой записи");
        assert!(split("x", 1, "").is_none() && split("x", 1, &"а".repeat(300_000)).is_none());
    }

    /// Те же строки разбирает телефон: `SharedStateTest.kt`.
    #[test]
    fn reaction_line_is_the_same_as_on_the_phone() {
        let r = Reaction { at: 5, signal: Some(Signal::Skip), title: "Раз\tдва".into(), artist: "Кино".into(), ..Default::default() };
        assert_eq!(reaction_line(&r), "5\tSkip\tРаз два\tКино");
        assert_eq!(parse_reaction("5\tSkip\tРаз два\tКино").unwrap().signal, Some(Signal::Skip));
        assert_eq!(parse_reaction("5\t\tРаз\tКино").unwrap().signal, None);
        let full = Reaction {
            energy: Some(70),
            known: Some(false),
            part: None,
            seconds: Some(12),
            sources: vec![("звезда".into(), "кино".into()), ("ночь".into(), "дом".into())],
            ..parse_reaction("5\tSkip\tРаз два\tКино").unwrap()
        };
        let line = "5\tSkip\tРаз два\tКино\t70\t0\t\t12\tзвезда\tкино\tночь\tдом";
        assert_eq!(reaction_line(&full), line);
        assert_eq!(parse_reaction(line), Some(full));
        assert!(parse_reaction("5\tЧто\tРаз\tКино").is_none() && parse_reaction("").is_none());
    }

    #[test]
    fn network_track_keeps_its_source() {
        let t = |provider: &str, id: &str| SharedTrack {
            provider: Some(provider.into()),
            external_id: Some(id.into()),
            title: "Т".into(),
            duration_ms: Some(180_000),
            ..Default::default()
        };
        assert!(matches!(net_track(&t("adapter:zerodb-ytdlp/deezer", "12")), Some(NetTrack::Deezer(d)) if d.id == 12 && d.duration_s == 180));
        assert!(matches!(net_track(&t("adapter:zerodb-ytdlp/ytmusic", "abcdefghijk")), Some(NetTrack::YtMusic(_))));
        assert!(net_track(&t("adapter:zerodb-ytdlp/soundcloud", "x")).is_none() && net_track(&t("adapter:zerodb-ytdlp/deezer", "x")).is_none());
    }
}
