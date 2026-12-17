// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Fractional-position reading of audio, for matching two clocks.
//!
//! A sound card and the network never agree exactly on what 48 kHz is, so
//! audio crossing between them is read at positions that fall between
//! samples. [`SincKernel`] reconstructs the signal at such a position with a
//! Kaiser-windowed sinc, the textbook band-limited interpolator.

/// Source frames that contribute to each output frame.
pub const TAPS: usize = 64;
/// Positions between two samples that the table holds; values between
/// those are interpolated linearly, which at this density is below the
/// noise floor of 24-bit audio.
const PHASES: usize = 1024;
/// Kaiser window shape: about 120 dB of stopband rejection.
const BETA: f64 = 12.0;

/// Zeroth-order modified Bessel function of the first kind.
fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let half = x / 2.0;
    for k in 1..60 {
        term *= (half / k as f64).powi(2);
        sum += term;
        if term < sum * 1e-18 {
            break;
        }
    }
    sum
}

/// A windowed-sinc interpolation table, for [`crate::playout::Playout`] and
/// [`crate::capture`] to resample with. Build it once with
/// [`SincKernel::new`].
pub struct SincKernel {
    /// `PHASES + 1` rows of `TAPS` weights.
    table: Vec<f32>,
}

impl SincKernel {
    /// `cutoff` is the passband edge as a fraction of the source's Nyquist
    /// frequency: 1.0 when the output rate is at least the source rate, and
    /// output rate / source rate when it is lower, to keep out aliasing.
    pub fn new(cutoff: f64) -> Self {
        let cutoff = cutoff.clamp(0.05, 1.0);
        let half = (TAPS / 2) as f64;
        let i0_beta = bessel_i0(BETA);
        let mut table = Vec::with_capacity((PHASES + 1) * TAPS);
        for phase in 0..=PHASES {
            let fraction = phase as f64 / PHASES as f64;
            let mut row = [0f64; TAPS];
            for (tap, weight) in row.iter_mut().enumerate() {
                // Distance from the wanted position to this source frame.
                let x = tap as f64 - (half - 1.0) - fraction;
                let sinc = if x.abs() < 1e-12 {
                    1.0
                } else {
                    let a = std::f64::consts::PI * cutoff * x;
                    a.sin() / a
                };
                let u = (x / half).clamp(-1.0, 1.0);
                let window = bessel_i0(BETA * (1.0 - u * u).sqrt()) / i0_beta;
                *weight = cutoff * sinc * window;
            }
            // Unity gain at DC for every phase.
            let sum: f64 = row.iter().sum();
            table.extend(row.iter().map(|w| (w / sum) as f32));
        }
        SincKernel { table }
    }

    /// Reconstructs one frame.
    ///
    /// `source` holds at least [`TAPS`] interleaved frames; the frame
    /// produced lies `fraction` (0.0..=1.0) of the way from source frame
    /// `TAPS / 2 - 1` to the next one.
    #[inline]
    pub fn interpolate(&self, source: &[f32], channels: usize, fraction: f64, out: &mut [f32]) {
        let scaled = fraction.clamp(0.0, 1.0) * PHASES as f64;
        let phase = (scaled as usize).min(PHASES - 1);
        let blend = (scaled - phase as f64) as f32;
        let low = &self.table[phase * TAPS..(phase + 1) * TAPS];
        let high = &self.table[(phase + 1) * TAPS..(phase + 2) * TAPS];
        out[..channels].fill(0.0);
        for tap in 0..TAPS {
            let weight = low[tap] + blend * (high[tap] - low[tap]);
            let frame = &source[tap * channels..(tap + 1) * channels];
            for (sum, sample) in out[..channels].iter_mut().zip(frame) {
                *sum += weight * sample;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Worst error, in dB relative to full scale, reconstructing a sine of
    /// `frequency` (as a fraction of the sample rate) at many positions.
    fn worst_error_db(kernel: &SincKernel, frequency: f64) -> f64 {
        let tone = |position: f64| (std::f64::consts::TAU * frequency * position).sin();
        let source: Vec<f32> = (0..TAPS).map(|n| tone(n as f64) as f32).collect();
        let mut worst = 0f64;
        for step in 0..=997 {
            let fraction = step as f64 / 997.0;
            let mut out = [0f32];
            kernel.interpolate(&source, 1, fraction, &mut out);
            let exact = tone((TAPS / 2 - 1) as f64 + fraction);
            worst = worst.max((out[0] as f64 - exact).abs());
        }
        20.0 * worst.max(1e-12).log10()
    }

    #[test]
    fn reconstructs_tones_far_below_audibility() {
        let kernel = SincKernel::new(1.0);
        // 1 kHz, 10 kHz and 20 kHz at 48 kHz.
        for (frequency, limit_db) in [
            (1.0 / 48.0, -115.0),
            (10.0 / 48.0, -115.0),
            (20.0 / 48.0, -110.0),
        ] {
            let error = worst_error_db(&kernel, frequency);
            assert!(error < limit_db, "{frequency}: {error:.1} dB");
        }
    }

    #[test]
    fn whole_positions_return_the_samples_themselves() {
        let kernel = SincKernel::new(1.0);
        let source: Vec<f32> = (0..TAPS)
            .map(|n| ((n * 37) % 11) as f32 / 11.0 - 0.5)
            .collect();
        let mut out = [0f32];
        kernel.interpolate(&source, 1, 0.0, &mut out);
        assert!((out[0] - source[TAPS / 2 - 1]).abs() < 1e-6);
        kernel.interpolate(&source, 1, 1.0, &mut out);
        assert!((out[0] - source[TAPS / 2]).abs() < 1e-6);
    }

    #[test]
    fn a_lower_cutoff_trades_the_top_octave_edge_for_less_aliasing() {
        // Reading 48 kHz audio for a 44.1 kHz device. Anything above
        // 22.05 kHz would fold back, landing above 20 kHz at worst.
        let kernel = SincKernel::new(44.1 / 48.0);
        let source: Vec<f32> = (0..TAPS)
            .map(|n| (std::f64::consts::TAU * 23.9 / 48.0 * n as f64).sin() as f32)
            .collect();
        let mut loudest = 0f32;
        for step in 0..100 {
            let mut out = [0f32];
            kernel.interpolate(&source, 1, step as f64 / 100.0, &mut out);
            loudest = loudest.max(out[0].abs());
        }
        assert!(loudest < 0.01, "23.9 kHz leaked at {loudest}");
        // While the audible band passes untouched.
        assert!(worst_error_db(&kernel, 1.0 / 48.0) < -110.0);
        assert!(worst_error_db(&kernel, 19.0 / 48.0) < -110.0);
    }

    #[test]
    fn channels_stay_separate() {
        let kernel = SincKernel::new(1.0);
        let source: Vec<f32> = (0..TAPS).flat_map(|_| [0.25f32, -0.5]).collect();
        let mut out = [0f32; 2];
        kernel.interpolate(&source, 2, 0.37, &mut out);
        assert!((out[0] - 0.25).abs() < 1e-6 && (out[1] + 0.5).abs() < 1e-6);
    }
}
