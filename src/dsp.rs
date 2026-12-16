//! Audio DSP: ring buffer, windowed FFT, log-spaced bands, automatic gain, smoothing.
//!
//! DSP choices, in short:
//!
//! * **Hann window + 4096-point FFT.** 4096 samples (about 85 ms at 48 kHz) gives
//!   enough low-frequency resolution for a 50 Hz first band while keeping the
//!   spectrum responsive. The Hann window has low sidelobes, so strong bass does
//!   not smear a lot of vertical stripes into neighboring bars. The mean (DC) is
//!   removed before windowing.
//! * **Log-spaced bands.** Pitch is perceived logarithmically, so bands are spaced
//!   by equal ratios (musical intervals), not equal Hz. Each band blends the
//!   interpolated magnitude at its geometric center with the RMS of all FFT bins
//!   it covers. The blend keeps narrow low bands smooth and wide high bands lively.
//! * **dB scale + automatic peak tracking.** Magnitudes are normalized to
//!   approximate amplitude, converted to dBFS, and mapped into a fixed window
//!   below a slowly released peak. A quiet track and a loud track therefore both
//!   fill the display; a gate keeps near-silence from amplifying noise.
//! * **Smoothing.** Band targets get a light [0.15, 0.70, 0.15] neighbor blur.
//!   Bars then rise with a fast exponential attack and fall at `gravity` full
//!   heights per second, which gives the classic "gravity drop" without jitter.

use std::collections::VecDeque;
use std::f32::consts::PI;
use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

/// Samples analyzed per DSP frame (the ring buffer holds the most recent 4096).
pub const FFT_SIZE: usize = 4096;

const MAX_BAR_COUNT: usize = 1024;
const DEFAULT_SAMPLE_RATE: u32 = 48_000;

/// Frame peaks below this level are treated as silence (about -70 dBFS).
const SILENCE_GATE_DB: f32 = -70.0;
/// Dynamic range shown at sensitivity 1.0. Higher sensitivity narrows this window.
const DISPLAY_RANGE_DB: f32 = 54.0;
/// Time constant for the automatic peak to follow a louder signal.
const PEAK_ATTACK_SECS: f32 = 0.035;
/// How fast the automatic peak falls, in dB per second.
const PEAK_RELEASE_DB_PER_SEC: f32 = 10.0;
/// After this much continuous digital silence, re-arm the peak for the next sound.
const SILENCE_RESET_SECS: f32 = 0.30;
/// Time constant for a bar rising toward a higher target.
const ATTACK_TAU_SECS: f32 = 0.028;
/// Neighbor blend weights: left, center, right. Light on purpose.
const NEIGHBOR_WEIGHT: f32 = 0.15;
const MIN_DB: f32 = -180.0;

#[derive(Debug, Clone, Copy)]
struct Band {
    lo_bin: f32,
    hi_bin: f32,
    center_bin: f32,
}

pub struct Dsp {
    fft: Arc<dyn Fft<f32>>,
    window: Vec<f32>,
    window_sum: f32,
    scratch: Vec<Complex<f32>>,

    /// Ring buffer of the most recent mono samples.
    ring: VecDeque<f32>,

    /// Reused scratch buffers so a frame does not allocate.
    frame: Vec<f32>,
    fft_buf: Vec<Complex<f32>>,
    magnitudes: Vec<f32>,
    band_db: Vec<f32>,
    targets: Vec<f32>,
    blurred: Vec<f32>,

    bands: Vec<Band>,
    bars: Vec<f32>,

    sample_rate: u32,
    bar_count: usize,
    freq_min: f32,
    freq_max: f32,
    gravity: f32,

    peak_db: f32,
    silent_secs: f32,
}

impl Dsp {
    pub fn new(
        sample_rate: u32,
        bar_count: usize,
        freq_min: f32,
        freq_max: f32,
        gravity: f32,
    ) -> Self {
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);
        let scratch_len = fft.get_inplace_scratch_len();

        // Symmetric Hann window. A small DC-removal step happens per frame.
        // Normalization uses the actual window sum, so the form only affects
        // leakage, not the displayed level.
        let mut window = vec![0.0_f32; FFT_SIZE];
        let mut window_sum = 0.0_f32;
        let denominator = (FFT_SIZE - 1) as f32;
        for (index, value) in window.iter_mut().enumerate() {
            let w = 0.5 - 0.5 * (2.0 * PI * index as f32 / denominator).cos();
            *value = w;
            window_sum += w;
        }

        let bar_count = bar_count.clamp(1, MAX_BAR_COUNT);
        let mut dsp = Self {
            fft,
            window,
            window_sum: window_sum.max(1.0),
            scratch: vec![Complex::new(0.0, 0.0); scratch_len],
            ring: VecDeque::with_capacity(FFT_SIZE),
            frame: vec![0.0; FFT_SIZE],
            fft_buf: vec![Complex::new(0.0, 0.0); FFT_SIZE],
            magnitudes: vec![0.0; FFT_SIZE / 2 + 1],
            band_db: vec![MIN_DB; bar_count],
            targets: vec![0.0; bar_count],
            blurred: vec![0.0; bar_count],
            bands: Vec::with_capacity(bar_count),
            bars: vec![0.0; bar_count],
            sample_rate: if sample_rate == 0 {
                DEFAULT_SAMPLE_RATE
            } else {
                sample_rate
            },
            bar_count,
            freq_min,
            freq_max,
            gravity: gravity.clamp(0.01, 50.0),
            peak_db: SILENCE_GATE_DB,
            silent_secs: 0.0,
        };
        dsp.rebuild_bands();
        dsp
    }

    pub fn bar_count(&self) -> usize {
        self.bar_count
    }

    pub fn bars(&self) -> &[f32] {
        &self.bars
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Re-plan the log-spaced bands for the current sample rate, range, and bar count.
    fn rebuild_bands(&mut self) {
        let sample_rate = self.sample_rate as f32;
        let bin_hz = sample_rate / FFT_SIZE as f32;

        // Keep the top band below the Nyquist frequency when a device runs at a
        // low sample rate. The normal 44.1/48 kHz case is unaffected for 16 kHz.
        let top_limit = sample_rate * 0.5 * 0.95;
        let max_freq = self.freq_max.min(top_limit).max(20.0);
        let min_freq = self.freq_min.min(max_freq * 0.5).max(1.0);
        let ratio = max_freq / min_freq;
        let count = self.bar_count;

        self.bands.clear();
        for index in 0..count {
            let t0 = index as f32 / count as f32;
            let t1 = (index + 1) as f32 / count as f32;
            let lo = min_freq * ratio.powf(t0);
            let hi = min_freq * ratio.powf(t1);
            let center = (lo * hi).sqrt();
            self.bands.push(Band {
                lo_bin: lo / bin_hz,
                hi_bin: hi / bin_hz,
                center_bin: center / bin_hz,
            });
        }
    }

    /// Change the number of bars, resampling the current heights so a resize or
    /// layout change does not make the display flash empty.
    pub fn set_bar_count(&mut self, count: usize) {
        let count = count.clamp(1, MAX_BAR_COUNT);
        if count == self.bar_count {
            return;
        }

        let old = &self.bars;
        let new_bars: Vec<f32> = (0..count)
            .map(|index| {
                if old.is_empty() {
                    0.0
                } else if count == 1 {
                    old[old.len() / 2]
                } else {
                    let position = index as f32 * (old.len() - 1) as f32 / (count - 1) as f32;
                    let lower = position.floor() as usize;
                    let upper = (lower + 1).min(old.len() - 1);
                    let frac = position - lower as f32;
                    old[lower] * (1.0 - frac) + old[upper] * frac
                }
            })
            .collect();

        self.bars = new_bars;
        self.band_db = vec![MIN_DB; count];
        self.targets = vec![0.0; count];
        self.blurred = vec![0.0; count];
        self.bar_count = count;
        self.rebuild_bands();
    }

    /// Follow a new shared-mode sample rate. The ring is cleared because old
    /// samples were recorded at the previous rate.
    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        if sample_rate != self.sample_rate && sample_rate > 0 {
            self.sample_rate = sample_rate;
            self.clear_ring();
            self.rebuild_bands();
        }
    }

    pub fn push_samples(&mut self, samples: &[f32]) {
        for &sample in samples {
            if self.ring.len() == FFT_SIZE {
                self.ring.pop_front();
            }
            self.ring
                .push_back(if sample.is_finite() { sample } else { 0.0 });
        }
    }

    /// Feed zeros while the loopback stream is silent, so old audio leaves the ring.
    pub fn push_silence(&mut self, count: usize) {
        if count >= FFT_SIZE {
            self.ring.clear();
            self.ring.resize(FFT_SIZE, 0.0);
            return;
        }
        for _ in 0..count {
            if self.ring.len() == FFT_SIZE {
                self.ring.pop_front();
            }
            self.ring.push_back(0.0);
        }
    }

    /// Discard buffered samples and re-arm the peak tracker. Used on pause/resume
    /// and stream changes; `bars` itself is kept so the picture does not jump.
    pub fn clear_ring(&mut self) {
        self.ring.clear();
        self.peak_db = SILENCE_GATE_DB;
        self.silent_secs = 0.0;
    }

    /// Advance one display frame.
    ///
    /// `dt` is the real time since the previous frame in seconds, so attack and
    /// gravity behave the same at 30, 60, or 120 FPS. `sensitivity` scales the
    /// shown dB window (1.0 is the default).
    pub fn process_frame(&mut self, dt: f32, sensitivity: f32) {
        let dt = if dt.is_finite() {
            dt.clamp(0.0, 0.1)
        } else {
            0.0
        };

        // 1. Put the newest samples at the end of the frame and zero-pad the start.
        let missing = FFT_SIZE - self.ring.len();
        self.frame[..missing].fill(0.0);
        for (slot, &sample) in self.frame[missing..].iter_mut().zip(self.ring.iter()) {
            *slot = sample;
        }

        // 2. Remove DC, then apply the Hann window.
        let mean = self.frame.iter().sum::<f32>() / FFT_SIZE as f32;
        for index in 0..FFT_SIZE {
            self.frame[index] = (self.frame[index] - mean) * self.window[index];
        }

        // 3. Forward FFT and one-sided magnitude, scaled toward sine amplitude.
        for index in 0..FFT_SIZE {
            self.fft_buf[index] = Complex::new(self.frame[index], 0.0);
        }
        self.fft
            .process_with_scratch(&mut self.fft_buf, &mut self.scratch);
        let magnitude_scale = 2.0 / self.window_sum;
        for index in 0..self.magnitudes.len() {
            let value = self.fft_buf[index];
            self.magnitudes[index] = value.re.hypot(value.im) * magnitude_scale;
        }

        // 4. Collapse bins into the log-spaced bands.
        let max_bin = self.magnitudes.len() - 1;
        let mut frame_peak_db = MIN_DB;
        for index in 0..self.bar_count {
            let band = self.bands[index];

            let center = band.center_bin.clamp(1.0, max_bin as f32);
            let center_lo = center.floor() as usize;
            let center_hi = (center_lo + 1).min(max_bin);
            let center_frac = center - center_lo as f32;
            let center_mag = self.magnitudes[center_lo] * (1.0 - center_frac)
                + self.magnitudes[center_hi] * center_frac;

            let lo = (band.lo_bin.floor() as isize).clamp(1, max_bin as isize) as usize;
            let hi = (band.hi_bin.ceil() as isize).clamp(1, max_bin as isize) as usize;
            let (start, end) = if lo <= hi {
                (lo, hi)
            } else {
                (center_lo.clamp(1, max_bin), center_hi.clamp(1, max_bin))
            };
            let mut sum_squares = 0.0_f32;
            for &magnitude in &self.magnitudes[start..=end] {
                sum_squares += magnitude * magnitude;
            }
            let rms = (sum_squares / (end - start + 1) as f32).sqrt();

            // Half local center magnitude, half energy across the band.
            let amplitude = 0.5 * center_mag + 0.5 * rms;
            let db = 20.0 * amplitude.max(1.0e-9).log10();
            self.band_db[index] = db.max(MIN_DB);
            frame_peak_db = frame_peak_db.max(db);
        }

        // 5. Automatic gain: follow louder audio quickly, release slowly, and
        //    gate near-silence so background noise is not blown up.
        let silent = frame_peak_db < SILENCE_GATE_DB;
        if silent {
            self.silent_secs += dt;
            self.peak_db = (self.peak_db - PEAK_RELEASE_DB_PER_SEC * dt).max(SILENCE_GATE_DB);
            if self.silent_secs >= SILENCE_RESET_SECS {
                self.peak_db = SILENCE_GATE_DB;
            }
        } else {
            self.silent_secs = 0.0;
            if frame_peak_db > self.peak_db {
                let follow = 1.0 - (-dt / PEAK_ATTACK_SECS).exp();
                self.peak_db += (frame_peak_db - self.peak_db) * follow;
            } else {
                self.peak_db = (self.peak_db - PEAK_RELEASE_DB_PER_SEC * dt).max(frame_peak_db);
            }
            self.peak_db = self.peak_db.max(SILENCE_GATE_DB);
        }

        let sensitivity = if sensitivity.is_finite() {
            sensitivity.clamp(0.4, 2.0)
        } else {
            1.0
        };
        let range_db = (DISPLAY_RANGE_DB / sensitivity).clamp(20.0, 140.0);
        let floor_db = self.peak_db - range_db;
        for index in 0..self.bar_count {
            self.targets[index] = if silent {
                0.0
            } else {
                ((self.band_db[index] - floor_db) / range_db).clamp(0.0, 1.0)
            };
        }

        // 6. A light neighbor blur softens isolated spikes and noisy bins.
        if self.bar_count == 1 {
            self.blurred[0] = self.targets[0];
        } else {
            for index in 0..self.bar_count {
                let left = self.targets[index.saturating_sub(1)];
                let center = self.targets[index];
                let right = self.targets[(index + 1).min(self.bar_count - 1)];
                self.blurred[index] = NEIGHBOR_WEIGHT * left
                    + (1.0 - 2.0 * NEIGHBOR_WEIGHT) * center
                    + NEIGHBOR_WEIGHT * right;
            }
        }

        // The blur lowers a lone peak a little. Rescale so the strongest bar
        // still reaches the top color of the gradient.
        let blurred_peak = self.blurred.iter().copied().fold(0.0_f32, f32::max);
        if blurred_peak > 0.0 {
            for value in &mut self.blurred {
                *value = (*value / blurred_peak).clamp(0.0, 1.0);
            }
        }

        // 7. Temporal smoothing: fast attack, constant "gravity" fall.
        let attack = 1.0 - (-dt / ATTACK_TAU_SECS).exp();
        let fall = self.gravity * dt;
        for index in 0..self.bar_count {
            let target = self.blurred[index];
            let current = self.bars[index];
            let next = if target >= current {
                current + (target - current) * attack
            } else {
                (current - fall).max(target)
            };
            self.bars[index] = if target <= 0.0 && next < 0.0005 {
                0.0
            } else {
                next.clamp(0.0, 1.0)
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn center_hz(index: usize, count: usize, low: f32, high: f32) -> f32 {
        let t = (index as f32 + 0.5) / count as f32;
        low * (high / low).powf(t)
    }

    fn press_tone(dsp: &mut Dsp, frequency: f32, amplitude: f32, sample_rate: f32, frames: usize) {
        let tone: Vec<f32> = (0..FFT_SIZE)
            .map(|i| amplitude * (2.0 * PI * frequency * i as f32 / sample_rate).sin())
            .collect();
        dsp.push_samples(&tone);
        for _ in 0..frames {
            dsp.process_frame(1.0 / 60.0, 1.0);
        }
    }

    #[test]
    fn band_centers_increase_and_stay_in_range() {
        let dsp = Dsp::new(48_000, 64, 50.0, 16_000.0, 1.4);
        assert_eq!(dsp.bands.len(), 64);
        let mut previous = 0.0;
        for band in &dsp.bands {
            let hz = band.center_bin * 48_000.0 / FFT_SIZE as f32;
            assert!(hz > previous);
            assert!((50.0..=16_000.0).contains(&hz));
            previous = hz;
        }
        let mut tuned = dsp;
        tuned.set_bar_count(96);
        assert_eq!(tuned.bar_count(), 96);
        assert_eq!(tuned.bands.len(), 96);
        assert_eq!(tuned.bars().len(), 96);
    }

    #[test]
    fn tone_peaks_in_the_matching_log_band() {
        let count = 64;
        let mut dsp = Dsp::new(48_000, count, 50.0, 16_000.0, 1.4);
        press_tone(&mut dsp, 1000.0, 0.5, 48_000.0, 30);

        let (peak_index, peak_value) =
            dsp.bars()
                .iter()
                .copied()
                .enumerate()
                .fold(
                    (0, 0.0_f32),
                    |best, item| if item.1 > best.1 { item } else { best },
                );
        let expected = (0..count)
            .min_by(|&a, &b| {
                let da = (center_hz(a, count, 50.0, 16_000.0) - 1000.0).abs();
                let db = (center_hz(b, count, 50.0, 16_000.0) - 1000.0).abs();
                da.total_cmp(&db)
            })
            .unwrap_or(0);
        assert!(
            peak_index.abs_diff(expected) <= 1,
            "peak {peak_index}, expected {expected}"
        );
        assert!(peak_value > 0.95, "peak was {peak_value}");
    }

    #[test]
    fn automatic_gain_fills_bars_for_quiet_and_loud_audio() {
        for amplitude in [0.01_f32, 0.9_f32] {
            let mut dsp = Dsp::new(48_000, 48, 50.0, 16_000.0, 1.4);
            press_tone(&mut dsp, 440.0, amplitude, 48_000.0, 40);
            let peak = dsp.bars().iter().copied().fold(0.0_f32, f32::max);
            assert!(peak > 0.95, "amplitude {amplitude} peaked at {peak}");
        }
    }

    #[test]
    fn silence_falls_at_gravity_speed_then_reaches_zero() {
        // 1.4 heights per second: a full bar is gone after about 0.7 seconds.
        let gravity = 1.4_f32;
        let mut dsp = Dsp::new(48_000, 48, 50.0, 16_000.0, gravity);
        press_tone(&mut dsp, 1000.0, 0.5, 48_000.0, 40);

        let before = dsp.bars().iter().copied().fold(0.0_f32, f32::max);
        assert!(before > 0.9);

        dsp.clear_ring();
        let dt = 1.0 / 60.0;
        dsp.process_frame(dt, 1.0);
        let after_one = dsp.bars().iter().copied().fold(0.0_f32, f32::max);
        let expected = (before - gravity * dt).max(0.0);
        assert!(
            (after_one - expected).abs() < 0.001,
            "after one frame {after_one}, expected {expected}"
        );

        for _ in 0..120 {
            dsp.process_frame(dt, 1.0);
        }
        let after_silence = dsp.bars().iter().copied().fold(0.0_f32, f32::max);
        assert!(after_silence < 0.001, "bars did not decay: {after_silence}");
    }

    #[test]
    fn resizing_the_bar_count_keeps_the_display_continuous() {
        let mut dsp = Dsp::new(48_000, 16, 50.0, 16_000.0, 1.4);
        press_tone(&mut dsp, 1000.0, 0.5, 48_000.0, 40);
        let before = dsp.bars().to_vec();
        dsp.set_bar_count(64);
        let peak = dsp.bars().iter().copied().fold(0.0_f32, f32::max);
        assert!(peak > 0.5, "resize lost the bar shape: {peak}");
        assert_eq!(dsp.bars().len(), 64);
        assert!(before.iter().copied().fold(0.0_f32, f32::max) > 0.9);
    }
}
