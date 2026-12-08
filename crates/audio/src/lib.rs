//! Audio playback engine for the player.
//!
//! Defaults: WASAPI shared mode, 2 output channels (device default as
//! fallback), device default sample rate, f32 samples, `rubato` 64-tap Blackman sinc resampler
//! (128x oversampling, linear interpolation), Symphonia with embedded artwork dropped
//! (#619 vendor patch), MMCSS "Pro Audio" on the decoder thread, and device-loss handling
//! with `Paused(NoDevice)` (no auto-start).
//!
//! Usage: create an [`AudioEngine`], take its event receiver with
//! [`AudioEngine::take_events`], then drive it with the methods or through [`AudioBackend`].

use std::path::Path;

mod device_watch;
mod engine;
mod eq;
mod live_source;
mod mmcss;
mod stretch;

pub use engine::{
    AudioEngine, AudioEvent, AudioState, EngineConfig, EngineTelemetry, MAX_CROSSFADE_MS, PauseReason, ResamplerMode,
    StreamLossKind, TrackInfo, classify_stream_error, is_device_loss_backend_error,
};
pub use eq::{EQ_BANDS, EQ_FREQUENCIES, EQ_MAX_DB, EqSettings};
pub use live_source::LiveSource;
pub use stretch::{SPEED_MAX, SPEED_MIN, sanitize_speed};

/// Minimal control surface for playback. Every method takes `&self`, so an implementation can
/// be shared between threads. [`AudioEngine`] implements it by forwarding to its control thread.
pub trait AudioBackend: Send {
    /// Returns the `seq` of the opened track (see [`TrackInfo::seq`]).
    fn open(&self, path: &Path) -> anyhow::Result<u64>;
    /// Opens a file that is still being downloaded (`.part`), reading it through `feed`.
    fn open_live(&self, path: &Path, feed: std::sync::Arc<core_model::live::LiveFile>) -> anyhow::Result<u64>;
    fn play(&self) -> anyhow::Result<()>;
    fn pause(&self) -> anyhow::Result<()>;
    fn stop(&self) -> anyhow::Result<()>;
    fn seek(&self, position_ms: u64) -> anyhow::Result<()>;
    /// `volume` is clamped to `0.0..=1.0`.
    fn set_volume(&self, volume: f32);
    fn set_muted(&self, muted: bool);
    /// Per-track linear gain factor (default 1.0). Effective gain is `muted ? 0 : volume * track`.
    fn set_track_gain(&self, gain: f32);
    /// 10-band equalizer and preamp (see [`EqSettings`]).
    fn set_equalizer(&self, settings: EqSettings);
    /// Queues `path` for a gapless switch at the end of the current track (see
    /// `AudioEngine::preload`).
    fn preload(&self, path: &Path, track_gain: f32, crossfade_ms: u32) -> anyhow::Result<u64>;
    /// Drops a queued gapless switch.
    fn clear_preload(&self) -> anyhow::Result<()>;
}

impl AudioBackend for AudioEngine {
    fn open(&self, path: &Path) -> anyhow::Result<u64> {
        AudioEngine::open(self, path).map(|info| info.seq)
    }

    fn open_live(&self, path: &Path, feed: std::sync::Arc<core_model::live::LiveFile>) -> anyhow::Result<u64> {
        AudioEngine::open_live(self, path, feed).map(|info| info.seq)
    }

    fn play(&self) -> anyhow::Result<()> {
        AudioEngine::play(self)
    }

    fn pause(&self) -> anyhow::Result<()> {
        AudioEngine::pause(self)
    }

    fn stop(&self) -> anyhow::Result<()> {
        AudioEngine::stop(self)
    }

    fn seek(&self, position_ms: u64) -> anyhow::Result<()> {
        AudioEngine::seek(self, position_ms)
    }

    fn set_volume(&self, volume: f32) {
        AudioEngine::set_volume(self, volume)
    }

    fn set_muted(&self, muted: bool) {
        AudioEngine::set_muted(self, muted)
    }

    fn set_track_gain(&self, gain: f32) {
        AudioEngine::set_track_gain(self, gain)
    }

    fn set_equalizer(&self, settings: EqSettings) {
        AudioEngine::set_equalizer(self, settings)
    }

    fn preload(&self, path: &Path, track_gain: f32, crossfade_ms: u32) -> anyhow::Result<u64> {
        AudioEngine::preload(self, path, track_gain, crossfade_ms)
    }

    fn clear_preload(&self) -> anyhow::Result<()> {
        AudioEngine::clear_preload(self)
    }
}
