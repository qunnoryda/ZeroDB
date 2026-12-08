//! Изменение скорости воспроизведения с сохранением тона (WSOLA).
//!
//! Входной сигнал режется на окна по 40 мс (окно Ханна, перекрытие 50 %). Окна выкладываются на
//! выход с постоянным шагом, а на входе шаг умножен на скорость. Каждое следующее окно ищется в
//! пределах ±12 мс от идеального места так, чтобы оно лучше всего продолжало предыдущее
//! (максимум нормированной корреляции), — это убирает «эхо» и щелчки на стыках.
//! Работает в формате источника (до ресемплера), interleaved f32.

use std::f32::consts::PI;

pub const SPEED_MIN: f32 = 0.5;
pub const SPEED_MAX: f32 = 2.0;

/// Длина окна, секунды.
const WINDOW_SECONDS: f64 = 0.040;
/// Насколько окно может сдвинуться от идеального места при поиске, секунды.
const TOLERANCE_SECONDS: f64 = 0.012;
/// Шаг по отсчётам при сравнении окон (экономия процессора; на точность почти не влияет).
const CORR_STRIDE: usize = 3;

/// NaN и бесконечность дают 1.0; остальное зажимается в `SPEED_MIN..=SPEED_MAX`.
pub fn sanitize_speed(speed: f32) -> f32 {
    if speed.is_finite() { speed.clamp(SPEED_MIN, SPEED_MAX) } else { 1.0 }
}

/// Скорость считается обычной (обработка не нужна).
pub fn is_unity(speed: f32) -> bool {
    (speed - 1.0).abs() < 1e-4
}

pub struct Stretcher {
    channels: usize,
    /// Длина окна в кадрах (чётная).
    win: usize,
    /// Шаг на выходе в кадрах (`win / 2`).
    hop: usize,
    /// Допуск поиска в кадрах.
    tol: usize,
    window: Vec<f32>,
    speed: f64,
    /// Накопленный вход, interleaved.
    input: Vec<f32>,
    /// Номер кадра (от начала потока) для `input[0]`.
    input_start: u64,
    /// Идеальное начало следующего окна на входе (номер кадра).
    ana_pos: f64,
    /// Начало предыдущего выбранного окна.
    prev_pos: Option<u64>,
    /// Накопитель перекрытия, `win * channels`.
    acc: Vec<f32>,
    mono_ref: Vec<f32>,
    mono_cand: Vec<f32>,
}

impl Stretcher {
    pub fn new(rate: u32, channels: usize, speed: f32) -> Self {
        let rate = f64::from(rate.max(8_000));
        let win = (((rate * WINDOW_SECONDS).round() as usize).max(64)) & !1;
        let hop = win / 2;
        let tol = ((rate * TOLERANCE_SECONDS).round() as usize).max(8);
        let channels = channels.max(1);
        // Периодическое окно Ханна: при перекрытии 50 % сумма окон ровно 1.
        let window = (0..win).map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / win as f32).cos()).collect();
        Self {
            channels,
            win,
            hop,
            tol,
            window,
            speed: f64::from(sanitize_speed(speed)),
            input: Vec::new(),
            input_start: 0,
            ana_pos: 0.0,
            prev_pos: None,
            acc: vec![0.0; win * channels],
            mono_ref: Vec::with_capacity(win),
            mono_cand: Vec::new(),
        }
    }

    pub fn set_speed(&mut self, speed: f32) {
        self.speed = f64::from(sanitize_speed(speed));
    }

    fn input_end(&self) -> u64 {
        self.input_start + (self.input.len() / self.channels) as u64
    }

    /// Моно-сумма кадров `[from, from + len)` (кадры должны быть во входе).
    fn mono(&self, from: u64, len: usize, out: &mut Vec<f32>) {
        out.clear();
        let ch = self.channels;
        let base = (from - self.input_start) as usize * ch;
        for f in 0..len {
            let i = base + f * ch;
            out.push(self.input[i..i + ch].iter().sum());
        }
    }

    /// Начало окна в пределах `center ± tol`, лучше всего продолжающего окно с началом `target`.
    fn best_start(&mut self, center: u64, target: u64) -> u64 {
        let lo = center.saturating_sub(self.tol as u64).max(self.input_start);
        let hi = center + self.tol as u64;
        let len = self.hop;
        let mut reference = std::mem::take(&mut self.mono_ref);
        self.mono(target, len, &mut reference);
        let mut cand = std::mem::take(&mut self.mono_cand);
        self.mono(lo, (hi - lo) as usize + len, &mut cand);

        let score = |off: usize| -> f32 {
            let (mut dot, mut energy) = (0.0f32, 1e-9f32);
            let mut i = 0;
            while i < len {
                let c = cand[off + i];
                dot += c * reference[i];
                energy += c * c;
                i += CORR_STRIDE;
            }
            dot / energy.sqrt()
        };
        // Грубый проход с шагом 2, затем уточнение соседей.
        let span = (hi - lo) as usize;
        let mut best = 0usize;
        let mut best_score = f32::MIN;
        let mut off = 0;
        while off <= span {
            let s = score(off);
            if s > best_score {
                best_score = s;
                best = off;
            }
            off += 2;
        }
        for off in [best.saturating_sub(1), (best + 1).min(span)] {
            let s = score(off);
            if s > best_score {
                best_score = s;
                best = off;
            }
        }
        self.mono_ref = reference;
        self.mono_cand = cand;
        lo + best as u64
    }

    /// Принимает кадры источника и дописывает в `out` готовый результат (interleaved).
    pub fn process(&mut self, pcm: &[f32], out: &mut Vec<f32>) {
        self.input.extend_from_slice(pcm);
        let ch = self.channels;
        loop {
            let center = self.ana_pos.round().max(0.0) as u64;
            let target = self.prev_pos.map(|p| p + self.hop as u64);
            let need_end = (center + self.tol as u64).max(target.unwrap_or(0)) + self.win as u64;
            if self.input_end() < need_end {
                break;
            }
            let start = match target {
                None => center.max(self.input_start),
                Some(t) => self.best_start(center, t),
            };
            // Наложение окна.
            let base = (start - self.input_start) as usize * ch;
            for f in 0..self.win {
                let w = self.window[f];
                for c in 0..ch {
                    self.acc[f * ch + c] += self.input[base + f * ch + c] * w;
                }
            }
            // Первая половина накопителя готова.
            out.extend_from_slice(&self.acc[..self.hop * ch]);
            self.acc.copy_within(self.hop * ch.., 0);
            let tail = self.acc.len() - self.hop * ch;
            self.acc[tail..].fill(0.0);

            self.prev_pos = Some(start);
            self.ana_pos += self.hop as f64 * self.speed;
            // Вход до этих кадров больше не понадобится.
            let keep_from = (start + self.hop as u64)
                .min((self.ana_pos - self.tol as f64).max(0.0) as u64)
                .max(self.input_start);
            let drop = (keep_from - self.input_start) as usize * ch;
            if drop > 0 {
                self.input.drain(..drop);
                self.input_start = keep_from;
            }
        }
    }

    /// Дописывает хвост: вход добивается тишиной, чтобы последние кадры прошли через окна.
    /// После этого объект начинается заново.
    pub fn flush(&mut self, out: &mut Vec<f32>) {
        let pad = vec![0.0f32; (self.win + 2 * self.tol) * self.channels];
        let wanted = ((self.input_end() as f64 - self.ana_pos).max(0.0) / self.speed) as usize * self.channels;
        let before = out.len();
        self.process(&pad, out);
        // Тишину после конца сигнала не отдаём.
        let produced = out.len() - before;
        let accumulated = self.hop * self.channels; // полуокно, уже лежавшее в накопителе
        out.truncate(before + produced.min(wanted + accumulated));
        self.reset();
    }

    pub fn reset(&mut self) {
        self.input.clear();
        self.input_start = 0;
        self.ana_pos = 0.0;
        self.prev_pos = None;
        self.acc.fill(0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, freq: f32, secs: f32, channels: usize) -> Vec<f32> {
        let n = (rate as f32 * secs) as usize;
        let mut v = Vec::with_capacity(n * channels);
        for i in 0..n {
            let s = (2.0 * PI * freq * i as f32 / rate as f32).sin() * 0.5;
            for _ in 0..channels {
                v.push(s);
            }
        }
        v
    }

    fn run(speed: f32, input: &[f32], channels: usize) -> Vec<f32> {
        let mut st = Stretcher::new(44_100, channels, speed);
        let mut out = Vec::new();
        for chunk in input.chunks(1152 * channels) {
            st.process(chunk, &mut out);
        }
        st.flush(&mut out);
        out
    }

    /// Число переходов через ноль на секунду: тон не должен меняться.
    fn zero_crossings_per_sec(x: &[f32], channels: usize, rate: f32) -> f32 {
        let mono: Vec<f32> = x.chunks(channels).map(|f| f[0]).collect();
        // Края с окнами пропускаем.
        let body = &mono[mono.len() / 10..mono.len() * 9 / 10];
        let n = body.windows(2).filter(|w| (w[0] < 0.0) != (w[1] < 0.0)).count();
        n as f32 / (body.len() as f32 / rate)
    }

    #[test]
    fn length_follows_speed_and_pitch_is_kept() {
        let input = sine(44_100, 440.0, 4.0, 2);
        for speed in [0.5f32, 0.75, 1.25, 1.5, 2.0] {
            let out = run(speed, &input, 2);
            let expected = input.len() as f32 / speed;
            let ratio = out.len() as f32 / expected;
            assert!((0.97..1.03).contains(&ratio), "speed {speed}: length ratio {ratio}");
            let zc = zero_crossings_per_sec(&out, 2, 44_100.0);
            assert!((zc - 880.0).abs() < 25.0, "speed {speed}: {zc} crossings/s");
        }
    }

    #[test]
    fn steady_tone_keeps_its_level() {
        let input = sine(44_100, 220.0, 3.0, 1);
        let out = run(1.5, &input, 1);
        let body = &out[out.len() / 5..out.len() * 4 / 5];
        let peak = body.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!((0.42..0.58).contains(&peak), "peak {peak}");
    }

    #[test]
    fn sanitize() {
        assert_eq!(sanitize_speed(f32::NAN), 1.0);
        assert_eq!(sanitize_speed(5.0), SPEED_MAX);
        assert_eq!(sanitize_speed(0.1), SPEED_MIN);
        assert!(is_unity(1.0));
        assert!(!is_unity(1.05));
    }
}
