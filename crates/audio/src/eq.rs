//! 10-band graphic equalizer (peaking biquads, RBJ Audio EQ Cookbook) with a preamp.
//!
//! [`EqControl`] is shared lock-free between the control side (writer) and the decoder thread
//! (reader). The decoder owns an [`EqState`] per feeder: it rebuilds its coefficients when the
//! control version or the output rate changes, and keeps the filter state across rebuilds, so a
//! slider move does not click.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// Number of bands.
pub const EQ_BANDS: usize = 10;
/// Band centre frequencies, Hz.
pub const EQ_FREQUENCIES: [f32; EQ_BANDS] = [31.0, 62.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0];
/// Band and preamp limit, dB (both directions).
pub const EQ_MAX_DB: f32 = 12.0;
/// Bandwidth of one band: one octave.
const Q: f32 = std::f32::consts::SQRT_2;

/// Equalizer settings: band gains and preamp in dB.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EqSettings {
    pub enabled: bool,
    pub preamp_db: f32,
    pub bands_db: [f32; EQ_BANDS],
}

impl Default for EqSettings {
    fn default() -> Self {
        Self { enabled: false, preamp_db: 0.0, bands_db: [0.0; EQ_BANDS] }
    }
}

fn clamp_db(db: f32) -> f32 {
    if db.is_finite() { db.clamp(-EQ_MAX_DB, EQ_MAX_DB) } else { 0.0 }
}

impl EqSettings {
    /// Settings with every value clamped to `±EQ_MAX_DB` (NaN becomes 0).
    pub fn sanitized(mut self) -> Self {
        self.preamp_db = clamp_db(self.preamp_db);
        for b in &mut self.bands_db {
            *b = clamp_db(*b);
        }
        self
    }

    /// The filter changes nothing: off, or every band and the preamp are at 0 dB.
    pub fn is_bypass(&self) -> bool {
        !self.enabled || (self.preamp_db == 0.0 && self.bands_db.iter().all(|b| *b == 0.0))
    }
}

/// Lock-free shared settings. `version` changes after every write.
#[derive(Debug)]
pub(crate) struct EqControl {
    version: AtomicU64,
    enabled: AtomicBool,
    preamp_bits: AtomicU32,
    band_bits: [AtomicU32; EQ_BANDS],
}

impl EqControl {
    pub(crate) fn new() -> Self {
        Self {
            version: AtomicU64::new(0),
            enabled: AtomicBool::new(false),
            preamp_bits: AtomicU32::new(0.0f32.to_bits()),
            band_bits: std::array::from_fn(|_| AtomicU32::new(0.0f32.to_bits())),
        }
    }

    pub(crate) fn set(&self, s: EqSettings) {
        let s = s.sanitized();
        self.enabled.store(s.enabled, Ordering::Relaxed);
        self.preamp_bits.store(s.preamp_db.to_bits(), Ordering::Relaxed);
        for (slot, db) in self.band_bits.iter().zip(s.bands_db) {
            slot.store(db.to_bits(), Ordering::Relaxed);
        }
        self.version.fetch_add(1, Ordering::Release);
    }

    fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    fn get(&self) -> EqSettings {
        EqSettings {
            enabled: self.enabled.load(Ordering::Relaxed),
            preamp_db: f32::from_bits(self.preamp_bits.load(Ordering::Relaxed)),
            bands_db: std::array::from_fn(|i| f32::from_bits(self.band_bits[i].load(Ordering::Relaxed))),
        }
    }
}

/// Normalised biquad coefficients (a0 = 1).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Coeffs {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
}

impl Coeffs {
    /// Peaking EQ (RBJ cookbook). `None` for a 0 dB band or a frequency at or above Nyquist.
    fn peaking(rate: u32, freq: f32, gain_db: f32) -> Option<Self> {
        if gain_db == 0.0 || rate == 0 || freq >= rate as f32 * 0.45 {
            return None;
        }
        let a = 10f32.powf(gain_db / 40.0);
        let w0 = 2.0 * std::f32::consts::PI * freq / rate as f32;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * Q);
        let a0 = 1.0 + alpha / a;
        Some(Self {
            b0: (1.0 + alpha * a) / a0,
            b1: (-2.0 * cos) / a0,
            b2: (1.0 - alpha * a) / a0,
            a1: (-2.0 * cos) / a0,
            a2: (1.0 - alpha / a) / a0,
        })
    }
}

/// Decoder-side filter state for one output format.
#[derive(Clone, Debug)]
pub(crate) struct EqState {
    rate: u32,
    channels: usize,
    /// Settings version the coefficients were built from (`u64::MAX` = never).
    version: u64,
    bypass: bool,
    preamp: f32,
    /// Active bands only.
    bands: Vec<Coeffs>,
    /// Transposed direct form II state: `[band][channel] = (z1, z2)`.
    z: Vec<[f32; 2]>,
}

impl EqState {
    pub(crate) fn new(rate: u32, channels: usize) -> Self {
        Self { rate, channels: channels.max(1), version: u64::MAX, bypass: true, preamp: 1.0, bands: Vec::new(), z: Vec::new() }
    }

    /// Picks up new settings, if any. Cheap when nothing changed (one atomic load).
    pub(crate) fn sync(&mut self, control: &EqControl) {
        let v = control.version();
        if v == self.version {
            return;
        }
        self.version = v;
        self.rebuild(control.get());
    }

    fn rebuild(&mut self, s: EqSettings) {
        let was_bypass = self.bypass;
        self.bypass = s.is_bypass();
        if self.bypass {
            return;
        }
        self.preamp = 10f32.powf(s.preamp_db / 20.0);
        let bands: Vec<Coeffs> = EQ_FREQUENCIES
            .iter()
            .zip(s.bands_db)
            .filter_map(|(f, db)| Coeffs::peaking(self.rate, *f, db))
            .collect();
        // Keep the state when the band layout is the same (a slider move); otherwise start clean.
        if was_bypass || bands.len() != self.bands.len() {
            self.z = vec![[0.0; 2]; bands.len() * self.channels];
        }
        self.bands = bands;
    }

    /// Filters one sample of channel `c` (not bypassed; `c < channels`).
    #[inline]
    pub(crate) fn sample(&mut self, c: usize, x: f32) -> f32 {
        let ch = self.channels;
        let mut x = x * self.preamp;
        for (b, k) in self.bands.iter().enumerate() {
            let z = &mut self.z[b * ch + c];
            let y = k.b0 * x + z[0];
            z[0] = k.b1 * x - k.a1 * y + z[1];
            z[1] = k.b2 * x - k.a2 * y;
            x = y;
        }
        x
    }

    /// Filters interleaved samples in place.
    #[cfg(test)]
    fn process(&mut self, samples: &mut [f32]) {
        if self.bypass {
            return;
        }
        let ch = self.channels;
        for frame in samples.chunks_exact_mut(ch) {
            for (c, s) in frame.iter_mut().enumerate() {
                *s = self.sample(c, *s);
            }
        }
    }

    pub(crate) fn is_bypass(&self) -> bool {
        self.bypass
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, freq: f32, frames: usize) -> Vec<f32> {
        (0..frames).map(|i| (2.0 * std::f32::consts::PI * freq * i as f32 / rate as f32).sin() * 0.25).collect()
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32).sqrt()
    }

    fn run(settings: EqSettings, freq: f32) -> f32 {
        let control = EqControl::new();
        control.set(settings);
        let mut st = EqState::new(48_000, 1);
        st.sync(&control);
        let mut x = sine(48_000, freq, 48_000);
        st.process(&mut x);
        rms(&x[24_000..]) / rms(&sine(48_000, freq, 48_000)[24_000..])
    }

    #[test]
    fn flat_is_bypass() {
        let mut s = EqSettings { enabled: true, ..Default::default() };
        assert!(s.is_bypass());
        s.bands_db[3] = 1.0;
        assert!(!s.is_bypass());
        s.enabled = false;
        assert!(s.is_bypass());
    }

    #[test]
    fn boost_and_cut_at_centre() {
        let mut s = EqSettings { enabled: true, ..Default::default() };
        s.bands_db[5] = 6.0; // 1 kHz
        let g = run(s, 1000.0);
        assert!((20.0 * g.log10() - 6.0).abs() < 0.3, "boost {g}");
        s.bands_db[5] = -6.0;
        let g = run(s, 1000.0);
        assert!((20.0 * g.log10() + 6.0).abs() < 0.3, "cut {g}");
    }

    #[test]
    fn far_band_barely_changes() {
        let mut s = EqSettings { enabled: true, ..Default::default() };
        s.bands_db[0] = 12.0; // 31 Hz
        let g = run(s, 8000.0);
        assert!((20.0 * g.log10()).abs() < 0.2, "8 kHz moved by {g}");
    }

    #[test]
    fn preamp_scales() {
        let s = EqSettings { enabled: true, preamp_db: -6.0, ..Default::default() };
        let g = run(s, 440.0);
        assert!((20.0 * g.log10() + 6.0).abs() < 0.05);
    }

    #[test]
    fn values_are_clamped_and_band_above_nyquist_skipped() {
        let mut s = EqSettings { enabled: true, preamp_db: f32::NAN, ..Default::default() };
        s.bands_db[9] = 40.0;
        let s = s.sanitized();
        assert_eq!(s.preamp_db, 0.0);
        assert_eq!(s.bands_db[9], EQ_MAX_DB);
        assert!(Coeffs::peaking(22_050, 16_000.0, 6.0).is_none());
    }

    #[test]
    fn output_stays_finite() {
        let mut s = EqSettings { enabled: true, ..Default::default() };
        s.bands_db = [EQ_MAX_DB; EQ_BANDS];
        let control = EqControl::new();
        control.set(s);
        let mut st = EqState::new(44_100, 2);
        st.sync(&control);
        let mut x = vec![0.9f32; 44_100 * 2];
        st.process(&mut x);
        assert!(x.iter().all(|v| v.is_finite()));
    }
}
