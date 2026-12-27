//! Проверка скачанного файла до публикации: теги (lofty), формат и первый пакет (Symphonia).

use std::fs::File;
use std::path::Path;

use lofty::prelude::*;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::common::{Limit, Tier};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;

/// Сведения о файле, полученные при проверке.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyInfo {
    pub codec: String,
    pub duration_ms: Option<u64>,
    pub sample_rate: Option<u32>,
}

/// Причина отказа проверки.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VerifyError {
    /// Формат или кодек не поддерживается.
    #[error("формат не поддерживается: {0}")]
    Unsupported(String),
    /// Файл не декодируется или пуст.
    #[error("файл повреждён: {0}")]
    Corrupt(String),
}

/// Проверяет готовый `.part`-файл. `ext` — расширение итогового файла (подсказка формата).
pub trait Verifier: Send + Sync {
    fn verify(&self, path: &Path, ext: &str) -> Result<VerifyInfo, VerifyError>;
}

/// Проверка через lofty (теги и свойства) и Symphonia (проба формата и декодирование первого пакета).
pub struct AudioVerifier;

/// Сколько пакетов можно пропустить с ошибкой декодирования, прежде чем считать файл повреждённым.
const MAX_BAD_PACKETS: usize = 32;

/// Реестр кодеков инициализируется один раз и переиспользуется всеми проверками.
fn codec_registry() -> &'static CodecRegistry {
    static REGISTRY: std::sync::OnceLock<CodecRegistry> = std::sync::OnceLock::new();
    REGISTRY.get_or_init(|| {
        let mut registry = CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut registry);
        registry.register_audio_decoder_at_tier::<symphonia_opus::OpusDecoder>(Tier::Fallback);
        registry
    })
}

/// Свойства из lofty. Ошибка чтения тегов не фатальна: решает Symphonia.
fn lofty_properties(file: &mut File) -> Option<(Option<u64>, Option<u32>)> {
    let tagged = match lofty::probe::read_from(file) {
        Ok(t) => t,
        Err(e) => {
            log::debug!("lofty не разобрал файл: {e}");
            return None;
        }
    };
    let props = tagged.properties();
    let duration = u64::try_from(props.duration().as_millis()).ok().filter(|&d| d > 0);
    Some((duration, props.sample_rate()))
}

impl Verifier for AudioVerifier {
    fn verify(&self, path: &Path, ext: &str) -> Result<VerifyInfo, VerifyError> {
        let mut file = File::open(path).map_err(|e| VerifyError::Corrupt(e.to_string()))?;
        let lofty = lofty_properties(&mut file);

        let file = File::open(path).map_err(|e| VerifyError::Corrupt(e.to_string()))?;
        let mss = MediaSourceStream::new(Box::new(file), MediaSourceStreamOptions::default());
        let mut hint = Hint::new();
        if !ext.is_empty() {
            hint.with_extension(ext);
        }
        // Обложки при проверке не нужны.
        let meta_opts = MetadataOptions::default().limit_visual_bytes(Limit::Maximum(0));
        let mut format = symphonia::default::get_probe()
            .probe(&hint, mss, FormatOptions::default(), meta_opts)
            .map_err(map_symphonia)?;

        let track = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.as_ref().and_then(|cp| cp.audio()).is_some())
            .ok_or_else(|| VerifyError::Corrupt("нет аудиодорожки".into()))?;
        let track_id = track.id;
        let params = track
            .codec_params
            .as_ref()
            .and_then(|cp| cp.audio())
            .cloned()
            .ok_or_else(|| VerifyError::Corrupt("нет параметров аудио".into()))?;
        let codec = format!("{:?}", params.codec);
        let duration_from_container = track
            .time_base
            .zip(track.duration)
            .and_then(|(tb, dur)| tb.calc_duration(dur))
            .map(|t| u64::try_from(t.as_millis()).unwrap_or(u64::MAX))
            .or_else(|| match (track.num_frames, params.sample_rate) {
                (Some(nf), Some(sr)) => frames_to_ms(nf, sr),
                _ => None,
            });

        let registry = codec_registry();
        let mut decoder = registry
            .make_audio_decoder(&params, &AudioDecoderOptions::default())
            .map_err(map_symphonia)?;

        let mut bad_packets = 0usize;
        let decoded_rate = loop {
            let packet = match format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => return Err(VerifyError::Corrupt("нет декодируемых кадров".into())),
                Err(e) => return Err(map_symphonia(e)),
            };
            if packet.track_id != track_id {
                continue;
            }
            match decoder.decode(&packet) {
                Ok(buf) if buf.is_empty() => continue,
                Ok(buf) => break buf.spec().rate(),
                Err(SymphoniaError::DecodeError(_)) => {
                    bad_packets += 1;
                    if bad_packets > MAX_BAD_PACKETS {
                        return Err(VerifyError::Corrupt("слишком много ошибок декодирования".into()));
                    }
                }
                Err(e) => return Err(map_symphonia(e)),
            }
        };

        let (lofty_duration, lofty_rate) = lofty.unwrap_or((None, None));
        Ok(VerifyInfo {
            codec,
            duration_ms: lofty_duration.or(duration_from_container),
            sample_rate: lofty_rate.or(params.sample_rate).or(Some(decoded_rate)).filter(|&r| r > 0),
        })
    }
}

/// Длительность из числа кадров и частоты. Для нулевой частоты или переполнения — `None`
/// (битый заголовок не должен ронять проверку паникой в debug-сборке).
pub(crate) fn frames_to_ms(frames: u64, sample_rate: u32) -> Option<u64> {
    if sample_rate == 0 {
        return None;
    }
    frames.checked_mul(1000).map(|ms| ms / u64::from(sample_rate))
}

fn map_symphonia(e: SymphoniaError) -> VerifyError {
    match e {
        SymphoniaError::Unsupported(what) => VerifyError::Unsupported(what.to_string()),
        other => VerifyError::Corrupt(other.to_string()),
    }
}
