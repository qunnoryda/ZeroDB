//! Audio playback engine.
//!
//! Threads:
//! - `audio-engine-ctrl`: control loop; owns the cpal stream and track state.
//! - `audio-decode`: decoder thread (MMCSS "Pro Audio"); resamples, applies gain and
//!   pushes f32 samples into an rtrb ring.
//! - cpal callback (MMCSS "Pro Audio" from its first call): only pops from the ring (no locks,
//!   no allocations on the hot path).

use anyhow::{Context, Result, anyhow};
use audioadapter_buffers::direct::InterleavedSlice;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, ErrorKind as CpalErrorKind, SampleFormat, Stream, StreamConfig};
use rtrb::{Consumer, Producer, RingBuffer};
use rubato::{
    Async, Fft, FixedAsync, FixedSync, Resampler, SincInterpolationParameters,
    SincInterpolationType, WindowFunction,
};
use std::collections::VecDeque;

use crate::eq::{EqControl, EqSettings, EqState};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::common::{Limit, Tier};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::Time;
use symphonia_opus::OpusDecoder;

use crate::device_watch::DeviceWatcher;
use crate::live_source::LiveSource;
use crate::mmcss::MmcssGuard;
use crate::stretch::{self, Stretcher, sanitize_speed};
use core_model::live::LiveFile;

const RESAMPLE_CHUNK_FRAMES: usize = 1024;
const RING_DURATION_MS: usize = 200;
/// Запас в буфере Windows. По умолчанию там ~20 мс, и под игрой одного опоздания потока хватает на щелчок.
const DEVICE_BUFFER_MS: u32 = 60;
const SINC_TAPS: usize = 64;
const SINC_OVERSAMPLING: usize = 128;
/// Maximum relative rate change rubato must be able to handle.
const SINC_MAX_RELATIVE_RATIO: f64 = 1.05;
/// Minimum ring capacity in samples, regardless of rate/channels.
const MIN_RING_SAMPLES: usize = 8192;
/// Short head-start for the decoder before cpal starts pulling from the ring.
const PREFILL_DELAY: Duration = Duration::from_millis(25);

/// Sample-rate conversion strategy used when the track rate differs from the device rate.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Default)]
pub enum ResamplerMode {
    /// Windowed sinc, 64 taps, Blackman window, 128x oversampling, linear interpolation.
    /// Recommended default (about 0.39% CPU for stereo FLAC 44.1 -> 48 kHz).
    #[default]
    Sinc64,
    /// Synchronous FFT resampler (`Fft<f32>`, chunk 1024). Alternative for higher accuracy.
    Fft,
}

impl ResamplerMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sinc64 => "sinc64",
            Self::Fft => "fft",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseReason {
    /// Paused by the user, or by a non-device-loss stream error.
    User,
    /// No usable output device; position is preserved and the engine waits for a device.
    /// Never auto-starts when a device returns.
    NoDevice,
    /// Track played to the end.
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioState {
    Idle,
    Playing,
    Paused(PauseReason),
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamLossKind {
    DeviceNotAvailable,
    StreamInvalidated,
    /// `BackendError` caused by device removal / missing endpoint, e.g.
    /// WASAPI `Failed to get current padding` with HRESULT `0x80070490` (`-2147023728`, `ERROR_NOT_FOUND`)
    /// or `0x88890004` (`AUDCLNT_E_DEVICE_INVALIDATED`).
    BackendDeviceNotFound,
    FatalBackend,
}

impl StreamLossKind {
    pub fn is_device_loss(self) -> bool {
        matches!(
            self,
            Self::DeviceNotAvailable | Self::StreamInvalidated | Self::BackendDeviceNotFound
        )
    }
}

pub fn is_device_loss_backend_error(msg: &str) -> bool {
    let lower = msg.to_lowercase();
    lower.contains("-2147023728")
        || lower.contains("80070490")
        || lower.contains("error_not_found")
        || lower.contains("failed to get current padding")
        || lower.contains("элемент не найден")
        || lower.contains("element not found")
        || lower.contains("-2004287484")
        || lower.contains("88890004")
        || lower.contains("audclnt_e_device_invalidated")
}

pub fn classify_stream_error(kind: CpalErrorKind, msg: &str) -> StreamLossKind {
    match kind {
        CpalErrorKind::DeviceNotAvailable => StreamLossKind::DeviceNotAvailable,
        CpalErrorKind::StreamInvalidated => StreamLossKind::StreamInvalidated,
        _ => {
            if is_device_loss_backend_error(msg) {
                StreamLossKind::BackendDeviceNotFound
            } else {
                StreamLossKind::FatalBackend
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct TrackInfo {
    /// Identity of this open (or preloaded) track. Every successful `open` and every `preload`
    /// gets a new, strictly increasing value; the track's events carry it (see [`AudioEvent`]).
    pub seq: u64,
    pub path: PathBuf,
    pub codec_name: String,
    pub source_sample_rate: u32,
    pub source_channels: usize,
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub enum AudioEvent {
    /// `seq` is the track the event refers to (0 before any track was opened). Events of an
    /// earlier track keep its older `seq`, so a consumer can drop them after a new `open`.
    StateChanged {
        seq: u64,
        state: AudioState,
        position_ms: u64,
        duration_ms: Option<u64>,
    },
    /// Emitted at most every `EngineConfig::position_interval_ms` (>= 100 ms) while playing,
    /// and once after each seek.
    Position {
        seq: u64,
        position_ms: u64,
        duration_ms: Option<u64>,
    },
    /// Emitted once while in `Paused(NoDevice)` when a usable output device reappears.
    /// The engine does NOT resume automatically; the caller must call `play()`.
    DeviceAvailable {
        device_name: String,
    },
    DeviceRecovered {
        device_name: String,
        recovery_ms: f64,
    },
    /// One loss episode (a burst of device-loss errors is reported once).
    StreamErrorDeduplicated {
        kind: StreamLossKind,
        message: String,
        suppressed_count: u64,
    },
    FirstSound {
        seq: u64,
        first_sound_ms: f64,
        cpal_setup_ms: f64,
    },
    EndOfTrack {
        seq: u64,
    },
    /// Playback crossed from the current track into the preloaded one (see
    /// `AudioEngine::preload`). Emitted when the output has rendered the old track's last frame,
    /// so the position restarts from 0 for the new track. The stream is not restarted.
    TrackChanged {
        seq: u64,
        duration_ms: Option<u64>,
    },
    /// Stream or decoder failure of the track `seq`.
    Error {
        seq: u64,
        message: String,
    },
}

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub resampler_mode: ResamplerMode,
    /// Requested output channel count (WASAPI shared mode converts PCM as needed).
    /// If the stream cannot be built with it, the device default channel count is used.
    pub preferred_channels: Option<u16>,
    /// Symphonia embedded-artwork byte limit. `Some(0)` keeps no artwork in memory
    /// (Symphonia #619 vendor patch; see `vendor/PATCHES.md`). `None` keeps Symphonia's default.
    pub limit_visual_bytes: Option<usize>,
    /// Position event interval while playing; clamped to `>= 100 ms`.
    pub position_interval_ms: u64,
    /// Устройство вывода по имени; `None` или не найдено — системное по умолчанию.
    pub output_device: Option<String>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            resampler_mode: ResamplerMode::Sinc64,
            preferred_channels: Some(2),
            limit_visual_bytes: Some(0),
            position_interval_ms: 125,
            output_device: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EngineTelemetry {
    pub state: AudioState,
    pub position_ms: u64,
    pub duration_ms: Option<u64>,
    pub device_name: String,
    pub device_sample_rate: u32,
    pub device_channels: usize,
    pub resampler_active: bool,
    pub resampler_label: String,
    pub mmcss_active: bool,
    pub event_driven_device_watch: bool,
    pub cpal_setup_ms: f64,
    pub first_sound_ms: f64,
    pub underruns: u64,
    /// Сколько раз буфер Windows опустел целиком: поток вывода проснулся слишком поздно (слышен щелчок).
    pub device_starvations: u64,
    pub recoveries: u64,
    pub no_device_pauses: u64,
    pub loss_episodes: u64,
    pub deduplicated_errors: u64,
    pub last_recovery_ms: Option<f64>,
    pub stream_errors: Vec<String>,
}

/// Предел длительности кроссфейда.
pub const MAX_CROSSFADE_MS: u32 = 12_000;

/// Upper bound for the per-track gain factor (about +24 dB of headroom).
const MAX_TRACK_GAIN: f32 = 16.0;

/// Length of the gain ramp applied after a volume, mute or track-gain change, in seconds.
const GAIN_RAMP_SECONDS: f64 = 0.120;

/// Error text of `preload`/`clear_preload` while a gapless switch is in flight. The preload slot
/// is left unchanged in that case, so the caller's record of it stays valid.
pub const SWITCH_BUSY: &str = "track switch in progress";

/// Переход на следующий трек идёт или ещё не отражён в воспроизведении (см. `switch_busy`).
fn switch_in_flight(g: &DecoderControl) -> bool {
    g.switching || !g.switches.is_empty()
}

/// NaN becomes 0.0; other values are clamped to `0.0..=MAX_TRACK_GAIN`.
fn sanitize_track_gain(gain: f32) -> f32 {
    if gain.is_nan() {
        0.0
    } else {
        gain.clamp(0.0, MAX_TRACK_GAIN)
    }
}

/// Whether the resampler/feeder must be rebuilt when the source changes from `old` to `new`
/// (`(sample_rate, channels)`). The output device format never changes within a stream.
fn needs_feeder_rebuild(old: (u32, usize), new: (u32, usize)) -> bool {
    old != new
}

/// Output gain shared between the control thread (writer) and the decoder thread (reader).
/// Lock-free: the decoder applies it before pushing samples into the ring.
///
/// Effective gain is `muted ? 0 : volume² * track_gain`: the square makes the slider follow
/// perceived loudness (a linear slider is almost silent only at the very bottom and barely
/// changes in the upper half).
#[derive(Debug)]
struct VolumeControl {
    volume_bits: AtomicU32,
    track_gain_bits: AtomicU32,
    muted: AtomicBool,
    /// Скорость воспроизведения (`f32` в битах), 1.0 — обычная.
    speed_bits: AtomicU32,
    /// Equalizer settings, applied before the gain.
    eq: EqControl,
}

impl VolumeControl {
    fn new() -> Self {
        Self {
            volume_bits: AtomicU32::new(1.0f32.to_bits()),
            track_gain_bits: AtomicU32::new(1.0f32.to_bits()),
            muted: AtomicBool::new(false),
            speed_bits: AtomicU32::new(1.0f32.to_bits()),
            eq: EqControl::new(),
        }
    }

    fn set_volume(&self, volume: f32) {
        let v = if volume.is_nan() {
            0.0
        } else {
            volume.clamp(0.0, 1.0)
        };
        self.volume_bits.store(v.to_bits(), Ordering::Relaxed);
    }

    /// Linear per-track factor (ReplayGain and similar). NaN becomes 0.0; the value is clamped
    /// to `0.0..=MAX_TRACK_GAIN`.
    fn set_track_gain(&self, gain: f32) {
        self.track_gain_bits.store(sanitize_track_gain(gain).to_bits(), Ordering::Relaxed);
    }

    fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    fn track_gain(&self) -> f32 {
        f32::from_bits(self.track_gain_bits.load(Ordering::Relaxed))
    }

    fn speed(&self) -> f32 {
        f32::from_bits(self.speed_bits.load(Ordering::Relaxed))
    }

    fn set_speed(&self, speed: f32) {
        self.speed_bits.store(sanitize_speed(speed).to_bits(), Ordering::Relaxed);
    }

    fn gain(&self) -> f32 {
        if self.muted.load(Ordering::Relaxed) {
            0.0
        } else {
            let volume = f32::from_bits(self.volume_bits.load(Ordering::Relaxed));
            let track = f32::from_bits(self.track_gain_bits.load(Ordering::Relaxed));
            volume * volume * track
        }
    }
}

/// Number of frames in the gain ramp for an output rate: `round(rate * GAIN_RAMP_SECONDS)`.
fn gain_ramp_frames(dst_rate: u32) -> usize {
    (f64::from(dst_rate) * GAIN_RAMP_SECONDS).round() as usize
}

/// Per-frame linear gain ramp owned by the decoder thread. Plain data, no atomics or locks.
///
/// `set_target` starts a ramp of `ramp_frames` frames from the current value; `next_frame_gain`
/// advances one frame and returns the gain to apply to it. After the ramp the gain equals the
/// target exactly.
#[derive(Debug, Clone, Copy, PartialEq)]
struct GainRamp {
    current: f32,
    target: f32,
    step: f32,
    frames_left: usize,
    ramp_frames: usize,
}

impl GainRamp {
    fn new(gain: f32, ramp_frames: usize) -> Self {
        Self {
            current: gain,
            target: gain,
            step: 0.0,
            frames_left: 0,
            ramp_frames,
        }
    }

    /// Jumps to `gain` immediately, without a ramp (track open, seek).
    fn snap(&mut self, gain: f32) {
        self.current = gain;
        self.target = gain;
        self.step = 0.0;
        self.frames_left = 0;
    }

    /// Sets a new target. A ramp starts from the current value, even when it is mid-ramp.
    fn set_target(&mut self, target: f32) {
        if target == self.target {
            return;
        }
        if self.ramp_frames == 0 {
            self.snap(target);
            return;
        }
        self.target = target;
        self.frames_left = self.ramp_frames;
        self.step = (target - self.current) / self.ramp_frames as f32;
    }

    /// Advances one frame and returns its gain.
    fn next_frame_gain(&mut self) -> f32 {
        if self.frames_left > 0 {
            self.frames_left -= 1;
            self.current = if self.frames_left == 0 {
                self.target
            } else {
                self.current + self.step
            };
        }
        self.current
    }
}

/// Реестр кодеков инициализируется один раз и переиспользуется всеми открытиями треков.
fn build_registry() -> &'static CodecRegistry {
    static REGISTRY: std::sync::OnceLock<CodecRegistry> = std::sync::OnceLock::new();
    REGISTRY.get_or_init(|| {
        let mut registry = CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut registry);
        registry.register_audio_decoder_at_tier::<OpusDecoder>(Tier::Fallback);
        registry
    })
}

/// Расширение для подсказки Symphonia. Для растущего файла `123.mp3.part` берём `mp3`.
fn hint_extension(path: &Path) -> Option<&str> {
    if path.extension().and_then(|e| e.to_str()) == Some("part") {
        Path::new(path.file_stem()?).extension().and_then(|e| e.to_str())
    } else {
        path.extension().and_then(|e| e.to_str())
    }
}

/// Открывает `path` и пробует формат. С `live` читает растущий файл через [`LiveSource`].
/// Читатель формата и (для растущего файла) флаг разрешения перемотки.
type OpenedFormat = (Box<dyn FormatReader>, Option<Arc<AtomicBool>>);

/// Для растущего файла возвращает и флаг, которым после открытия разрешают перемотку.
fn open_format(
    path: &Path,
    limit_visual_bytes: Option<usize>,
    live: Option<Arc<LiveFile>>,
) -> Result<OpenedFormat> {
    let mut seek_switch = None;
    let source: Box<dyn MediaSource> = match live {
        Some(feed) => {
            let src = LiveSource::open(path, feed).with_context(|| format!("failed to open {}", path.display()))?;
            seek_switch = Some(src.seek_switch());
            Box::new(src)
        }
        None => Box::new(File::open(path).with_context(|| format!("failed to open {}", path.display()))?),
    };
    let mss = MediaSourceStream::new(source, MediaSourceStreamOptions::default());

    let mut hint = Hint::new();
    if let Some(ext) = hint_extension(path) {
        hint.with_extension(ext);
    }

    let mut meta_opts = MetadataOptions::default();
    if let Some(limit) = limit_visual_bytes {
        meta_opts = meta_opts.limit_visual_bytes(Limit::Maximum(limit));
    }

    let format = symphonia::default::get_probe()
        .probe(&hint, mss, FormatOptions::default(), meta_opts)
        .with_context(|| format!("symphonia probe failed for {}", path.display()))?;
    Ok((format, seek_switch))
}

fn adapt_channels_interleaved(src: &[f32], src_ch: usize, dst_ch: usize, out: &mut Vec<f32>) {
    out.clear();
    if src_ch == dst_ch {
        out.extend_from_slice(src);
        return;
    }
    let frames = src.len() / src_ch.max(1);
    out.reserve(frames * dst_ch);
    for frame in src.chunks_exact(src_ch) {
        for c in 0..dst_ch {
            let sample = if src_ch == 1 {
                // Mono source: duplicate into the first two channels.
                if c < 2 { frame[0] } else { 0.0 }
            } else {
                frame.get(c).copied().unwrap_or(0.0)
            };
            out.push(sample);
        }
    }
}

struct SampleFeeder {
    resampler: Option<Box<dyn Resampler<f32> + Send>>,
    resampler_in_frames: usize,
    mode: ResamplerMode,
    src_rate: u32,
    dst_rate: u32,
    src_channels: usize,
    dst_channels: usize,
    in_scratch: Vec<f32>,
    in_cursor: usize,
    out_scratch: Vec<f32>,
    /// Готовые отсчёты в формате вывода (interleaved, `dst_channels`), ещё не отданные дальше.
    out: Vec<f32>,
    /// Resampler output delay in output frames (0 without a resampler).
    delay_frames: u64,
    /// Source frames fed since the last reset or feeder rebuild.
    src_frames: u64,
    /// Resampler output frames emitted since the last reset or feeder rebuild.
    out_frames: u64,
    /// Output frames of the earlier feeders of this stream (set by `switch_source`).
    base_frames: u64,
}

impl SampleFeeder {
    fn new(
        src_rate: u32,
        dst_rate: u32,
        src_channels: usize,
        dst_channels: usize,
        mode: ResamplerMode,
    ) -> Result<Self> {
        if src_rate == dst_rate {
            return Ok(Self {
                resampler: None,
                resampler_in_frames: 0,
                mode,
                src_rate,
                dst_rate,
                src_channels,
                dst_channels,
                in_scratch: Vec::new(),
                in_cursor: 0,
                out_scratch: Vec::new(),
                out: Vec::new(),
                delay_frames: 0,
                src_frames: 0,
                out_frames: 0,
                base_frames: 0,
            });
        }

        let resampler: Box<dyn Resampler<f32> + Send> = match mode {
            ResamplerMode::Fft => Box::new(
                Fft::<f32>::new(
                    src_rate as usize,
                    dst_rate as usize,
                    RESAMPLE_CHUNK_FRAMES,
                    src_channels,
                    FixedSync::Input,
                )
                .context("failed to initialize rubato Fft resampler")?,
            ),
            ResamplerMode::Sinc64 => {
                let params = SincInterpolationParameters::new(SINC_TAPS, WindowFunction::Blackman)
                    .oversampling_factor(SINC_OVERSAMPLING)
                    .interpolation(SincInterpolationType::Linear);
                let ratio = f64::from(dst_rate) / f64::from(src_rate);
                Box::new(
                    Async::<f32>::new_sinc(
                        ratio,
                        SINC_MAX_RELATIVE_RATIO,
                        &params,
                        RESAMPLE_CHUNK_FRAMES,
                        src_channels,
                        FixedAsync::Input,
                    )
                    .context("failed to initialize rubato Sinc64 resampler")?,
                )
            }
        };
        let in_frames = resampler.input_frames_next();
        let out_frames = resampler.output_frames_max();
        let delay_frames = resampler.output_delay() as u64;
        Ok(Self {
            resampler: Some(resampler),
            resampler_in_frames: in_frames,
            mode,
            src_rate,
            dst_rate,
            src_channels,
            dst_channels,
            in_scratch: Vec::with_capacity(in_frames * src_channels * 4),
            in_cursor: 0,
            out_scratch: vec![0.0f32; out_frames * src_channels],
            out: Vec::with_capacity(out_frames * dst_channels * 4),
            delay_frames,
            src_frames: 0,
            out_frames: 0,
            base_frames: 0,
        })
    }

    fn reset_buffers(&mut self) {
        self.in_scratch.clear();
        self.in_cursor = 0;
        self.out.clear();
        if let Some(r) = self.resampler.as_mut() {
            r.reset();
        }
        self.src_frames = 0;
        self.out_frames = 0;
        self.base_frames = 0;
    }

    /// Output frame (relative to this feeder) where the samples fed so far end.
    fn local_boundary(&self) -> u64 {
        if self.resampler.is_none() {
            return self.src_frames;
        }
        let ratio = f64::from(self.dst_rate) / f64::from(self.src_rate);
        (self.src_frames as f64 * ratio).round() as u64 + self.delay_frames
    }

    /// Output frame of the stream (counted from its start) where the samples fed so far end.
    /// Exact after `finish`; without it this is the resampler lag estimate (about a frame).
    fn boundary_frames(&self) -> u64 {
        self.base_frames + self.local_boundary()
    }

    /// Prepares the feeder for a track with `(src_rate, src_channels)`. Returns the stream output
    /// frame where the previous track ends.
    ///
    /// Same format: nothing is flushed. The resampler keeps its history, so the next track's
    /// samples continue the old signal and the handover adds no gap. The boundary is then the
    /// lag estimate from `boundary_frames`.
    /// Different format: the old resampler is drained exactly up to the boundary (into `out`),
    /// then a new feeder is built for the new source; `out` carries over.
    fn switch_source(&mut self, src_rate: u32, src_channels: usize) -> Result<u64> {
        if !needs_feeder_rebuild((self.src_rate, self.src_channels), (src_rate, src_channels)) {
            return Ok(self.boundary_frames());
        }
        self.finish()?;
        let boundary = self.boundary_frames();
        let mut next =
            SampleFeeder::new(src_rate, self.dst_rate, src_channels, self.dst_channels, self.mode)?;
        next.base_frames = boundary;
        next.out = std::mem::take(&mut self.out);
        *self = next;
        Ok(boundary)
    }

    fn emit(&mut self, from_scratch: Option<usize>, direct: &[f32]) {
        let src: &[f32] = match from_scratch {
            Some(n) => &self.out_scratch[..n],
            None => direct,
        };
        if self.src_channels == self.dst_channels {
            self.out.extend_from_slice(src);
        } else {
            let mut adapted = Vec::new();
            adapt_channels_interleaved(src, self.src_channels, self.dst_channels, &mut adapted);
            self.out.extend_from_slice(&adapted);
        }
    }

    /// Resamples `interleaved_src` and appends the result to `out`.
    fn push(&mut self, interleaved_src: &[f32]) -> Result<()> {
        self.src_frames += (interleaved_src.len() / self.src_channels.max(1)) as u64;
        if self.resampler.is_none() {
            self.emit(None, interleaved_src);
            return Ok(());
        }

        self.in_scratch.extend_from_slice(interleaved_src);
        let needed_samples = self.resampler_in_frames * self.src_channels;

        while self.in_scratch.len() - self.in_cursor >= needed_samples {
            let resampler = self.resampler.as_mut().expect("resampler");
            let chunk = &self.in_scratch[self.in_cursor..self.in_cursor + needed_samples];
            let in_adapter =
                InterleavedSlice::new(chunk, self.src_channels, self.resampler_in_frames)
                    .map_err(|e| anyhow!("rubato input slice error: {e:?}"))?;
            let out_cap_frames = self.out_scratch.len() / self.src_channels;
            let mut out_adapter =
                InterleavedSlice::new_mut(&mut self.out_scratch, self.src_channels, out_cap_frames)
                    .map_err(|e| anyhow!("rubato output slice error: {e:?}"))?;

            let (_in_used, out_written) = resampler
                .process_into_buffer(&in_adapter, &mut out_adapter, None)
                .map_err(|e| anyhow!("rubato process error: {e:?}"))?;
            self.out_frames += out_written as u64;
            self.emit(Some(out_written * self.src_channels), &[]);
            self.in_cursor += needed_samples;
        }

        if self.in_cursor > 0 {
            let remaining = self.in_scratch.len() - self.in_cursor;
            self.in_scratch.copy_within(self.in_cursor.., 0);
            self.in_scratch.truncate(remaining);
            self.in_cursor = 0;
        }
        Ok(())
    }

    /// Drains the resampler so that every sample fed so far reaches `out`, and stops exactly at
    /// `local_boundary`. The last partial chunk is padded with silence, which only flushes the
    /// filter delay line; the padding is trimmed away, so no silence follows the track.
    fn finish(&mut self) -> Result<()> {
        let target = self.local_boundary();
        if self.resampler.is_some() {
            let needed_samples = self.resampler_in_frames * self.src_channels;
            while self.out_frames < target {
                if self.in_scratch.len() < self.in_cursor + needed_samples {
                    self.in_scratch.resize(self.in_cursor + needed_samples, 0.0);
                }
                let resampler = self.resampler.as_mut().expect("resampler");
                let chunk = &self.in_scratch[self.in_cursor..self.in_cursor + needed_samples];
                let in_adapter =
                    InterleavedSlice::new(chunk, self.src_channels, self.resampler_in_frames)
                        .map_err(|e| anyhow!("rubato flush input error: {e:?}"))?;
                let out_cap_frames = self.out_scratch.len() / self.src_channels;
                let mut out_adapter =
                    InterleavedSlice::new_mut(&mut self.out_scratch, self.src_channels, out_cap_frames)
                        .map_err(|e| anyhow!("rubato flush output error: {e:?}"))?;
                let (_in_used, out_written) = resampler
                    .process_into_buffer(&in_adapter, &mut out_adapter, None)
                    .map_err(|e| anyhow!("rubato flush process error: {e:?}"))?;
                self.in_cursor += needed_samples;

                let take = ((target - self.out_frames) as usize).min(out_written);
                self.out_frames += take as u64;
                if take > 0 {
                    self.emit(Some(take * self.src_channels), &[]);
                }
                if out_written == 0 {
                    break;
                }
            }
        }
        self.in_scratch.clear();
        self.in_cursor = 0;
        Ok(())
    }
}

/// Цепочка обработки одного трека: скорость (WSOLA, в формате источника) → ресемплер.
/// Результат копится в `feeder.out` в формате вывода.
struct Chain {
    feeder: SampleFeeder,
    stretch: Option<Stretcher>,
    stretched: Vec<f32>,
}

impl Chain {
    fn new(src_rate: u32, dst_rate: u32, src_channels: usize, dst_channels: usize, mode: ResamplerMode) -> Result<Self> {
        Ok(Self {
            feeder: SampleFeeder::new(src_rate, dst_rate, src_channels, dst_channels, mode)?,
            stretch: None,
            stretched: Vec::new(),
        })
    }

    fn push(&mut self, pcm: &[f32], speed: f32) -> Result<()> {
        if stretch::is_unity(speed) {
            if self.stretch.is_some() {
                self.flush_stretch()?;
            }
            return self.feeder.push(pcm);
        }
        let (rate, ch) = (self.feeder.src_rate, self.feeder.src_channels);
        let st = self.stretch.get_or_insert_with(|| Stretcher::new(rate, ch, speed));
        st.set_speed(speed);
        self.stretched.clear();
        st.process(pcm, &mut self.stretched);
        let out = std::mem::take(&mut self.stretched);
        let r = self.feeder.push(&out);
        self.stretched = out;
        r
    }

    fn flush_stretch(&mut self) -> Result<()> {
        if let Some(mut st) = self.stretch.take() {
            self.stretched.clear();
            st.flush(&mut self.stretched);
            let out = std::mem::take(&mut self.stretched);
            let r = self.feeder.push(&out);
            self.stretched = out;
            r?;
        }
        Ok(())
    }

    /// Сброс после перемотки.
    fn reset(&mut self) {
        self.feeder.reset_buffers();
        self.stretch = None;
    }

    /// Всё поданное доходит до `out` (конец трека).
    fn finish(&mut self) -> Result<()> {
        self.flush_stretch()?;
        self.feeder.finish()
    }

    /// См. [`SampleFeeder::switch_source`]. При смене формата хвост скорости сливается первым.
    fn switch_source(&mut self, src_rate: u32, src_channels: usize) -> Result<u64> {
        if needs_feeder_rebuild((self.feeder.src_rate, self.feeder.src_channels), (src_rate, src_channels)) {
            self.flush_stretch()?;
        }
        self.feeder.switch_source(src_rate, src_channels)
    }

    fn take_out(&mut self) -> Vec<f32> {
        std::mem::take(&mut self.feeder.out)
    }

    /// Возвращает буфер (уже отданный) для повторного использования.
    fn give_back(&mut self, mut buf: Vec<f32>) {
        if self.feeder.out.is_empty() {
            buf.clear();
            self.feeder.out = buf;
        }
    }
}

/// Последняя ступень перед кольцом: эквалайзер и громкость (с плавным изменением).
/// Считает отданные в кольцо кадры с начала эпохи потока.
struct OutputStage {
    ramp: GainRamp,
    eq: EqState,
    rate: u32,
    channels: usize,
    samples_out: u64,
}

impl OutputStage {
    fn new(rate: u32, channels: usize, gain: f32) -> Self {
        Self {
            ramp: GainRamp::new(gain, gain_ramp_frames(rate)),
            eq: EqState::new(rate, channels),
            rate,
            channels: channels.max(1),
            samples_out: 0,
        }
    }

    fn frames(&self) -> u64 {
        self.samples_out / self.channels as u64
    }

    fn reset(&mut self, gain: f32) {
        self.samples_out = 0;
        self.ramp.snap(gain);
    }

    fn push(&mut self, samples: &[f32], producer: &mut Producer<f32>, shared: &DecoderWaitState, my_gen: u64) {
        self.samples_out += push_all_ring(samples, producer, shared, my_gen, &mut self.ramp, &mut self.eq, self.channels);
    }
}

/// Pushes interleaved samples into the ring, applying the current gain (volume, mute and track
/// gain) on the way. The gain is ramped per frame towards the latest target (see [`GainRamp`]),
/// so changes do not click. The equalizer runs first. `channels` is the interleaving width of
/// `samples`. Returns the number of samples written.
fn push_all_ring(
    mut samples: &[f32],
    producer: &mut Producer<f32>,
    shared: &DecoderWaitState,
    my_gen: u64,
    ramp: &mut GainRamp,
    eq: &mut EqState,
    channels: usize,
) -> u64 {
    ramp.set_target(shared.volume.gain());
    eq.sync(&shared.volume.eq);
    let eq_on = !eq.is_bypass();
    let channels = channels.max(1);
    let mut written = 0u64;
    // Position inside the current frame; the ramp advances once per frame, at its first sample.
    let mut phase = 0usize;
    let mut frame_gain = 0.0f32;
    while !samples.is_empty() && !shared.should_interrupt(my_gen) {
        let avail = producer.slots();
        if avail == 0 {
            thread::sleep(Duration::from_millis(15));
            continue;
        }
        let to_write = samples.len().min(avail);
        if let Ok(chunk) = producer.write_chunk_uninit(to_write) {
            chunk.fill_from_iter(samples[..to_write].iter().map(|s| {
                if phase == 0 {
                    frame_gain = ramp.next_frame_gain();
                }
                let x = if eq_on { eq.sample(phase, *s) } else { *s };
                phase = if phase + 1 == channels { 0 } else { phase + 1 };
                x * frame_gain
            }));
            samples = &samples[to_write..];
            written += to_write as u64;
        }
    }
    written
}

/// A track opened and probed ahead of time (`AudioEngine::preload`). Owned by the decoder thread
/// once it is handed over; becomes the current track at a gapless switch.
struct PreparedTrack {
    info: TrackInfo,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    src_rate: u32,
    src_channels: usize,
    /// Decoded samples of the first non-empty packet (already interleaved, source format).
    first_pcm: Vec<f32>,
    /// Track gain applied from the first sample of this track.
    track_gain: f32,
    /// Длительность кроссфейда при переходе на этот трек (0 — беспрерывный переход).
    crossfade_ms: u32,
    /// Растущий файл, если трек открыт во время загрузки (нужен для перечтения при перемотке).
    live: Option<Arc<LiveFile>>,
    /// Лимит обложек, с которым открыт трек: при перечтении при перемотке он тот же.
    limit_visual_bytes: Option<usize>,
}

/// A gapless switch the decoder has made: the new track starts at stream output frame `boundary`.
struct SwitchMark {
    boundary: u64,
    info: TrackInfo,
}

struct DecoderControl {
    running: bool,
    shutdown: bool,
    generation: u64,
    pending_seek_ms: Option<u64>,
    pending_reconfigure: Option<DecoderReconfigure>,
    /// Track to switch to at the end of the current one.
    preload: Option<PreparedTrack>,
    /// Switches already made by the decoder that playback has not reached yet (oldest first).
    switches: VecDeque<SwitchMark>,
    /// The decoder has taken `preload` and is handing over (between take and the mark push).
    switching: bool,
}

struct DecoderReconfigure {
    producer: Producer<f32>,
    dst_rate: u32,
    dst_channels: usize,
    seek_ms: Option<u64>,
    /// Эпоха потока, для которого запущен декодер (по ней фильтруются ошибки).
    epoch: u64,
}

struct DecoderWaitState {
    mu: Mutex<DecoderControl>,
    cv: Condvar,
    volume: Arc<VolumeControl>,
}

impl DecoderWaitState {
    /// Блокировка состояния. Паника в другом потоке, державшем замок, не должна ронять поток
    /// декодера или управления: состояние простое и остаётся согласованным.
    fn lock(&self) -> MutexGuard<'_, DecoderControl> {
        self.mu.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn new(volume: Arc<VolumeControl>) -> Self {
        Self {
            mu: Mutex::new(DecoderControl {
                running: false,
                shutdown: false,
                generation: 0,
                pending_seek_ms: None,
                pending_reconfigure: None,
                preload: None,
                switches: VecDeque::new(),
                switching: false,
            }),
            cv: Condvar::new(),
            volume,
        }
    }

    /// True while a gapless switch is being handed over or is not yet reflected in playback.
    /// The preload slot must not change then: its track is already being played.
    fn switch_busy(&self) -> bool {
        switch_in_flight(&self.lock())
    }

    fn set_preload(&self, next: Option<PreparedTrack>) {
        let mut g = self.lock();
        g.preload = next;
        self.cv.notify_all();
    }

    /// Ставит предзагрузку, только если переход не идёт. Проверка и запись под одним замком:
    /// декодер не может начать переход между ними. `false` — слот занят переходом, `next` не записан.
    fn set_preload_unless_busy(&self, next: PreparedTrack) -> bool {
        let mut g = self.lock();
        if switch_in_flight(&g) {
            return false;
        }
        g.preload = Some(next);
        self.cv.notify_all();
        true
    }

    /// Pops every recorded switch that playback has reached (`rendered >= boundary`), or all of
    /// them when `force` is set. Returns the newest popped switch.
    fn take_reached_switch(&self, rendered: u64, force: bool) -> Option<SwitchMark> {
        let mut g = self.lock();
        if force {
            // Декодер сейчас переходит на следующий трек: его отметка появится через миг. Ждём
            // конца перехода (с потолком, чтобы зависший декодер не заклинил управление).
            let deadline = Instant::now() + Duration::from_millis(500);
            while g.switching {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                g = self.cv.wait_timeout(g, left).unwrap_or_else(|e| e.into_inner()).0;
            }
        }
        let mut last = None;
        while let Some(front) = g.switches.front() {
            if !force && rendered < front.boundary {
                break;
            }
            last = g.switches.pop_front();
        }
        last
    }

    fn should_interrupt(&self, expected_gen: u64) -> bool {
        let g = self.lock();
        g.shutdown || !g.running || g.generation != expected_gen
    }

    fn set_paused(&self) {
        let mut g = self.lock();
        g.running = false;
        g.generation += 1;
        self.cv.notify_all();
    }

    fn reconfigure_and_run(&self, reconf: DecoderReconfigure) {
        let mut g = self.lock();
        // Перемотка уже в `reconf` (старт после паузы с позиции): отложенная перемотка с той же
        // позиции стала бы второй перемоткой подряд.
        if reconf.seek_ms.is_some() {
            g.pending_seek_ms = None;
        }
        g.pending_reconfigure = Some(reconf);
        g.running = true;
        g.generation += 1;
        self.cv.notify_all();
    }

    fn seek_while_paused(&self, pos_ms: u64) {
        let mut g = self.lock();
        g.pending_seek_ms = Some(pos_ms);
        g.generation += 1;
        self.cv.notify_all();
    }

    fn shutdown(&self) {
        let mut g = self.lock();
        g.shutdown = true;
        g.running = false;
        g.generation += 1;
        self.cv.notify_all();
    }
}

enum ControlMsg {
    Open {
        path: PathBuf,
        live: Option<Arc<LiveFile>>,
        reply: Sender<Result<TrackInfo>>,
    },
    Preload {
        path: PathBuf,
        track_gain: f32,
        crossfade_ms: u32,
        reply: Sender<Result<u64>>,
    },
    ClearPreload {
        reply: Sender<Result<()>>,
    },
    Play {
        reply: Sender<Result<()>>,
    },
    Pause {
        reply: Sender<Result<()>>,
    },
    Seek {
        position_ms: u64,
        reply: Sender<Result<()>>,
    },
    Stop {
        reply: Sender<Result<()>>,
    },
    StreamLost {
        epoch: u64,
        kind: StreamLossKind,
        message: String,
    },
    DeviceTopologyChanged,
    SetSpeed {
        speed: f32,
    },
    SetOutputDevice {
        name: Option<String>,
        reply: Sender<Result<()>>,
    },
    ListOutputDevices {
        reply: Sender<Vec<String>>,
    },
    GetTelemetry {
        reply: Sender<EngineTelemetry>,
    },
    Shutdown,
}

/// Per-stream error de-duplication: a burst of device-loss errors from one cpal stream
/// produces exactly one `StreamLost` control message.
struct StreamEpisodeGuard {
    epoch: u64,
    reported: AtomicBool,
    suppressed: AtomicU64,
    dedup_total: Arc<AtomicU64>,
    ctrl_tx: Mutex<Sender<ControlMsg>>,
}

impl StreamEpisodeGuard {
    fn handle_error(&self, kind: CpalErrorKind, message: String) {
        let classified = classify_stream_error(kind, &message);
        if classified.is_device_loss() {
            if !self.reported.swap(true, Ordering::AcqRel) {
                log::warn!("cpal stream error: {message}");
                {
                    let tx = self.ctrl_tx.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = tx.send(ControlMsg::StreamLost {
                        epoch: self.epoch,
                        kind: classified,
                        message,
                    });
                }
            } else {
                self.suppressed.fetch_add(1, Ordering::Relaxed);
                self.dedup_total.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            log::error!("cpal fatal stream error: {message}");
            let tx = self.ctrl_tx.lock().unwrap_or_else(|e| e.into_inner());
            let _ = tx.send(ControlMsg::StreamLost {
                epoch: self.epoch,
                kind: classified,
                message,
            });
        }
    }
}

#[derive(Clone)]
struct StreamSharedTelemetry {
    /// Track whose output stream this is.
    seq: u64,
    t_play_start: Arc<Mutex<Option<Instant>>>,
    first_sound_recorded: Arc<AtomicBool>,
    first_sound_ns: Arc<AtomicU64>,
    underruns: Arc<AtomicU64>,
    device_starvations: Arc<AtomicU64>,
    /// Frames rendered by the output callback since the stream epoch started.
    epoch_frames_rendered: Arc<AtomicU64>,
    /// Stream frame at which the current track starts (0 until a gapless switch).
    /// Position is `anchor + (rendered - frames_base)`.
    frames_base: Arc<AtomicU64>,
    decode_eof: Arc<AtomicBool>,
    dedup_total: Arc<AtomicU64>,
}

impl StreamSharedTelemetry {
    fn new(seq: u64) -> Self {
        Self {
            seq,
            t_play_start: Arc::new(Mutex::new(None)),
            first_sound_recorded: Arc::new(AtomicBool::new(false)),
            first_sound_ns: Arc::new(AtomicU64::new(0)),
            underruns: Arc::new(AtomicU64::new(0)),
            device_starvations: Arc::new(AtomicU64::new(0)),
            epoch_frames_rendered: Arc::new(AtomicU64::new(0)),
            frames_base: Arc::new(AtomicU64::new(0)),
            decode_eof: Arc::new(AtomicBool::new(false)),
            dedup_total: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Restarts the frame count of a new stream epoch (new stream, seek, pause, stop).
    fn reset_epoch(&self) {
        self.frames_base.store(0, Ordering::Release);
        self.epoch_frames_rendered.store(0, Ordering::Release);
    }
}

struct OpenedTrack {
    info: TrackInfo,
    decoder_wait: Arc<DecoderWaitState>,
    decoder_thread: Option<JoinHandle<Result<()>>>,
    /// Растущий файл, если трек читается по мере загрузки.
    live: Option<Arc<LiveFile>>,
}

impl OpenedTrack {
    fn shutdown(&mut self) {
        // Сначала будим читателя, который может ждать сеть внутри декодера, иначе join зависнет.
        if let Some(feed) = &self.live {
            feed.abort_readers();
        }
        self.decoder_wait.shutdown();
        if let Some(h) = self.decoder_thread.take() {
            let _ = h.join();
        }
    }
}

/// Facts about the currently negotiated output stream, kept after the stream is dropped
/// (for example during pause) so telemetry stays meaningful.
#[derive(Debug, Clone)]
struct OutputInfo {
    device_name: String,
    sample_rate: u32,
    channels: usize,
    cpal_setup_ms: f64,
    resampler_active: bool,
    resampler_label: String,
}

impl Default for OutputInfo {
    fn default() -> Self {
        Self {
            device_name: String::from("<none>"),
            sample_rate: 48_000,
            channels: 2,
            cpal_setup_ms: 0.0,
            resampler_active: false,
            resampler_label: String::from("none"),
        }
    }
}

struct StartedStream {
    stream: Stream,
    info: OutputInfo,
}

/// Handle to the audio engine. All methods take `&self` and forward commands to the
/// control thread, so it can be shared behind `Arc` or used through [`crate::AudioBackend`].
pub struct AudioEngine {
    ctrl_tx: Sender<ControlMsg>,
    ctrl_thread: Option<JoinHandle<()>>,
    events: Mutex<Option<Receiver<AudioEvent>>>,
    volume: Arc<VolumeControl>,
}

impl AudioEngine {
    pub fn new(config: EngineConfig) -> Result<Self> {
        let (ctrl_tx, ctrl_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let volume = Arc::new(VolumeControl::new());
        let ctrl_tx_loop = ctrl_tx.clone();
        let volume_loop = Arc::clone(&volume);

        let ctrl_thread = thread::Builder::new()
            .name("audio-engine-ctrl".to_string())
            .spawn(move || run_control_loop(config, ctrl_rx, ctrl_tx_loop, event_tx, volume_loop))
            .context("failed to spawn audio engine control thread")?;

        Ok(Self {
            ctrl_tx,
            ctrl_thread: Some(ctrl_thread),
            events: Mutex::new(Some(event_rx)),
            volume,
        })
    }

    /// Takes ownership of the event receiver. Returns `None` after the first call.
    pub fn take_events(&self) -> Option<Receiver<AudioEvent>> {
        self.events.lock().ok().and_then(|mut slot| slot.take())
    }

    fn request<T>(&self, build: impl FnOnce(Sender<T>) -> ControlMsg) -> Result<T> {
        let (tx, rx) = mpsc::channel();
        self.ctrl_tx
            .send(build(tx))
            .map_err(|_| anyhow!("audio engine control thread stopped"))?;
        rx.recv().context("audio engine dropped reply")
    }

    pub fn open(&self, path: impl AsRef<Path>) -> Result<TrackInfo> {
        let path = path.as_ref().to_path_buf();
        self.request(|reply| ControlMsg::Open { path, live: None, reply })?
    }

    /// Открывает файл, который ещё догружается (`.part`), и читает его через `feed`: декодер ждёт
    /// данные по мере записи. Закрытие трека прерывает ожидание (см. [`LiveFile::abort_readers`]).
    pub fn open_live(&self, path: impl AsRef<Path>, feed: Arc<LiveFile>) -> Result<TrackInfo> {
        let path = path.as_ref().to_path_buf();
        self.request(|reply| ControlMsg::Open { path, live: Some(feed), reply })?
    }

    pub fn play(&self) -> Result<()> {
        self.request(|reply| ControlMsg::Play { reply })?
    }

    pub fn pause(&self) -> Result<()> {
        self.request(|reply| ControlMsg::Pause { reply })?
    }

    pub fn seek(&self, position_ms: u64) -> Result<()> {
        self.request(|reply| ControlMsg::Seek { position_ms, reply })?
    }

    pub fn stop(&self) -> Result<()> {
        self.request(|reply| ControlMsg::Stop { reply })?
    }

    /// Sets output volume in `0.0..=1.0` (values outside are clamped; NaN becomes 0.0).
    /// Takes effect in the decoder thread, so it reaches the speakers after the ring-buffer
    /// latency (up to `RING_DURATION_MS`).
    pub fn set_volume(&self, volume: f32) {
        self.volume.set_volume(volume);
    }

    pub fn set_muted(&self, muted: bool) {
        self.volume.set_muted(muted);
    }

    /// Per-track linear gain factor (for example ReplayGain), default 1.0. The effective gain is
    /// `muted ? 0 : volume * track_gain`. NaN becomes 0.0; the value is clamped to `0.0..=16.0`.
    /// Changes are ramped over about 20 ms in the decoder thread.
    pub fn set_track_gain(&self, gain: f32) {
        self.volume.set_track_gain(gain);
    }

    /// Equalizer settings (values clamped to `±EQ_MAX_DB`). Taken up by the decoder at its next
    /// block, so they reach the speakers after the ring-buffer latency.
    pub fn set_equalizer(&self, settings: EqSettings) {
        self.volume.eq.set(settings);
    }

    /// Opens `path` and decodes its first packet now, so the decoder can switch to it at the end of
    /// the current track without restarting the output stream (gapless playback). `track_gain` is
    /// the track's linear gain from its first sample (NaN becomes 0.0; clamped like
    /// [`AudioEngine::set_track_gain`]). Replaces any earlier preload. Any `open`, `seek` or
    /// `stop` clears the preload. Errors if no track is open or `path` cannot be probed.
    ///
    /// The switch emits [`AudioEvent::TrackChanged`] when playback reaches the boundary. While a
    /// switch is in flight this fails with [`SWITCH_BUSY`] and leaves the slot unchanged.
    ///
    /// `crossfade_ms > 0`: переход идёт кроссфейдом этой длины — следующий трек начинает звучать
    /// за `crossfade_ms` до конца текущего (если длина текущего известна), иначе беспрерывно.
    pub fn preload(&self, path: impl AsRef<Path>, track_gain: f32, crossfade_ms: u32) -> Result<u64> {
        let path = path.as_ref().to_path_buf();
        self.request(|reply| ControlMsg::Preload { path, track_gain, crossfade_ms, reply })?
    }

    /// Скорость воспроизведения `SPEED_MIN..=SPEED_MAX` с сохранением тона (1.0 — обычная).
    /// Позиция и длительность остаются во времени трека.
    pub fn set_speed(&self, speed: f32) {
        let _ = self.ctrl_tx.send(ControlMsg::SetSpeed { speed });
    }

    /// Устройство вывода по имени (`None` — системное по умолчанию). Если устройства с таким
    /// именем нет, играет устройство по умолчанию. Во время игры поток переоткрывается с той же
    /// позиции.
    pub fn set_output_device(&self, name: Option<String>) -> Result<()> {
        self.request(|reply| ControlMsg::SetOutputDevice { name, reply })?
    }

    /// Имена доступных устройств вывода.
    pub fn output_devices(&self) -> Result<Vec<String>> {
        self.request(|reply| ControlMsg::ListOutputDevices { reply })
    }

    /// Drops a preload set by [`AudioEngine::preload`], if any. Fails with [`SWITCH_BUSY`] while a
    /// gapless switch is in flight (the slot is then left as it was).
    pub fn clear_preload(&self) -> Result<()> {
        self.request(|reply| ControlMsg::ClearPreload { reply })?
    }

    pub fn telemetry_snapshot(&self) -> Result<EngineTelemetry> {
        self.request(|reply| ControlMsg::GetTelemetry { reply })
    }

    pub fn shutdown(&mut self) {
        let _ = self.ctrl_tx.send(ControlMsg::Shutdown);
        if let Some(h) = self.ctrl_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Перематывает демультиплексор и сбрасывает декодер. `false`, если демультиплексор не умеет
/// прыгать (например, растущий файл, чья длина ещё неизвестна): тогда позицию надо брать иначе.
fn seek_format_and_decoder(
    format: &mut Box<dyn FormatReader>,
    decoder: &mut Box<dyn AudioDecoder>,
    track_id: u32,
    position_ms: u64,
) -> bool {
    let Some(time) = Time::try_new(
        (position_ms / 1000) as i64,
        ((position_ms % 1000) * 1_000_000) as u32,
    ) else {
        return false;
    };
    let sought = format
        .seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time,
                track_id: Some(track_id),
            },
        )
        .is_ok();
    if sought {
        decoder.reset();
    }
    sought
}

/// Открытый для чтения трек в потоке декодера.
struct Source {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    src_rate: u32,
    src_channels: usize,
    /// Декодировано кадров источника от начала трека (с учётом перемотки).
    pos_frames: u64,
    /// Длина трека в кадрах источника, если известна.
    duration_frames: Option<u64>,
    /// Файл трека и растущий источник (если трек играет по мере загрузки): нужны, чтобы
    /// перечитать трек, когда демультиплексор не может прыгнуть.
    path: PathBuf,
    live: Option<Arc<LiveFile>>,
    limit_visual_bytes: Option<usize>,
}

impl Source {
    fn from_prepared(p: &mut Option<PreparedTrack>) -> Option<(Self, TrackInfo, Vec<f32>, f32, u32)> {
        let p = p.take()?;
        let duration_frames = p.info.duration_ms.map(|ms| ms * u64::from(p.src_rate) / 1000);
        let pos = (p.first_pcm.len() / p.src_channels.max(1)) as u64;
        let path = p.info.path.clone();
        Some((
            Self {
                format: p.format,
                decoder: p.decoder,
                track_id: p.track_id,
                src_rate: p.src_rate,
                src_channels: p.src_channels,
                pos_frames: pos,
                duration_frames,
                path,
                live: p.live,
                limit_visual_bytes: p.limit_visual_bytes,
            },
            p.info,
            p.first_pcm,
            p.track_gain,
            p.crossfade_ms,
        ))
    }

    /// Перематывает трек. Если демультиплексор отказал, трек открывается заново и читается до
    /// нужной позиции. Так звук и позиция, которую видит пользователь, не расходятся: иначе
    /// декодер продолжал бы играть со старого места, а полоска показывала бы новое.
    fn seek(&mut self, position_ms: u64) {
        let target_frames = position_ms * u64::from(self.src_rate) / 1000;
        if seek_format_and_decoder(&mut self.format, &mut self.decoder, self.track_id, position_ms) {
            self.pos_frames = target_frames;
            return;
        }
        log::warn!("перемотка демультиплексором не удалась, трек читается заново до {position_ms} мс");
        match self.reopen_and_skip(target_frames) {
            Ok(pos) => self.pos_frames = pos,
            Err(e) => log::error!("перемотка не выполнена, позиция может не совпасть со звуком: {e:#}"),
        }
    }

    /// Открывает трек заново и пропускает кадры до `target_frames`. Возвращает позицию, до которой
    /// дошли (кратно пакету: последний пакет целиком уходит в пропуск, отставание ≤ одного пакета).
    fn reopen_and_skip(&mut self, target_frames: u64) -> Result<u64> {
        let PreparedTrack { mut format, mut decoder, track_id, src_channels, first_pcm, .. } =
            prepare_track(&self.path, self.limit_visual_bytes, self.live.clone())?;
        let ch = src_channels.max(1);
        // Первый пакет уже декодирован при открытии: он лежит в начале трека.
        let mut pos = (first_pcm.len() / ch) as u64;
        let mut scratch: Vec<f32> = Vec::new();
        while pos < target_frames {
            let Some(pkt) = format.next_packet()? else { break };
            if pkt.track_id != track_id {
                continue;
            }
            match decoder.decode(&pkt) {
                Ok(buf) => {
                    buf.copy_to_vec_interleaved(&mut scratch);
                    pos += (scratch.len() / ch) as u64;
                }
                Err(SymphoniaError::DecodeError(_)) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        self.format = format;
        self.decoder = decoder;
        self.track_id = track_id;
        Ok(pos)
    }

    /// Следующий пакет этого трека: `Ok(Some(pcm))`, `Ok(None)` в конце, ошибка демультиплексора
    /// или декодера (кроме повреждённого пакета, который пропускается).
    fn next_pcm(&mut self, pcm: &mut Vec<f32>) -> std::result::Result<Option<()>, String> {
        loop {
            match self.format.next_packet() {
                Ok(Some(pkt)) => {
                    if pkt.track_id != self.track_id {
                        continue;
                    }
                    match self.decoder.decode(&pkt) {
                        Ok(buf) => {
                            if buf.is_empty() {
                                continue;
                            }
                            buf.copy_to_vec_interleaved(pcm);
                            self.pos_frames += (pcm.len() / self.src_channels.max(1)) as u64;
                            return Ok(Some(()));
                        }
                        Err(SymphoniaError::DecodeError(_)) => continue,
                        Err(e) => return Err(format!("decode error: {e}")),
                    }
                }
                Ok(None) => return Ok(None),
                Err(e) => return Err(format!("demux error: {e}")),
            }
        }
    }
}

/// Идущий кроссфейд: текущий трек затухает, следующий нарастает (равная мощность).
struct Crossfade {
    next: Source,
    chain: Chain,
    /// Отсчёты следующего трека в формате вывода, ещё не смешанные.
    pending: Vec<f32>,
    /// Длина перехода и сколько уже смешано, кадры вывода.
    total: u64,
    done: u64,
    /// Множитель громкости следующего трека относительно текущего (их ReplayGain разный).
    rel_gain: f32,
    next_gain: f32,
    cur_ended: bool,
    next_ended: bool,
    generation: u64,
    /// Рабочие буферы шага (PCM следующего трека, смешанный блок): живут весь переход, без выделений на блок.
    scratch: Vec<f32>,
    mixed: Vec<f32>,
}

/// Состояние потока декодера.
struct DecoderLoop {
    cur: Source,
    resampler_mode: ResamplerMode,
    wait_state: Arc<DecoderWaitState>,
    tel: StreamSharedTelemetry,
    ctrl_tx: Sender<ControlMsg>,
    pkt_pcm: Vec<f32>,
    has_initial: bool,
    producer: Option<Producer<f32>>,
    chain: Option<Chain>,
    stage: Option<OutputStage>,
    xfade: Option<Crossfade>,
    /// Эпоха потока, который обслуживает декодер (0 — потока ещё нет).
    epoch: u64,
}

impl DecoderLoop {
    fn fatal(&self, message: String) {
        // Незавершённый переход (ошибка посреди него) больше не закончится: снимаем флаг, иначе
        // управляющий поток ждал бы его перед следующей командой.
        self.wait_state.lock().switching = false;
        self.wait_state.cv.notify_all();
        let _ = self.ctrl_tx.send(ControlMsg::StreamLost {
            epoch: self.epoch,
            kind: StreamLossKind::FatalBackend,
            message,
        });
        self.wait_state.set_paused();
    }

    /// Отдаёт готовый выход цепочки текущего трека в кольцо.
    fn flush_chain(&mut self, my_gen: u64) {
        let (Some(chain), Some(stage), Some(producer)) = (self.chain.as_mut(), self.stage.as_mut(), self.producer.as_mut())
        else {
            return;
        };
        let out = chain.take_out();
        stage.push(&out, producer, &self.wait_state, my_gen);
        chain.give_back(out);
    }

    /// Следующий трек становится текущим. `push_rest`: досмешанный хвост уходит в кольцо
    /// (при прерывании — перемотка, пауза — отбрасывается).
    fn complete_crossfade(&mut self, my_gen: u64, push_rest: bool) {
        let Some(x) = self.xfade.take() else { return };
        self.cur = x.next;
        self.chain = Some(x.chain);
        self.wait_state.volume.set_track_gain(x.next_gain);
        if let Some(stage) = self.stage.as_mut() {
            // Хвост смешивался с поправкой на ReplayGain следующего трека: громкость не прыгает.
            stage.ramp.snap(self.wait_state.volume.gain());
            if push_rest && let Some(producer) = self.producer.as_mut() {
                stage.push(&x.pending, producer, &self.wait_state, my_gen);
            }
        }
    }

    /// Пора ли начинать кроссфейд (после очередного пакета текущего трека).
    fn maybe_start_crossfade(&mut self, my_gen: u64) -> Result<()> {
        if self.xfade.is_some() {
            return Ok(());
        }
        // Текущий трек с нулевым усилением (ReplayGain 0) уже беззвучен: кроссфейд смешал бы
        // следующий трек в тишину. Без кроссфейда переход сделает обычная смена трека с нарастанием.
        if self.wait_state.volume.track_gain() <= 0.0 {
            return Ok(());
        }
        let Some(duration) = self.cur.duration_frames else { return Ok(()) };
        let (Some(stage), Some(_)) = (self.stage.as_ref(), self.chain.as_ref()) else { return Ok(()) };
        let speed = f64::from(self.wait_state.volume.speed());
        let remaining = duration.saturating_sub(self.cur.pos_frames);
        let mut prepared = {
            let mut g = self.wait_state.lock();
            let Some(p) = g.preload.as_ref() else { return Ok(()) };
            let need = f64::from(p.crossfade_ms) * f64::from(self.cur.src_rate) / 1000.0 * speed;
            if p.crossfade_ms == 0 || remaining as f64 > need || g.generation != my_gen || !g.running {
                return Ok(());
            }
            g.switching = true;
            g.preload.take()
        };
        let Some((next, info, first_pcm, next_gain, crossfade_ms)) = Source::from_prepared(&mut prepared) else {
            return Ok(());
        };
        let boundary = stage.frames();
        let (rate, channels) = (stage.rate, stage.channels);
        let mut chain = match Chain::new(next.src_rate, rate, next.src_channels, channels, self.resampler_mode) {
            Ok(c) => c,
            Err(e) => {
                let mut g = self.wait_state.lock();
                g.switching = false;
                self.wait_state.cv.notify_all();
                return Err(e);
            }
        };
        chain.feeder.base_frames = boundary;
        if let Err(e) = chain.push(&first_pcm, speed as f32) {
            // Переход не состоялся: без сброса флага предзагрузка заблокировалась бы навсегда.
            self.wait_state.lock().switching = false;
            self.wait_state.cv.notify_all();
            return Err(e);
        }
        let pending = chain.take_out();
        let remaining_out = remaining as f64 * f64::from(rate) / f64::from(self.cur.src_rate) / speed;
        let total = (f64::from(crossfade_ms) * f64::from(rate) / 1000.0).min(remaining_out).max(1.0) as u64;
        let cur_gain = self.wait_state.volume.track_gain().max(1e-6);
        self.xfade = Some(Crossfade {
            next,
            chain,
            pending,
            total,
            done: 0,
            rel_gain: next_gain / cur_gain,
            next_gain,
            cur_ended: false,
            next_ended: false,
            generation: my_gen,
            scratch: Vec::new(),
            mixed: Vec::new(),
        });
        self.tel.decode_eof.store(false, Ordering::Release);
        let mut g = self.wait_state.lock();
        g.switches.push_back(SwitchMark { boundary, info });
        g.switching = false;
        self.wait_state.cv.notify_all();
        Ok(())
    }

    /// Один шаг кроссфейда: блок текущего трека смешивается с таким же блоком следующего.
    fn crossfade_step(&mut self, my_gen: u64) -> Result<()> {
        let speed = self.wait_state.volume.speed();
        let (Some(chain), Some(stage), Some(producer), Some(x)) =
            (self.chain.as_mut(), self.stage.as_mut(), self.producer.as_mut(), self.xfade.as_mut())
        else {
            return Ok(());
        };
        let ch = stage.channels;
        let cur_out = if x.cur_ended {
            vec![0.0f32; RESAMPLE_CHUNK_FRAMES * ch]
        } else {
            match self.cur.next_pcm(&mut self.pkt_pcm) {
                Ok(Some(())) => {
                    chain.push(&self.pkt_pcm, speed)?;
                }
                // Конец (или поломка) затухающего трека: дальше он — тишина.
                Ok(None) | Err(_) => {
                    x.cur_ended = true;
                    chain.finish()?;
                }
            }
            chain.take_out()
        };
        while x.pending.len() < cur_out.len() && !x.next_ended {
            match x.next.next_pcm(&mut x.scratch) {
                Ok(Some(())) => {
                    x.chain.push(&x.scratch, speed)?;
                    let out = x.chain.take_out();
                    x.pending.extend_from_slice(&out);
                    x.chain.give_back(out);
                }
                Ok(None) | Err(_) => {
                    x.next_ended = true;
                    x.chain.finish()?;
                    let out = x.chain.take_out();
                    x.pending.extend_from_slice(&out);
                    x.chain.give_back(out);
                }
            }
        }
        let frames = cur_out.len() / ch;
        let mut mixed = std::mem::take(&mut x.mixed);
        mixed.clear();
        for f in 0..frames {
            let t = ((x.done + f as u64) as f32 / x.total as f32).min(1.0);
            let angle = t * std::f32::consts::FRAC_PI_2;
            let (fade_out, fade_in) = (angle.cos(), angle.sin() * x.rel_gain);
            for c in 0..ch {
                let i = f * ch + c;
                let next = x.pending.get(i).copied().unwrap_or(0.0);
                mixed.push(cur_out[i] * fade_out + next * fade_in);
            }
        }
        x.done += frames as u64;
        let used = cur_out.len().min(x.pending.len());
        x.pending.drain(..used);
        stage.push(&mixed, producer, &self.wait_state, my_gen);
        x.mixed = mixed;
        if !x.cur_ended {
            chain.give_back(cur_out);
        }
        if x.done >= x.total {
            self.complete_crossfade(my_gen, true);
        }
        Ok(())
    }

    /// Поток декодера. Ошибка цикла (ресемплер, кроссфейд, переход) ставит трек на паузу с
    /// сообщением, а не тихо завершает поток: иначе звук пропадает, а интерфейс показывает «играет».
    fn run(mut self) -> Result<()> {
        let result = self.run_loop();
        if let Err(e) = &result {
            self.fatal(format!("{e:#}"));
        }
        result
    }

    fn run_loop(&mut self) -> Result<()> {
        loop {
            let (my_gen, seek_req, reconf_req, running) = {
                let mut g = self.wait_state.lock();
                loop {
                    if g.shutdown {
                        return Ok(());
                    }
                    if g.running || g.pending_seek_ms.is_some() {
                        let reconf = if g.running { g.pending_reconfigure.take() } else { None };
                        let seek = g.pending_seek_ms.take();
                        break (g.generation, seek, reconf, g.running);
                    }
                    g = self.wait_state.cv.wait(g).unwrap();
                }
            };

            // Перемотка, пауза или новый поток посреди кроссфейда: переход завершается сразу
            // (управляющий поток уже считает следующий трек текущим).
            if self.xfade.as_ref().is_some_and(|x| x.generation != my_gen) {
                self.complete_crossfade(my_gen, false);
            }

            if let Some(reconf) = reconf_req {
                if let Some(seek_ms) = reconf.seek_ms {
                    self.cur.seek(seek_ms);
                    self.has_initial = false;
                    self.tel.decode_eof.store(false, Ordering::Release);
                }
                self.producer = Some(reconf.producer);
                self.epoch = reconf.epoch;
                self.chain = Some(Chain::new(
                    self.cur.src_rate,
                    reconf.dst_rate,
                    self.cur.src_channels,
                    reconf.dst_channels,
                    self.resampler_mode,
                )?);
                // A new track starts at its target gain: no ramp from silence.
                self.stage = Some(OutputStage::new(reconf.dst_rate, reconf.dst_channels, self.wait_state.volume.gain()));
            }

            // Перемотка — вне блокировки: у растущего файла чтение может ждать сеть.
            if let Some(seek_ms) = seek_req {
                self.cur.seek(seek_ms);
                self.has_initial = false;
                self.tel.decode_eof.store(false, Ordering::Release);
                let gain = self.wait_state.volume.gain();
                if let Some(c) = self.chain.as_mut() {
                    c.reset();
                }
                if let Some(st) = self.stage.as_mut() {
                    st.reset(gain);
                }
            }
            if !running {
                continue;
            }

            if self.producer.is_none() || self.chain.is_none() || self.stage.is_none() {
                self.wait_state.set_paused();
                continue;
            }

            if self.has_initial {
                self.has_initial = false;
                let speed = self.wait_state.volume.speed();
                self.chain.as_mut().expect("chain").push(&self.pkt_pcm, speed)?;
                self.flush_chain(my_gen);
                continue;
            }

            if self.wait_state.should_interrupt(my_gen) {
                continue;
            }

            if self.xfade.is_some() {
                self.crossfade_step(my_gen)?;
                continue;
            }

            match self.cur.next_pcm(&mut self.pkt_pcm) {
                Ok(Some(())) => {
                    let speed = self.wait_state.volume.speed();
                    self.chain.as_mut().expect("chain").push(&self.pkt_pcm, speed)?;
                    self.flush_chain(my_gen);
                    self.maybe_start_crossfade(my_gen)?;
                }
                Ok(None) => {
                    // End of the current track. A preloaded successor takes over in place:
                    // the stream keeps running and its samples follow this track's tail.
                    let mut next = {
                        let mut g = self.wait_state.lock();
                        let taken = g.preload.take();
                        g.switching |= taken.is_some();
                        taken
                    };
                    if next.is_none() {
                        // No successor yet: drain the resampler so the tail reaches the ring,
                        // then sleep until Seek/Stop/Open/Shutdown or a late preload.
                        self.chain.as_mut().expect("chain").finish()?;
                        self.flush_chain(my_gen);
                        self.tel.decode_eof.store(true, Ordering::Release);
                        let mut g = self.wait_state.lock();
                        loop {
                            if g.shutdown || g.generation != my_gen || !g.running {
                                break;
                            }
                            if let Some(p) = g.preload.take() {
                                g.switching = true;
                                next = Some(p);
                                break;
                            }
                            g = self.wait_state.cv.wait(g).unwrap();
                        }
                    }
                    if let Some((src, info, first_pcm, gain, _)) = Source::from_prepared(&mut next) {
                        let boundary =
                            self.chain.as_mut().expect("chain").switch_source(src.src_rate, src.src_channels)?;
                        self.flush_chain(my_gen);
                        self.cur = src;
                        // Samples pushed from now on belong to the next track.
                        self.wait_state.volume.set_track_gain(gain);
                        self.tel.decode_eof.store(false, Ordering::Release);
                        let mut g = self.wait_state.lock();
                        g.switches.push_back(SwitchMark { boundary, info });
                        g.switching = false;
                        self.wait_state.cv.notify_all();
                        self.pkt_pcm = first_pcm;
                        self.has_initial = true;
                    }
                }
                Err(message) => self.fatal(message),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_decoder_thread(
    prepared: PreparedTrack,
    resampler_mode: ResamplerMode,
    wait_state: Arc<DecoderWaitState>,
    tel: StreamSharedTelemetry,
    mmcss_active_flag: Arc<AtomicBool>,
    ctrl_tx: Sender<ControlMsg>,
) -> Result<JoinHandle<Result<()>>> {
    thread::Builder::new()
        .name("audio-decode".to_string())
        .spawn(move || -> Result<()> {
            let _mmcss_guard = MmcssGuard::enter_pro_audio();
            if _mmcss_guard.is_some() {
                mmcss_active_flag.store(true, Ordering::Relaxed);
            }
            let Some((cur, _info, first_pcm, _gain, _)) = Source::from_prepared(&mut Some(prepared)) else {
                return Ok(());
            };
            let has_initial = !first_pcm.is_empty();
            DecoderLoop {
                cur,
                resampler_mode,
                wait_state,
                tel,
                ctrl_tx,
                pkt_pcm: first_pcm,
                has_initial,
                producer: None,
                chain: None,
                stage: None,
                xfade: None,
                epoch: 0,
            }
            .run()
        })
        .context("failed to spawn decoder thread")
}

/// Builds (but does not start) a cpal output stream for `channels`. Returns the stream and
/// its setup time in milliseconds. The ring consumer is moved into the data callback.
fn build_output_stream(
    device: &cpal::Device,
    channels: u16,
    sample_rate: u32,
    mut consumer: Consumer<f32>,
    tel: &StreamSharedTelemetry,
    episode_guard: Arc<StreamEpisodeGuard>,
    event_tx: Sender<AudioEvent>,
) -> Result<(Stream, f64)> {
    let t_setup = Instant::now();
    let dst_channels = usize::from(channels);
    let stream_cfg = StreamConfig {
        channels,
        sample_rate,
        buffer_size: BufferSize::Fixed(sample_rate * DEVICE_BUFFER_MS / 1000),
    };

    let t_play_start_arc = Arc::clone(&tel.t_play_start);
    let fs_rec_cb = Arc::clone(&tel.first_sound_recorded);
    let fs_ns_cb = Arc::clone(&tel.first_sound_ns);
    let underruns_cb = Arc::clone(&tel.underruns);
    let starvations_cb = Arc::clone(&tel.device_starvations);
    // Первый вызов просит весь буфер устройства; такой же запрос позже значит, что буфер опустел.
    let mut device_buffer_len = 0usize;
    let mut started = false;
    let epoch_frames_cb = Arc::clone(&tel.epoch_frames_rendered);
    let eof_cb = Arc::clone(&tel.decode_eof);
    let setup_ms_cell = Arc::new(AtomicU64::new(0));
    let setup_ms_cb = Arc::clone(&setup_ms_cell);
    let seq_cb = tel.seq;

    let stream = device
        .build_output_stream(
            stream_cfg,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                // cpal не повышает приоритет своего потока: без этого игра его вытесняет.
                crate::mmcss::boost_current_thread_once();
                let needed = data.len();
                let avail = consumer.slots();
                if device_buffer_len == 0 {
                    device_buffer_len = needed;
                } else if needed >= device_buffer_len {
                    starvations_cb.fetch_add(1, Ordering::Relaxed);
                }
                // Начинаем, когда декодер набрал весь запрос: иначе после первых миллисекунд была бы дыра.
                if !started && avail < needed && !eof_cb.load(Ordering::Acquire) {
                    data.fill(0.0);
                    return;
                }
                started = true;

                if avail == 0 {
                    data.fill(0.0);
                    if fs_rec_cb.load(Ordering::Relaxed) && !eof_cb.load(Ordering::Acquire) {
                        underruns_cb.fetch_add(1, Ordering::Relaxed);
                    }
                    return;
                }

                let take = needed.min(avail);
                let Ok(chunk) = consumer.read_chunk(take) else {
                    data.fill(0.0);
                    return;
                };
                let (s1, s2) = chunk.as_slices();
                let n1 = s1.len();
                data[..n1].copy_from_slice(s1);
                if !s2.is_empty() {
                    data[n1..n1 + s2.len()].copy_from_slice(s2);
                }
                chunk.commit_all();

                if take < needed {
                    data[take..].fill(0.0);
                    if fs_rec_cb.load(Ordering::Relaxed) && !eof_cb.load(Ordering::Acquire) {
                        underruns_cb.fetch_add(1, Ordering::Relaxed);
                    }
                }

                let frames_done = (take / dst_channels.max(1)) as u64;
                epoch_frames_cb.fetch_add(frames_done, Ordering::Relaxed);

                if !fs_rec_cb.swap(true, Ordering::AcqRel) {
                    // One-shot per track: the lock is taken only once, on first sound.
                    let ns = t_play_start_arc
                        .lock()
                        .ok()
                        .and_then(|g| *g)
                        .map(|t0| Instant::now().saturating_duration_since(t0).as_nanos() as u64)
                        .unwrap_or(0);
                    fs_ns_cb.store(ns, Ordering::Release);
                    let setup_ms = f64::from_bits(setup_ms_cb.load(Ordering::Acquire));
                    let _ = event_tx.send(AudioEvent::FirstSound {
                        seq: seq_cb,
                        first_sound_ms: ns as f64 / 1_000_000.0,
                        cpal_setup_ms: setup_ms,
                    });
                }
            },
            move |err| {
                let msg = format!("{err:?}: {err}");
                episode_guard.handle_error(err.kind(), msg);
            },
            None,
        )
        .context("failed to build cpal output stream")?;

    let setup_ms = t_setup.elapsed().as_secs_f64() * 1000.0;
    setup_ms_cell.store(setup_ms.to_bits(), Ordering::Release);
    Ok((stream, setup_ms))
}

/// Opens the default output device. Tries `preferred_channels` first and falls back to the
/// device default channel count if cpal rejects the configuration. The sample rate is always
/// the device default. The ring buffer is created per attempt, so a failed attempt does not
/// leave a consumer behind.
fn open_default_output_stream(
    config: &EngineConfig,
    tel: &StreamSharedTelemetry,
    episode_guard: &Arc<StreamEpisodeGuard>,
    event_tx: &Sender<AudioEvent>,
) -> Result<(StreamOpened, Producer<f32>)> {
    let device = pick_output_device(config.output_device.as_deref())
        .context("DeviceNotAvailable: no default cpal output device available")?;
    let device_name = device_name(&device);

    let default_cfg = device
        .default_output_config()
        .context("failed to query default output config")?;
    if default_cfg.sample_format() != SampleFormat::F32 {
        return Err(anyhow!(
            "default device sample format is {:?}, expected F32",
            default_cfg.sample_format()
        ));
    }
    let sample_rate = default_cfg.sample_rate();
    let default_channels = default_cfg.channels();

    let mut candidates = vec![config.preferred_channels.unwrap_or(default_channels)];
    if !candidates.contains(&default_channels) {
        candidates.push(default_channels);
    }

    let mut last_err: Option<anyhow::Error> = None;
    for channels in candidates {
        let ring_frames = (sample_rate as usize * RING_DURATION_MS) / 1000;
        let ring_capacity = (ring_frames * usize::from(channels)).max(MIN_RING_SAMPLES);
        let (producer, consumer) = RingBuffer::<f32>::new(ring_capacity);
        match build_output_stream(
            &device,
            channels,
            sample_rate,
            consumer,
            tel,
            Arc::clone(episode_guard),
            event_tx.clone(),
        ) {
            Ok((stream, setup_ms)) => {
                return Ok((
                    StreamOpened {
                        stream,
                        device_name,
                        sample_rate,
                        channels: usize::from(channels),
                        setup_ms,
                    },
                    producer,
                ));
            }
            Err(e) => {
                log::warn!("output stream with {channels} channel(s) rejected: {e:#}");
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("no output stream configuration available")))
}

struct StreamOpened {
    stream: Stream,
    device_name: String,
    sample_rate: u32,
    channels: usize,
    setup_ms: f64,
}

fn device_name(device: &cpal::Device) -> String {
    device
        .description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "<unknown>".to_string())
}

/// Устройство с именем `preferred`, если оно есть, иначе системное по умолчанию.
fn pick_output_device(preferred: Option<&str>) -> Option<cpal::Device> {
    let host = cpal::default_host();
    if let Some(name) = preferred {
        if let Ok(devices) = host.output_devices() {
            for d in devices {
                if device_name(&d) == name {
                    return Some(d);
                }
            }
        }
        log::warn!("устройство вывода «{name}» не найдено, играет устройство по умолчанию");
    }
    host.default_output_device()
}

fn list_output_devices() -> Vec<String> {
    let mut names: Vec<String> = cpal::default_host()
        .output_devices()
        .map(|it| it.map(|d| device_name(&d)).collect())
        .unwrap_or_default();
    names.sort();
    names.dedup();
    names
}

fn query_usable_default_device(preferred: Option<&str>) -> Option<String> {
    let dev = pick_output_device(preferred)?;
    let cfg = dev.default_output_config().ok()?;
    if cfg.sample_format() != SampleFormat::F32 {
        return None;
    }
    Some(device_name(&dev))
}

/// Opens `path`, probes its audio track and decodes the first non-empty packet, so the track's
/// real format is known. Does no output I/O.
fn prepare_track(
    path: &Path,
    limit_visual_bytes: Option<usize>,
    live: Option<Arc<LiveFile>>,
) -> Result<PreparedTrack> {
    let (mut format, seek_switch) = open_format(path, limit_visual_bytes, live.clone())?;

    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.as_ref().and_then(|cp| cp.audio()).is_some())
        .or_else(|| format.first_track(TrackType::Audio))
        .context("no audio track found")?;
    let track_id = track.id;
    let audio_params = track
        .codec_params
        .as_ref()
        .and_then(|cp| cp.audio())
        .context("track lacks AudioCodecParameters")?
        .clone();
    let codec_name = format!("{:?}", audio_params.codec);

    let duration_ms = track
        .time_base
        .zip(track.duration)
        .and_then(|(tb, dur)| tb.calc_duration(dur))
        .map(|t| (t.as_secs_f64() * 1000.0).round() as u64)
        .or_else(|| match (track.num_frames, audio_params.sample_rate) {
            (Some(nf), Some(sr)) if sr > 0 => Some((nf * 1000) / u64::from(sr)),
            _ => None,
        });

    let registry = build_registry();
    let mut decoder = registry
        .make_audio_decoder(&audio_params, &AudioDecoderOptions::default())
        .context("failed to instantiate audio decoder")?;

    let mut first_pkt_pcm: Vec<f32> = Vec::new();
    let mut src_rate = audio_params.sample_rate.unwrap_or(0);
    let mut src_channels = audio_params
        .channels
        .as_ref()
        .map(|c| c.count())
        .unwrap_or(0);

    // Decode until the first non-empty packet so the track's real format is known.
    while first_pkt_pcm.is_empty() {
        match format.next_packet()? {
            Some(pkt) => {
                if pkt.track_id != track_id {
                    continue;
                }
                match decoder.decode(&pkt) {
                    Ok(buf) => {
                        src_rate = buf.spec().rate();
                        src_channels = buf.spec().channels().count();
                        if !buf.is_empty() {
                            buf.copy_to_vec_interleaved(&mut first_pkt_pcm);
                        }
                    }
                    Err(SymphoniaError::DecodeError(_)) => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            None => return Err(anyhow!("file contains zero decodable audio frames")),
        }
    }

    validate_source_format(src_rate, src_channels)?;
    if let Some(flag) = seek_switch {
        flag.store(true, Ordering::Relaxed);
    }
    Ok(PreparedTrack {
        info: TrackInfo {
            seq: 0,
            path: path.to_path_buf(),
            codec_name,
            source_sample_rate: src_rate,
            source_channels: src_channels,
            duration_ms,
        },
        format,
        decoder,
        track_id,
        src_rate,
        src_channels,
        first_pcm: first_pkt_pcm,
        track_gain: 1.0,
        crossfade_ms: 0,
        live,
        limit_visual_bytes,
    })
}

/// Формат источника, без которого тракт не работает: при нулевом числе каналов ресемплер
/// `SampleFeeder::push` крутится без конца (шаг чтения 0), при нулевой частоте деление на ноль.
fn validate_source_format(rate: u32, channels: usize) -> Result<()> {
    if rate == 0 || channels == 0 {
        return Err(anyhow!("неподдерживаемый формат источника: {rate} Гц, каналов {channels}"));
    }
    Ok(())
}

fn open_track_internal(
    path: &Path,
    config: &EngineConfig,
    tel: &StreamSharedTelemetry,
    mmcss_active_flag: &Arc<AtomicBool>,
    ctrl_tx: &Sender<ControlMsg>,
    volume: &Arc<VolumeControl>,
    live: Option<Arc<LiveFile>>,
) -> Result<OpenedTrack> {
    let prepared = prepare_track(path, config.limit_visual_bytes, live.clone())?;
    let info = prepared.info.clone();
    let wait_state = Arc::new(DecoderWaitState::new(Arc::clone(volume)));
    let decoder_thread = spawn_decoder_thread(
        prepared,
        config.resampler_mode,
        Arc::clone(&wait_state),
        tel.clone(),
        Arc::clone(mmcss_active_flag),
        ctrl_tx.clone(),
    )?;

    Ok(OpenedTrack {
        info,
        decoder_wait: wait_state,
        decoder_thread: Some(decoder_thread),
        live,
    })
}

/// Makes a gapless switch the current track: from here the position counts from 0 at the switch
/// point, and the events announce the new track. The stream itself keeps running.
#[allow(clippy::too_many_arguments)]
fn commit_track_switch(
    mark: SwitchMark,
    track_opt: &mut Option<OpenedTrack>,
    anchor_ms: &mut u64,
    eof_drain_since: &mut Option<Instant>,
    tel: &StreamSharedTelemetry,
    output: &mut OutputInfo,
    config: &EngineConfig,
    current_seq: &mut u64,
    event_tx: &Sender<AudioEvent>,
) {
    let duration_ms = mark.info.duration_ms;
    let seq = mark.info.seq;
    *current_seq = seq;
    output.resampler_active = mark.info.source_sample_rate != output.sample_rate;
    output.resampler_label = if output.resampler_active {
        config.resampler_mode.as_str().to_string()
    } else {
        String::from("none (matched rate)")
    };
    if let Some(track) = track_opt.as_mut() {
        track.info = mark.info;
        // После переключения декодер работает с обычным файлом: растущий источник уже не нужен.
        track.live = None;
    }
    tel.frames_base.store(mark.boundary, Ordering::Release);
    *anchor_ms = 0;
    *eof_drain_since = None;
    let _ = event_tx.send(AudioEvent::TrackChanged { seq, duration_ms });
    let _ = event_tx.send(AudioEvent::Position {
        seq,
        position_ms: 0,
        duration_ms,
    });
}

fn run_control_loop(
    mut config: EngineConfig,
    ctrl_rx: Receiver<ControlMsg>,
    ctrl_tx: Sender<ControlMsg>,
    event_tx: Sender<AudioEvent>,
    volume: Arc<VolumeControl>,
) {
    let pos_interval = Duration::from_millis(config.position_interval_ms.max(100));

    let watcher_tx = Arc::new(Mutex::new(ctrl_tx.clone()));
    let watcher_cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        if let Ok(tx) = watcher_tx.lock() {
            let _ = tx.send(ControlMsg::DeviceTopologyChanged);
        }
    });
    let device_watcher = DeviceWatcher::try_new(watcher_cb);
    let event_driven_watch = device_watcher
        .as_ref()
        .map(|w| w.is_event_driven())
        .unwrap_or(false);

    let mut tel = StreamSharedTelemetry::new(0);
    let mmcss_active_flag = Arc::new(AtomicBool::new(false));
    let mut track_opt: Option<OpenedTrack> = None;
    let mut stream_opt: Option<Stream> = None;
    let mut current_episode: Option<Arc<StreamEpisodeGuard>> = None;

    let mut state = AudioState::Idle;
    let mut anchor_ms: u64 = 0;
    let mut stream_epoch: u64 = 0;
    let mut output = OutputInfo::default();
    let mut recoveries: u64 = 0;
    let mut no_device_pauses: u64 = 0;
    let mut loss_episodes: u64 = 0;
    let mut last_recovery_ms: Option<f64> = None;
    let mut stream_errors: Vec<String> = Vec::new();
    let mut device_available_announced = false;
    let mut eof_drain_since: Option<Instant> = None;
    // Seq counter for opened and preloaded tracks, and the seq of the track being played.
    let mut next_seq: u64 = 0;
    let mut current_seq: u64 = 0;

    // Позиция во времени трека: кадры вывода с последней опоры, умноженные на скорость.
    let speed_cell = Arc::clone(&volume);
    let current_position_ms = |anchor: u64, rate: u32, tel_ref: &StreamSharedTelemetry| -> u64 {
        let frames = tel_ref
            .epoch_frames_rendered
            .load(Ordering::Relaxed)
            .saturating_sub(tel_ref.frames_base.load(Ordering::Acquire));
        let delta_ms = if rate > 0 {
            (frames as f64 * 1000.0 * f64::from(speed_cell.speed()) / f64::from(rate)) as u64
        } else {
            0
        };
        anchor.saturating_add(delta_ms)
    };

    // Opens a new output stream and starts the decoder feeding it from `seek_ms`.
    let start_stream_from_position = |track: &OpenedTrack,
                                      seek_ms: Option<u64>,
                                      epoch: &mut u64,
                                      tel_ref: &StreamSharedTelemetry,
                                      cfg: &EngineConfig,
                                      episode_out: &mut Option<Arc<StreamEpisodeGuard>>|
     -> Result<StartedStream> {
        *epoch += 1;
        let ep_guard = Arc::new(StreamEpisodeGuard {
            epoch: *epoch,
            reported: AtomicBool::new(false),
            suppressed: AtomicU64::new(0),
            dedup_total: Arc::clone(&tel_ref.dedup_total),
            ctrl_tx: Mutex::new(ctrl_tx.clone()),
        });

        tel_ref.reset_epoch();
        tel_ref.decode_eof.store(false, Ordering::Release);

        let (opened, producer) = open_default_output_stream(cfg, tel_ref, &ep_guard, &event_tx)?;

        let r_active = track.info.source_sample_rate != opened.sample_rate;
        let resampler_label = if r_active {
            cfg.resampler_mode.as_str().to_string()
        } else {
            String::from("none (matched rate)")
        };

        track.decoder_wait.reconfigure_and_run(DecoderReconfigure {
            producer,
            dst_rate: opened.sample_rate,
            dst_channels: opened.channels,
            seek_ms,
            epoch: *epoch,
        });

        // Brief head-start so the ring is prefilled before cpal starts pulling.
        thread::sleep(PREFILL_DELAY);
        let played = opened.stream.play();
        if played.is_err() {
            track.decoder_wait.set_paused();
        }
        played.context("stream.play() failed")?;
        *episode_out = Some(ep_guard);

        Ok(StartedStream {
            stream: opened.stream,
            info: OutputInfo {
                device_name: opened.device_name,
                sample_rate: opened.sample_rate,
                channels: opened.channels,
                cpal_setup_ms: opened.setup_ms,
                resampler_active: r_active,
                resampler_label,
            },
        })
    };

    let mut last_pos_emit = Instant::now();

    loop {
        let msg = if state == AudioState::Playing {
            match ctrl_rx.recv_timeout(pos_interval) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else if state == AudioState::Paused(PauseReason::NoDevice) && !event_driven_watch {
            // Fallback when IMMNotificationClient is unavailable: poll at 1 Hz.
            match ctrl_rx.recv_timeout(Duration::from_secs(1)) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => Some(ControlMsg::DeviceTopologyChanged),
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            // Blocks in the kernel (0% CPU) until a command or a device notification arrives.
            match ctrl_rx.recv() {
                Ok(m) => Some(m),
                Err(_) => break,
            }
        };

        // A gapless switch the decoder made becomes the current track once playback reaches its
        // boundary. Pause, Seek, Stop and StreamLost act on the current track, so they commit it
        // first (even if playback has not reached it yet): the decoder is already in the new track.
        let force_commit = matches!(
            msg,
            Some(ControlMsg::Pause { .. })
                | Some(ControlMsg::Seek { .. })
                | Some(ControlMsg::Stop { .. })
                | Some(ControlMsg::StreamLost { .. })
                | Some(ControlMsg::SetOutputDevice { .. })
        );
        if let Some(mark) = track_opt.as_ref().and_then(|t| {
            t.decoder_wait.take_reached_switch(tel.epoch_frames_rendered.load(Ordering::Acquire), force_commit)
        }) {
            commit_track_switch(
                mark,
                &mut track_opt,
                &mut anchor_ms,
                &mut eof_drain_since,
                &tel,
                &mut output,
                &config,
                &mut current_seq,
                &event_tx,
            );
        }

        if let Some(m) = msg {
            match m {
                ControlMsg::Shutdown => {
                    drop(stream_opt.take());
                    if let Some(mut t) = track_opt.take() {
                        t.shutdown();
                    }
                    break;
                }
                ControlMsg::Open { path, live, reply } => {
                    next_seq += 1;
                    let seq = next_seq;
                    // Events still queued for the previous track keep their older seq from now on.
                    current_seq = seq;
                    drop(stream_opt.take());
                    current_episode = None;
                    if let Some(mut old) = track_opt.take() {
                        old.shutdown();
                    }
                    tel = StreamSharedTelemetry::new(seq);
                    mmcss_active_flag.store(false, Ordering::Relaxed);
                    anchor_ms = 0;
                    eof_drain_since = None;
                    device_available_announced = false;

                    match open_track_internal(
                        &path,
                        &config,
                        &tel,
                        &mmcss_active_flag,
                        &ctrl_tx,
                        &volume,
                        live,
                    ) {
                        Ok(mut opened) => {
                            opened.info.seq = seq;
                            let info = opened.info.clone();
                            track_opt = Some(opened);
                            state = AudioState::Stopped;
                            let _ = event_tx.send(AudioEvent::StateChanged {
                                seq: current_seq,
                                state,
                                position_ms: 0,
                                duration_ms: info.duration_ms,
                            });
                            let _ = reply.send(Ok(info));
                        }
                        Err(e) => {
                            state = AudioState::Idle;
                            let _ = reply.send(Err(e));
                        }
                    }
                }
                ControlMsg::Preload { path, track_gain, crossfade_ms, reply } => {
                    next_seq += 1;
                    let seq = next_seq;
                    let result = match track_opt.as_ref() {
                        None => Err(anyhow!("no track opened")),
                        Some(track) if track.decoder_wait.switch_busy() => Err(anyhow!(SWITCH_BUSY)),
                        Some(track) => prepare_track(&path, config.limit_visual_bytes, None).and_then(|mut next| {
                            next.track_gain = sanitize_track_gain(track_gain);
                            next.crossfade_ms = crossfade_ms.min(MAX_CROSSFADE_MS);
                            next.info.seq = seq;
                            // Переход мог начаться, пока открывался файл: тогда слот не трогаем.
                            if track.decoder_wait.set_preload_unless_busy(next) {
                                Ok(seq)
                            } else {
                                Err(anyhow!(SWITCH_BUSY))
                            }
                        }),
                    };
                    let _ = reply.send(result);
                }
                ControlMsg::ClearPreload { reply } => {
                    let result = match track_opt.as_ref() {
                        Some(track) if track.decoder_wait.switch_busy() => Err(anyhow!(SWITCH_BUSY)),
                        Some(track) => {
                            track.decoder_wait.set_preload(None);
                            Ok(())
                        }
                        None => Ok(()),
                    };
                    let _ = reply.send(result);
                }
                ControlMsg::Play { reply } => {
                    let Some(track) = track_opt.as_ref() else {
                        let _ = reply.send(Err(anyhow!("no track opened")));
                        continue;
                    };
                    if state == AudioState::Playing {
                        let _ = reply.send(Ok(()));
                        continue;
                    }
                    if let Ok(mut g) = tel.t_play_start.lock() {
                        g.get_or_insert_with(Instant::now);
                    }

                    // Resume position: from the anchor after pause/no-device; from 0 after the end.
                    let seek_ms = match state {
                        AudioState::Paused(PauseReason::Ended) => {
                            anchor_ms = 0;
                            Some(0)
                        }
                        AudioState::Stopped => (anchor_ms > 0).then_some(anchor_ms),
                        AudioState::Paused(_) => Some(anchor_ms),
                        AudioState::Idle | AudioState::Playing => None,
                    };

                    let start_began = Instant::now();
                    match start_stream_from_position(
                        track,
                        seek_ms,
                        &mut stream_epoch,
                        &tel,
                        &config,
                        &mut current_episode,
                    ) {
                        Ok(started) => {
                            stream_opt = Some(started.stream);
                            output = started.info;
                            state = AudioState::Playing;
                            eof_drain_since = None;
                            device_available_announced = false;
                            last_pos_emit = Instant::now();
                            let took = start_began.elapsed();
                            if took >= Duration::from_secs(1) {
                                log::warn!(
                                    "запуск звука занял {} мс (устройство «{}»)",
                                    took.as_millis(),
                                    output.device_name
                                );
                            }
                            // Позиция по уже сыгранным сэмплам: у некоторых устройств запуск потока
                            // возвращается через секунды, а звук к тому времени уже идёт.
                            let position_ms = current_position_ms(anchor_ms, output.sample_rate, &tel);
                            let _ = event_tx.send(AudioEvent::StateChanged {
                                seq: current_seq,
                                state,
                                position_ms,
                                duration_ms: track.info.duration_ms,
                            });
                            let _ = reply.send(Ok(()));
                        }
                        Err(e) => {
                            state = AudioState::Paused(PauseReason::NoDevice);
                            no_device_pauses += 1;
                            let _ = event_tx.send(AudioEvent::StateChanged {
                                seq: current_seq,
                                state,
                                position_ms: anchor_ms,
                                duration_ms: track.info.duration_ms,
                            });
                            let _ = reply.send(Err(e));
                        }
                    }
                }
                ControlMsg::Pause { reply } => {
                    let Some(track) = track_opt.as_ref() else {
                        let _ = reply.send(Err(anyhow!("no track opened")));
                        continue;
                    };
                    if state == AudioState::Playing {
                        anchor_ms = current_position_ms(anchor_ms, output.sample_rate, &tel);
                        tel.reset_epoch();
                        track.decoder_wait.set_paused();
                        if let Some(s) = stream_opt.as_ref() {
                            let _ = s.pause();
                        }
                        drop(stream_opt.take());
                        state = AudioState::Paused(PauseReason::User);
                        let _ = event_tx.send(AudioEvent::StateChanged {
                            seq: current_seq,
                            state,
                            position_ms: anchor_ms,
                            duration_ms: track.info.duration_ms,
                        });
                    }
                    let _ = reply.send(Ok(()));
                }
                ControlMsg::Seek { position_ms, reply } => {
                    let Some(track) = track_opt.as_ref() else {
                        let _ = reply.send(Err(anyhow!("no track opened")));
                        continue;
                    };
                    let clamped = track
                        .info
                        .duration_ms
                        .map(|d| position_ms.min(d))
                        .unwrap_or(position_ms);
                    track.decoder_wait.set_preload(None);
                    anchor_ms = clamped;
                    tel.reset_epoch();
                    eof_drain_since = None;

                    if state == AudioState::Playing {
                        track.decoder_wait.set_paused();
                        drop(stream_opt.take());
                        match start_stream_from_position(
                            track,
                            Some(clamped),
                            &mut stream_epoch,
                            &tel,
                            &config,
                            &mut current_episode,
                        ) {
                            Ok(started) => {
                                stream_opt = Some(started.stream);
                                output = started.info;
                            }
                            Err(e) => {
                                state = AudioState::Paused(PauseReason::NoDevice);
                                no_device_pauses += 1;
                                let _ = event_tx.send(AudioEvent::StateChanged {
                                    seq: current_seq,
                                    state,
                                    position_ms: clamped,
                                    duration_ms: track.info.duration_ms,
                                });
                                let _ = reply.send(Err(e));
                                continue;
                            }
                        }
                    } else {
                        track.decoder_wait.seek_while_paused(clamped);
                    }
                    let _ = event_tx.send(AudioEvent::Position {
                        seq: current_seq,
                        position_ms: clamped,
                        duration_ms: track.info.duration_ms,
                    });
                    let _ = reply.send(Ok(()));
                }
                ControlMsg::Stop { reply } => {
                    drop(stream_opt.take());
                    current_episode = None;
                    anchor_ms = 0;
                    tel.reset_epoch();
                    eof_drain_since = None;
                    device_available_announced = false;
                    if let Some(track) = track_opt.as_ref() {
                        track.decoder_wait.set_paused();
                        track.decoder_wait.set_preload(None);
                        track.decoder_wait.seek_while_paused(0);
                        state = AudioState::Stopped;
                        let _ = event_tx.send(AudioEvent::StateChanged {
                            seq: current_seq,
                            state,
                            position_ms: 0,
                            duration_ms: track.info.duration_ms,
                        });
                    } else {
                        state = AudioState::Idle;
                    }
                    let _ = reply.send(Ok(()));
                }
                ControlMsg::SetSpeed { speed } => {
                    // Новая опора: прошедшее время считается по прежней скорости.
                    if state == AudioState::Playing {
                        anchor_ms = current_position_ms(anchor_ms, output.sample_rate, &tel);
                        tel.frames_base.store(tel.epoch_frames_rendered.load(Ordering::Acquire), Ordering::Release);
                    }
                    volume.set_speed(speed);
                }
                ControlMsg::ListOutputDevices { reply } => {
                    let _ = reply.send(list_output_devices());
                }
                ControlMsg::SetOutputDevice { name, reply } => {
                    config.output_device = name;
                    let result = match track_opt.as_ref() {
                        Some(track) if state == AudioState::Playing => {
                            anchor_ms = current_position_ms(anchor_ms, output.sample_rate, &tel);
                            tel.reset_epoch();
                            track.decoder_wait.set_paused();
                            drop(stream_opt.take());
                            current_episode = None;
                            match start_stream_from_position(
                                track,
                                Some(anchor_ms),
                                &mut stream_epoch,
                                &tel,
                                &config,
                                &mut current_episode,
                            ) {
                                Ok(started) => {
                                    stream_opt = Some(started.stream);
                                    output = started.info;
                                    Ok(())
                                }
                                Err(e) => {
                                    state = AudioState::Paused(PauseReason::NoDevice);
                                    no_device_pauses += 1;
                                    device_available_announced = false;
                                    let _ = event_tx.send(AudioEvent::StateChanged {
                                        seq: current_seq,
                                        state,
                                        position_ms: anchor_ms,
                                        duration_ms: track.info.duration_ms,
                                    });
                                    Err(e)
                                }
                            }
                        }
                        _ => Ok(()),
                    };
                    let _ = reply.send(result);
                }
                ControlMsg::DeviceTopologyChanged => {
                    if state == AudioState::Paused(PauseReason::NoDevice) {
                        match query_usable_default_device(config.output_device.as_deref()) {
                            Some(dev_name) => {
                                if !device_available_announced {
                                    device_available_announced = true;
                                    // Never auto-start: the caller decides whether to call play().
                                    let _ = event_tx.send(AudioEvent::DeviceAvailable {
                                        device_name: dev_name,
                                    });
                                }
                            }
                            None => {
                                device_available_announced = false;
                            }
                        }
                    }
                }
                ControlMsg::StreamLost {
                    epoch,
                    kind,
                    message,
                } => {
                    // Ignore stale errors from already-replaced streams. Ошибки декодера несут эпоху
                    // его потока, поэтому ошибка старого трека отсекается так же, как ошибка устройства.
                    if epoch != stream_epoch {
                        continue;
                    }
                    if state != AudioState::Playing {
                        continue;
                    }
                    let Some(track) = track_opt.as_ref() else {
                        continue;
                    };

                    if !kind.is_device_loss() {
                        drop(stream_opt.take());
                        track.decoder_wait.set_paused();
                        anchor_ms = current_position_ms(anchor_ms, output.sample_rate, &tel);
                        state = AudioState::Paused(PauseReason::User);
                        stream_errors.push(message.clone());
                        let _ = event_tx.send(AudioEvent::Error { seq: current_seq, message });
                        let _ = event_tx.send(AudioEvent::StateChanged {
                            seq: current_seq,
                            state,
                            position_ms: anchor_ms,
                            duration_ms: track.info.duration_ms,
                        });
                        continue;
                    }

                    let t_rec = Instant::now();
                    loss_episodes += 1;
                    let suppressed = current_episode
                        .as_ref()
                        .map(|g| g.suppressed.load(Ordering::Relaxed))
                        .unwrap_or(0);
                    stream_errors.push(message.clone());
                    let _ = event_tx.send(AudioEvent::StreamErrorDeduplicated {
                        kind,
                        message,
                        suppressed_count: suppressed,
                    });

                    // Preserve the exact played position before tearing down the dead stream.
                    anchor_ms = current_position_ms(anchor_ms, output.sample_rate, &tel);
                    tel.reset_epoch();
                    track.decoder_wait.set_paused();
                    drop(stream_opt.take());
                    current_episode = None;

                    // Quick retry for an immediate replacement device (e.g. default-device switch).
                    let mut recovered: Option<StartedStream> = None;
                    for attempt in 0..3 {
                        if query_usable_default_device(config.output_device.as_deref()).is_some()
                            && let Ok(started) = start_stream_from_position(
                                track,
                                Some(anchor_ms),
                                &mut stream_epoch,
                                &tel,
                                &config,
                                &mut current_episode,
                            )
                        {
                            recovered = Some(started);
                            break;
                        }
                        if attempt < 2 && kind == StreamLossKind::StreamInvalidated {
                            thread::sleep(Duration::from_millis(80));
                        } else {
                            break;
                        }
                    }

                    if let Some(started) = recovered {
                        let dn = started.info.device_name.clone();
                        stream_opt = Some(started.stream);
                        output = started.info;
                        let rec_ms = t_rec.elapsed().as_secs_f64() * 1000.0;
                        recoveries += 1;
                        last_recovery_ms = Some(rec_ms);
                        let _ = event_tx.send(AudioEvent::DeviceRecovered {
                            device_name: dn,
                            recovery_ms: rec_ms,
                        });
                    } else {
                        // No replacement device: pause with the position preserved, then wait.
                        state = AudioState::Paused(PauseReason::NoDevice);
                        no_device_pauses += 1;
                        device_available_announced = false;
                        let _ = event_tx.send(AudioEvent::StateChanged {
                            seq: current_seq,
                            state,
                            position_ms: anchor_ms,
                            duration_ms: track.info.duration_ms,
                        });
                    }
                }
                ControlMsg::GetTelemetry { reply } => {
                    let suppressed_cur = current_episode
                        .as_ref()
                        .map(|g| g.suppressed.load(Ordering::Relaxed))
                        .unwrap_or(0);
                    let dedup_total = tel.dedup_total.load(Ordering::Relaxed).max(suppressed_cur);
                    let pos_ms = if state == AudioState::Playing {
                        current_position_ms(anchor_ms, output.sample_rate, &tel)
                    } else {
                        anchor_ms
                    };
                    let duration_ms = track_opt.as_ref().and_then(|t| t.info.duration_ms);
                    let _ = reply.send(EngineTelemetry {
                        state,
                        position_ms: pos_ms,
                        duration_ms,
                        device_name: output.device_name.clone(),
                        device_sample_rate: output.sample_rate,
                        device_channels: output.channels,
                        resampler_active: output.resampler_active,
                        resampler_label: output.resampler_label.clone(),
                        mmcss_active: mmcss_active_flag.load(Ordering::Relaxed),
                        event_driven_device_watch: event_driven_watch,
                        cpal_setup_ms: output.cpal_setup_ms,
                        first_sound_ms: tel.first_sound_ns.load(Ordering::Acquire) as f64
                            / 1_000_000.0,
                        underruns: tel.underruns.load(Ordering::Relaxed),
                        device_starvations: tel.device_starvations.load(Ordering::Relaxed),
                        recoveries,
                        no_device_pauses,
                        loss_episodes,
                        deduplicated_errors: dedup_total,
                        last_recovery_ms,
                        stream_errors: stream_errors.clone(),
                    });
                }
            }
        }

        // Periodic checks, only while Playing (<= 10 Hz for position).
        if state == AudioState::Playing {
            if last_pos_emit.elapsed() >= pos_interval {
                let pos_ms = current_position_ms(anchor_ms, output.sample_rate, &tel);
                let dur = track_opt.as_ref().and_then(|t| t.info.duration_ms);
                let _ = event_tx.send(AudioEvent::Position {
                    seq: current_seq,
                    position_ms: pos_ms,
                    duration_ms: dur,
                });
                last_pos_emit = Instant::now();
            }

            if tel.decode_eof.load(Ordering::Acquire) {
                let since = eof_drain_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= Duration::from_millis(RING_DURATION_MS as u64 + 40) {
                    anchor_ms = current_position_ms(anchor_ms, output.sample_rate, &tel);
                    tel.reset_epoch();
                    if let Some(t) = track_opt.as_ref() {
                        t.decoder_wait.set_paused();
                    }
                    drop(stream_opt.take());
                    current_episode = None;
                    state = AudioState::Paused(PauseReason::Ended);
                    let dur = track_opt.as_ref().and_then(|t| t.info.duration_ms);
                    let _ = event_tx.send(AudioEvent::EndOfTrack { seq: current_seq });
                    let _ = event_tx.send(AudioEvent::StateChanged {
                        seq: current_seq,
                        state,
                        position_ms: anchor_ms,
                        duration_ms: dur,
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_wasapi_padding_not_found_as_device_loss() {
        let msg = "BackendError: Failed to get current padding: Элемент не найден. (os error -2147023728)";
        assert_eq!(
            classify_stream_error(CpalErrorKind::BackendError, msg),
            StreamLossKind::BackendDeviceNotFound
        );
        assert!(classify_stream_error(CpalErrorKind::BackendError, msg).is_device_loss());

        let msg_hex = "HRESULT 0x80070490 ERROR_NOT_FOUND";
        assert_eq!(
            classify_stream_error(CpalErrorKind::BackendError, msg_hex),
            StreamLossKind::BackendDeviceNotFound
        );

        let msg_other = "BackendError: unexpected mixer format mismatch";
        assert_eq!(
            classify_stream_error(CpalErrorKind::BackendError, msg_other),
            StreamLossKind::FatalBackend
        );
    }

    #[test]
    fn deduplicates_loss_burst_into_single_episode() {
        let (tx, rx) = mpsc::channel();
        let dedup_total = Arc::new(AtomicU64::new(0));
        let guard = StreamEpisodeGuard {
            epoch: 7,
            reported: AtomicBool::new(false),
            suppressed: AtomicU64::new(0),
            dedup_total: Arc::clone(&dedup_total),
            ctrl_tx: Mutex::new(tx),
        };

        guard.handle_error(CpalErrorKind::DeviceNotAvailable, "err1".into());
        guard.handle_error(CpalErrorKind::DeviceNotAvailable, "err2".into());
        guard.handle_error(
            CpalErrorKind::BackendError,
            "Failed to get current padding: Элемент не найден. (os error -2147023728)".into(),
        );

        let first = rx.try_recv().expect("expected one StreamLost message");
        match first {
            ControlMsg::StreamLost { epoch, kind, .. } => {
                assert_eq!(epoch, 7);
                assert_eq!(kind, StreamLossKind::DeviceNotAvailable);
            }
            _ => panic!("unexpected message"),
        }
        assert!(
            rx.try_recv().is_err(),
            "duplicate events must be suppressed"
        );
        assert_eq!(guard.suppressed.load(Ordering::Relaxed), 2);
        assert_eq!(dedup_total.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn volume_clamps_and_mutes() {
        let v = VolumeControl::new();
        assert_eq!(v.gain(), 1.0);
        v.set_volume(0.25);
        assert_eq!(v.gain(), 0.0625);
        v.set_volume(3.0);
        assert_eq!(v.gain(), 1.0);
        v.set_volume(-1.0);
        assert_eq!(v.gain(), 0.0);
        v.set_volume(f32::NAN);
        assert_eq!(v.gain(), 0.0);
        v.set_volume(0.5);
        v.set_muted(true);
        assert_eq!(v.gain(), 0.0);
        v.set_muted(false);
        assert_eq!(v.gain(), 0.25);
    }

    #[test]
    fn track_gain_multiplies_volume_and_respects_mute() {
        let v = VolumeControl::new();
        v.set_track_gain(0.5);
        assert_eq!(v.gain(), 0.5);
        v.set_volume(0.5);
        assert_eq!(v.gain(), 0.125);
        v.set_muted(true);
        assert_eq!(v.gain(), 0.0);
        v.set_muted(false);
        v.set_track_gain(f32::NAN);
        assert_eq!(v.gain(), 0.0);
        v.set_track_gain(1000.0);
        assert_eq!(v.gain(), 0.25 * MAX_TRACK_GAIN);
    }

    fn approx(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn ramp_frames_follow_output_rate() {
        assert_eq!(gain_ramp_frames(48_000), 5760);
        assert_eq!(gain_ramp_frames(44_100), 5292);
        assert_eq!(gain_ramp_frames(0), 0);
    }

    #[test]
    fn ramp_interpolates_linearly_and_lands_on_target() {
        let mut r = GainRamp::new(1.0, 4);
        r.set_target(0.0);
        let gains: Vec<f32> = (0..6).map(|_| r.next_frame_gain()).collect();
        let expected = [0.75, 0.5, 0.25, 0.0, 0.0, 0.0];
        for (g, e) in gains.iter().zip(expected) {
            assert!(approx(*g, e), "{gains:?}");
        }
        assert_eq!(r.next_frame_gain(), 0.0);
    }

    #[test]
    fn ramp_restarts_from_current_value_when_retargeted_mid_ramp() {
        let mut r = GainRamp::new(0.0, 2);
        r.set_target(1.0);
        assert!(approx(r.next_frame_gain(), 0.5));
        // Retarget halfway: the new ramp starts at 0.5 and reaches 0.25 in 2 frames.
        r.set_target(0.25);
        assert!(approx(r.next_frame_gain(), 0.375));
        assert!(approx(r.next_frame_gain(), 0.25));
        assert!(approx(r.next_frame_gain(), 0.25));
    }

    #[test]
    fn ramp_snap_and_zero_length_are_immediate() {
        let mut r = GainRamp::new(1.0, 8);
        r.snap(0.3);
        assert!(approx(r.next_frame_gain(), 0.3));
        let mut z = GainRamp::new(1.0, 0);
        z.set_target(0.5);
        assert!(approx(z.next_frame_gain(), 0.5));
    }

    #[test]
    fn push_all_ring_ramps_per_frame_across_channels() {
        let volume = Arc::new(VolumeControl::new());
        volume.set_volume(0.5);
        let shared = DecoderWaitState::new(Arc::clone(&volume));
        shared.mu.lock().unwrap().running = true;
        let (mut producer, mut consumer) = RingBuffer::<f32>::new(64);
        let mut ramp = GainRamp::new(1.0, 2);
        // Four stereo frames of ones: the ramp covers the first two frames, then holds 0.25 (0.5²).
        let src = vec![1.0f32; 8];
        push_all_ring(&src, &mut producer, &shared, 0, &mut ramp, &mut EqState::new(48_000, 2), 2);
        let chunk = consumer.read_chunk(8).unwrap();
        let (a, b) = chunk.as_slices();
        let out: Vec<f32> = a.iter().chain(b.iter()).copied().collect();
        let expected = [0.625, 0.625, 0.25, 0.25, 0.25, 0.25, 0.25, 0.25];
        for (g, e) in out.iter().zip(expected) {
            assert!(approx(*g, e), "{out:?}");
        }
    }

    #[test]
    fn feeder_rebuild_only_when_source_format_changes() {
        assert!(!needs_feeder_rebuild((44_100, 2), (44_100, 2)));
        assert!(needs_feeder_rebuild((44_100, 2), (48_000, 2)));
        assert!(needs_feeder_rebuild((44_100, 2), (44_100, 1)));
    }

    #[test]
    fn track_gain_is_sanitized() {
        assert_eq!(sanitize_track_gain(f32::NAN), 0.0);
        assert_eq!(sanitize_track_gain(-1.0), 0.0);
        assert_eq!(sanitize_track_gain(100.0), MAX_TRACK_GAIN);
        assert!(approx(sanitize_track_gain(0.5), 0.5));
    }

    #[test]
    fn source_format_rejects_zero_rate_or_channels() {
        assert!(validate_source_format(44_100, 2).is_ok());
        assert!(validate_source_format(0, 2).is_err());
        assert!(validate_source_format(44_100, 0).is_err());
    }

    #[test]
    fn decoder_state_lock_survives_poisoning() {
        let state = Arc::new(DecoderWaitState::new(Arc::new(VolumeControl::new())));
        let other = Arc::clone(&state);
        let _ = thread::spawn(move || {
            let _g = other.mu.lock().unwrap();
            panic!("паника при удержании замока");
        })
        .join();
        assert!(state.mu.is_poisoned());
        // Состояние читается и меняется как обычно, паники нет.
        assert!(!state.switch_busy());
        state.set_preload(None);
        assert!(state.lock().preload.is_none());
    }

    fn switch_mark(boundary: u64) -> SwitchMark {
        SwitchMark {
            boundary,
            info: TrackInfo {
                seq: 0,
                path: PathBuf::from("next.flac"),
                codec_name: String::new(),
                source_sample_rate: 44_100,
                source_channels: 2,
                duration_ms: Some(boundary),
            },
        }
    }

    #[test]
    fn switch_busy_while_handing_over_or_pending() {
        let shared = DecoderWaitState::new(Arc::new(VolumeControl::new()));
        assert!(!shared.switch_busy());
        shared.mu.lock().unwrap().switching = true;
        assert!(shared.switch_busy());
        {
            let mut g = shared.mu.lock().unwrap();
            g.switching = false;
            g.switches.push_back(switch_mark(10));
        }
        assert!(shared.switch_busy());
        shared.take_reached_switch(10, false);
        assert!(!shared.switch_busy());
    }

    #[test]
    fn switches_commit_only_when_playback_reaches_them() {
        let shared = DecoderWaitState::new(Arc::new(VolumeControl::new()));
        {
            let mut g = shared.mu.lock().unwrap();
            g.switches.push_back(switch_mark(100));
            g.switches.push_back(switch_mark(300));
        }
        assert!(shared.take_reached_switch(99, false).is_none());
        let first = shared.take_reached_switch(150, false).expect("first switch reached");
        assert_eq!(first.boundary, 100);
        assert!(shared.take_reached_switch(250, false).is_none());
        // A forced commit takes the pending switch even though playback has not reached it.
        let forced = shared.take_reached_switch(0, true).expect("forced switch");
        assert_eq!(forced.boundary, 300);
        assert!(shared.take_reached_switch(0, true).is_none());
    }

    #[test]
    fn boundary_counts_source_frames_in_output_rate() {
        let mut same = SampleFeeder::new(48_000, 48_000, 2, 2, ResamplerMode::Sinc64).unwrap();
        same.src_frames = 1_000;
        assert_eq!(same.boundary_frames(), 1_000);
        same.base_frames = 500;
        assert_eq!(same.boundary_frames(), 1_500);

        let mut resampled = SampleFeeder::new(44_100, 48_000, 2, 2, ResamplerMode::Sinc64).unwrap();
        resampled.src_frames = 44_100;
        let delay = resampled.delay_frames;
        assert!(delay > 0);
        assert_eq!(resampled.local_boundary(), 48_000 + delay);
    }

    #[test]
    fn gapless_commit_reports_the_switched_track_seq() {
        let (tx, rx) = mpsc::channel();
        let mut current = switch_mark(0).info;
        current.seq = 1;
        let mut track_opt = Some(OpenedTrack {
            info: current,
            decoder_wait: Arc::new(DecoderWaitState::new(Arc::new(VolumeControl::new()))),
            decoder_thread: None,
            live: None,
        });
        let tel = StreamSharedTelemetry::new(1);
        let mut output = OutputInfo::default();
        let config = EngineConfig::default();
        let mut anchor_ms = 42;
        let mut eof_drain = Some(Instant::now());
        let mut current_seq = 1;

        let mut next = switch_mark(100);
        next.info.seq = 2;
        commit_track_switch(
            next,
            &mut track_opt,
            &mut anchor_ms,
            &mut eof_drain,
            &tel,
            &mut output,
            &config,
            &mut current_seq,
            &tx,
        );

        assert_eq!(current_seq, 2);
        assert_eq!(anchor_ms, 0);
        assert!(eof_drain.is_none());
        assert_eq!(track_opt.as_ref().map(|t| t.info.seq), Some(2));
        assert_eq!(tel.frames_base.load(Ordering::Acquire), 100);
        match rx.try_recv() {
            Ok(AudioEvent::TrackChanged { seq: 2, duration_ms: Some(100) }) => {}
            other => panic!("unexpected event: {other:?}"),
        }
        match rx.try_recv() {
            Ok(AudioEvent::Position { seq: 2, position_ms: 0, .. }) => {}
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(rx.try_recv().is_err());
    }
}

#[cfg(test)]
mod seek_fallback_tests {
    use super::*;

    /// Пишет моно WAV (16 бит, 44,1 кГц) длиной `seconds` с.
    fn write_wav(path: &Path, seconds: u32) {
        const RATE: u32 = 44_100;
        let data_len = RATE * seconds * 2;
        let mut out = Vec::with_capacity(44 + data_len as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&1u16.to_le_bytes()); // моно
        out.extend_from_slice(&RATE.to_le_bytes());
        out.extend_from_slice(&(RATE * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for i in 0..RATE * seconds {
            let s = ((i % 100) as i16 - 50) * 300;
            out.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(path, out).unwrap();
    }

    #[test]
    fn reopen_and_skip_lands_within_one_packet_of_target() {
        let path = std::env::temp_dir().join(format!("seek_fallback_{}.wav", std::process::id()));
        write_wav(&path, 3);
        let prepared = prepare_track(&path, None, None).unwrap();
        let mut slot = Some(prepared);
        let (mut src, _, _, _, _) = Source::from_prepared(&mut slot).unwrap();

        let target = 2 * u64::from(src.src_rate); // 2 с
        let pos = src.reopen_and_skip(target).unwrap();
        // Пакет WAV короткий; отставание от цели не больше одного пакета (с запасом 4096 кадров).
        assert!(pos >= target, "pos {pos} < target {target}");
        assert!(pos < target + 4096, "pos {pos} слишком далеко от цели {target}");

        // После перечтения декодер читает дальше с этого места: до конца остаётся около секунды.
        let mut rest = Vec::new();
        let mut frames = 0u64;
        while src.next_pcm(&mut rest).unwrap().is_some() {
            frames += (rest.len() / src.src_channels.max(1)) as u64;
        }
        let remaining = u64::from(src.src_rate) * 3 - pos;
        assert!(frames.abs_diff(remaining) <= 4096, "осталось {frames}, ожидалось ~{remaining}");
        let _ = std::fs::remove_file(&path);
    }

    /// Перемотка во время игры, как её делает управляющий поток: пауза декодера и новый поток с
    /// позиции. Звук должен идти дальше и дойти ровно до конца трека (с ресемплером и без него).
    #[test]
    fn seek_while_playing_keeps_feeding_until_the_end() {
        let path = std::env::temp_dir().join(format!("seek_playing_{}.wav", std::process::id()));
        write_wav(&path, 3);
        for dst_rate in [44_100u32, 48_000] {
            let shared = Arc::new(DecoderWaitState::new(Arc::new(VolumeControl::new())));
            let tel = StreamSharedTelemetry::new(1);
            let (ctrl_tx, ctrl_rx) = mpsc::channel();
            let decoder = spawn_decoder_thread(
                prepare_track(&path, None, None).unwrap(),
                ResamplerMode::Sinc64,
                Arc::clone(&shared),
                tel.clone(),
                Arc::new(AtomicBool::new(false)),
                ctrl_tx,
            )
            .unwrap();
            for (epoch, seek_ms) in [(1, 1_500u64), (2, 500), (3, 2_500), (4, 0)] {
                shared.set_paused();
                tel.decode_eof.store(false, Ordering::Release);
                let (producer, mut consumer) = RingBuffer::<f32>::new(16_384);
                shared.reconfigure_and_run(DecoderReconfigure {
                    producer,
                    dst_rate,
                    dst_channels: 2,
                    seek_ms: Some(seek_ms),
                    epoch,
                });
                let deadline = Instant::now() + Duration::from_secs(20);
                let mut samples = 0usize;
                loop {
                    let eof = tel.decode_eof.load(Ordering::Acquire);
                    let ready = consumer.slots();
                    if ready > 0 {
                        consumer.read_chunk(ready).unwrap().commit_all();
                        samples += ready;
                    } else if eof {
                        break;
                    } else {
                        assert!(Instant::now() < deadline, "декодер застрял после перемотки на {seek_ms} мс");
                        thread::sleep(Duration::from_millis(1));
                    }
                }
                let frames = samples as u64 / 2;
                let expected = (3_000 - seek_ms) * u64::from(dst_rate) / 1000;
                assert!(frames.abs_diff(expected) <= 4096, "{seek_ms} мс: кадров {frames}, ожидалось ~{expected}");
            }
            shared.shutdown();
            decoder.join().unwrap().unwrap();
            assert!(ctrl_rx.try_recv().is_err(), "декодер сообщил об ошибке");
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn reopen_keeps_visual_limit_of_the_track() {
        // Перечтение при перемотке открывает файл с тем же лимитом обложек, что и исходное открытие.
        let path = std::env::temp_dir().join(format!("seek_limit_{}.wav", std::process::id()));
        write_wav(&path, 1);
        let mut slot = Some(prepare_track(&path, Some(0), None).unwrap());
        let (src, _, _, _, _) = Source::from_prepared(&mut slot).unwrap();
        assert_eq!(src.limit_visual_bytes, Some(0));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn preload_is_refused_while_a_switch_is_in_flight() {
        // Переход начался уже после проверки `switch_busy`: предзагрузку не перезаписываем.
        let path = std::env::temp_dir().join(format!("seek_preload_{}.wav", std::process::id()));
        write_wav(&path, 1);
        let shared = DecoderWaitState::new(Arc::new(VolumeControl::new()));
        shared.mu.lock().unwrap().switching = true;
        let next = prepare_track(&path, None, None).unwrap();
        assert!(!shared.set_preload_unless_busy(next));
        assert!(shared.lock().preload.is_none());
        shared.mu.lock().unwrap().switching = false;
        let next = prepare_track(&path, None, None).unwrap();
        assert!(shared.set_preload_unless_busy(next));
        assert!(shared.lock().preload.is_some());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn reconfigure_with_seek_drops_the_duplicate_pending_seek() {
        // Пауза → Seek → Play: позиция уходит в `reconf.seek_ms`, отложенная перемотка не нужна.
        let shared = DecoderWaitState::new(Arc::new(VolumeControl::new()));
        shared.seek_while_paused(30_000);
        let (producer, _consumer) = RingBuffer::<f32>::new(16);
        shared.reconfigure_and_run(DecoderReconfigure {
            producer,
            dst_rate: 44_100,
            dst_channels: 2,
            seek_ms: Some(30_000),
            epoch: 1,
        });
        let g = shared.lock();
        assert!(g.pending_seek_ms.is_none());
        assert!(g.running);
    }

    #[test]
    fn force_commit_waits_for_a_switch_being_handed_over() {
        // Переход начат декодером, его отметка появится позже: команда, которая требует
        // коммита, ждёт её, а не пропускает переход (иначе Seek ушёл бы на старый трек).
        let shared = Arc::new(DecoderWaitState::new(Arc::new(VolumeControl::new())));
        shared.mu.lock().unwrap().switching = true;
        let decoder = Arc::clone(&shared);
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            let mut g = decoder.lock();
            g.switches.push_back(SwitchMark {
                boundary: 10,
                info: TrackInfo {
                    seq: 0,
                    path: PathBuf::from("next.flac"),
                    codec_name: String::new(),
                    source_sample_rate: 44_100,
                    source_channels: 2,
                    duration_ms: Some(10),
                },
            });
            g.switching = false;
            decoder.cv.notify_all();
        });
        let mark = shared.take_reached_switch(0, true);
        handle.join().unwrap();
        assert_eq!(mark.map(|m| m.boundary), Some(10));
    }
}
