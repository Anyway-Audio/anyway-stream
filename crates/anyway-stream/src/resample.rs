// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Fractional-position reading of audio, for matching two clocks.
//!
//! A sound card and the network never agree exactly on what 48 kHz is, so
//! audio crossing between them is read at positions that fall between
//! samples. [`SincKernel`] reconstructs the signal at such a position with a
//! Kaiser-windowed sinc, the textbook band-limited interpolator.

use std::sync::{Arc, Mutex, PoisonError, Weak};

/// The resampler's reach: the source frames [`SincKernel::interpolate`]
/// is given for each output frame, read from frame `TAPS / 2 - 1` of
/// them. The kernel for a 44.1 kHz output uses all of them; the others use
/// the middle [`SHORT_TAPS`] and leave the rest out (see
/// [`SincKernel::for_rates`]).
///
/// 96 after 0.1.0-beta.2 (64 up to it): the kernel reads `TAPS / 2`
/// of its own frames ahead of its read position. What a playout reads
/// ahead of a stream's, which a caller must cover, is
/// [`crate::playout::Playout::reach_ahead`]: the same 48 frames (1.09 ms
/// at 44.1 kHz, 1.00 ms at 48 kHz) unless the source is halved first.
pub const TAPS: usize = 96;
/// Non-zero taps of every kernel but the 44.1 kHz output's: centred in
/// the [`TAPS`]-frame reach, 16 frames in from either end.
pub const SHORT_TAPS: usize = 64;
/// The output rate whose kernel has [`TAPS`] real taps. At 44.1 kHz,
/// 20 kHz is 0.907 of Nyquist; 64 taps leave an image of a 20 kHz tone
/// read at a drifting position at about -57 dBFS, 96 at about -121.
const LONG_KERNEL_RATE: u32 = 44_100;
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
/// [`SincKernel::for_rates`] (or [`SincKernel::new`]).
pub struct SincKernel {
    /// Non-zero taps: [`TAPS`] or [`SHORT_TAPS`].
    taps: usize,
    /// Where in the [`TAPS`]-frame reach the non-zero taps begin.
    offset: usize,
    /// `PHASES + 1` rows of `taps` weights: one table for all kernels of
    /// the same taps and cutoff ([`shared_table`]).
    table: Arc<Vec<f32>>,
    /// Makes its sums by the loop of before (`tests::sums_as_before`).
    #[cfg(test)]
    pub(crate) as_before: bool,
}

/// A table in use, with its taps and its cutoff's bits.
type InUse = (usize, u64, Weak<Vec<f32>>);

static TABLES: Mutex<Vec<InUse>> = Mutex::new(Vec::new());

/// The table of `taps` and `cutoff`: the one in use, or else a new one. It
/// is 256 KiB at the short kernel, and every stream played at the same
/// rates reads the same one. Freed with the last kernel that holds it.
fn shared_table(taps: usize, cutoff: f64) -> Arc<Vec<f32>> {
    let mut tables = TABLES.lock().unwrap_or_else(PoisonError::into_inner);
    tables.retain(|(.., table)| table.strong_count() > 0);
    let key = (taps, cutoff.to_bits());
    let held = tables.iter().find(|(taps, bits, _)| (*taps, *bits) == key);
    if let Some(table) = held.and_then(|(.., table)| table.upgrade()) {
        return table;
    }
    let table = Arc::new(weights(taps, cutoff));
    tables.push((key.0, key.1, Arc::downgrade(&table)));
    table
}

/// The weights of a kernel, `PHASES + 1` rows of `taps`.
fn weights(taps: usize, cutoff: f64) -> Vec<f32> {
    let half = (taps / 2) as f64;
    let i0_beta = bessel_i0(BETA);
    let mut table = Vec::with_capacity((PHASES + 1) * taps);
    let mut row = vec![0f64; taps];
    for phase in 0..=PHASES {
        let fraction = phase as f64 / PHASES as f64;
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
    table
}

impl SincKernel {
    /// A kernel of [`SHORT_TAPS`] non-zero taps, centred in the [`TAPS`]
    /// reach. `cutoff` is the passband edge as a fraction of the source's
    /// Nyquist frequency: 1.0 when the output rate is at least the source
    /// rate, and output rate / source rate when it is lower, to keep out
    /// aliasing.
    pub fn new(cutoff: f64) -> Self {
        Self::with_taps(SHORT_TAPS, cutoff)
    }

    /// The kernel for reading audio at `source_rate` out at `output_rate`:
    /// the cutoff as for [`SincKernel::new`], and [`TAPS`] non-zero taps
    /// when the output is at 44.1 kHz, [`SHORT_TAPS`] otherwise. The
    /// longer kernel keeps 44.1 kHz flat to 20 kHz with the image of a
    /// tone there below -120 dBFS, at 1.5 times the arithmetic.
    pub fn for_rates(source_rate: u32, output_rate: u32) -> Self {
        Self::for_source(source_rate as f64, output_rate)
    }

    /// [`SincKernel::for_rates`] for a source rate that need not be whole
    /// (a rate halved by [`Halfband`]s).
    pub(crate) fn for_source(source_rate: f64, output_rate: u32) -> Self {
        let cutoff = (output_rate as f64 / source_rate).min(1.0);
        let taps = if output_rate == LONG_KERNEL_RATE {
            TAPS
        } else {
            SHORT_TAPS
        };
        Self::with_taps(taps, cutoff)
    }

    /// The non-zero taps: [`TAPS`] or [`SHORT_TAPS`].
    pub fn taps(&self) -> usize {
        self.taps
    }

    fn with_taps(taps: usize, cutoff: f64) -> Self {
        let cutoff = cutoff.clamp(0.05, 1.0);
        SincKernel {
            taps,
            offset: (TAPS - taps) / 2,
            table: shared_table(taps, cutoff),
            #[cfg(test)]
            as_before: false,
        }
    }

    /// Reconstructs one frame.
    ///
    /// `source` holds [`TAPS`] interleaved frames (more are not read; fewer
    /// panic, whatever the kernel's [`SincKernel::taps`]); the frame
    /// produced lies `fraction` (0.0..=1.0) of the way from source frame
    /// `TAPS / 2 - 1` to the next one.
    #[inline]
    pub fn interpolate(&self, source: &[f32], channels: usize, fraction: f64, out: &mut [f32]) {
        assert!(
            source.len() >= TAPS * channels,
            "interpolate needs TAPS ({TAPS}) frames"
        );
        let taps = self.taps;
        let scaled = fraction.clamp(0.0, 1.0) * PHASES as f64;
        let phase = (scaled as usize).min(PHASES - 1);
        let blend = (scaled - phase as f64) as f32;
        let low = &self.table[phase * taps..(phase + 1) * taps];
        let high = &self.table[(phase + 1) * taps..(phase + 2) * taps];
        let source = &source[self.offset * channels..];
        let out = &mut out[..channels];
        #[cfg(test)]
        if self.as_before {
            return tests::sums_as_before(low, high, blend, source, out);
        }
        match taps {
            SHORT_TAPS => sums::<SHORT_TAPS>(low, high, blend, source, out),
            _ => sums::<TAPS>(low, high, blend, source, out),
        }
    }
}

/// Each channel's sum of its source samples times the row `blend` of the
/// way from `low` to `high`: one frame, of `out.len()` channels.
#[inline(always)]
fn sums<const T: usize>(low: &[f32], high: &[f32], blend: f32, source: &[f32], out: &mut [f32]) {
    match out.len() {
        1 => sums_of::<T, 1>(low, high, blend, source, out),
        2 => sums_of::<T, 2>(low, high, blend, source, out),
        3 => sums_of::<T, 3>(low, high, blend, source, out),
        4 => sums_of::<T, 4>(low, high, blend, source, out),
        5 => sums_of::<T, 5>(low, high, blend, source, out),
        6 => sums_of::<T, 6>(low, high, blend, source, out),
        7 => sums_of::<T, 7>(low, high, blend, source, out),
        8 => sums_of::<T, 8>(low, high, blend, source, out),
        channels => {
            let weights = blended::<T>(low, high, blend);
            out.fill(0.0);
            for (weight, frame) in weights.iter().zip(source.chunks_exact(channels)) {
                for (sum, sample) in out.iter_mut().zip(frame) {
                    *sum += weight * sample;
                }
            }
        }
    }
}

/// [`sums`] of `C` channels. With the taps and the channels known when it
/// is compiled, several sums are made at a time: a quarter to a half of
/// the time, by processor. Each channel's own sum is made in the same order as ever, tap
/// by tap, so the bits are the same.
#[inline(always)]
fn sums_of<const T: usize, const C: usize>(
    low: &[f32],
    high: &[f32],
    blend: f32,
    source: &[f32],
    out: &mut [f32],
) {
    let weights = blended::<T>(low, high, blend);
    let mut sums = [0f32; C];
    for (weight, frame) in weights.iter().zip(&source.as_chunks::<C>().0[..T]) {
        for (sum, sample) in sums.iter_mut().zip(frame) {
            *sum += weight * sample;
        }
    }
    out.copy_from_slice(&sums);
}

/// The row of weights `blend` of the way from `low` to `high`.
#[inline(always)]
fn blended<const T: usize>(low: &[f32], high: &[f32], blend: f32) -> [f32; T] {
    let (low, high) = (&low[..T], &high[..T]);
    std::array::from_fn(|tap| low[tap] + blend * (high[tap] - low[tap]))
}

/// A halfband low-pass that halves a rate: a Kaiser-windowed sinc whose
/// even taps (but the centre) are zero. For an input at R of 88.2 kHz or
/// more it passes 0 to 20 kHz within 0.001 dB and stops, by at least
/// 115 dB, everything from R/2 less 20 kHz to R/2: what would otherwise
/// fold below 20 kHz when every other frame is dropped. Below about
/// 89 kHz (a 44.1 or 48 kHz source for a card under 44.1 kHz) its
/// transition is 5% of R wide, centred on R/4: a 48 kHz input passes to
/// 10.8 kHz and stops from 13.2 kHz. [`crate::playout::Playout`] puts one
/// or more ahead of its [`SincKernel`] when the source is at least twice
/// the output's rate, or 44.1/48 of that, so that the kernel works near
/// 1:1.
pub(crate) struct Halfband {
    /// Frames each output frame reaches either side of its centre: the
    /// filter is `2 * half + 1` frames long, and `half` is odd.
    half: usize,
    /// The centre tap.
    centre: f32,
    /// The taps at 1, 3, 5, ... `half` frames from the centre (the same
    /// either side).
    odd: Vec<f32>,
}

impl Halfband {
    /// The design for halving `rate` (the input's rate, in Hz). The rates
    /// a stream or a capture card runs at from 88.2 kHz up have designs
    /// found by search (the shortest on a grid of Kaiser shapes that
    /// measured within the passband and stopband above); any other rate
    /// gets Kaiser's formula for 120 dB, which is never shorter.
    pub(crate) fn for_rate(rate: f64) -> Self {
        let (half, beta) = match rate as u32 {
            _ if rate.fract() != 0.0 => Self::kaiser(rate),
            88_200 => (81, 11.75),
            96_000 => (45, 12.0),
            176_400 => (13, 12.0),
            192_000 => (13, 12.75),
            352_800 | 384_000 => (9, 11.0),
            705_600 | 768_000 => (9, 13.5),
            _ => Self::kaiser(rate),
        };
        Self::design(half, beta)
    }

    /// Kaiser's estimate for a 120 dB stopband from R/2 less 20 kHz (R the
    /// input's rate), passing to 20 kHz; with a transition never narrower
    /// than 5% of R, which below about 89 kHz moves the passband's edge
    /// under 20 kHz.
    fn kaiser(rate: f64) -> (usize, f64) {
        let attenuation = 120.0;
        let beta = 0.1102 * (attenuation - 8.7);
        let transition = std::f64::consts::TAU * (rate / 2.0 - 40_000.0).max(rate * 0.05) / rate;
        let length = ((attenuation - 7.95) / (2.285 * transition)).ceil() as usize + 1;
        let half = length.div_ceil(2) | 1;
        (half, beta)
    }

    fn design(half: usize, beta: f64) -> Self {
        let i0_beta = bessel_i0(beta);
        let tap = |n: usize| {
            let x = n as f64;
            let ideal = if n == 0 {
                0.5
            } else {
                (std::f64::consts::FRAC_PI_2 * x).sin() / (std::f64::consts::PI * x)
            };
            let u = x / (half as f64 + 1.0);
            ideal * bessel_i0(beta * (1.0 - u * u).sqrt()) / i0_beta
        };
        // Unity gain at DC.
        let sum = tap(0) + 2.0 * (1..=half).step_by(2).map(tap).sum::<f64>();
        Halfband {
            half,
            centre: (tap(0) / sum) as f32,
            odd: (1..=half)
                .step_by(2)
                .map(|n| (tap(n) / sum) as f32)
                .collect(),
        }
    }

    /// Input frames each output frame reaches either side of its centre:
    /// the filter's delay, in input frames.
    pub(crate) fn half(&self) -> usize {
        self.half
    }

    /// Output frames from `input_frames` input frames.
    pub(crate) fn output_frames(&self, input_frames: usize) -> usize {
        (input_frames - (2 * self.half + 1)) / 2 + 1
    }

    /// Halves the rate of `input` (interleaved, `channels`): output frame
    /// `j` is centred on input frame `2 * j + half`. `output` holds
    /// [`Halfband::output_frames`] frames.
    #[cfg(test)]
    pub(crate) fn decimate(&self, input: &[f32], channels: usize, output: &mut [f32]) {
        self.decimate_from(input, channels, output, 0);
    }

    /// [`Halfband::decimate`] for output frames `from` on, leaving those
    /// before it as they are.
    pub(crate) fn decimate_from(
        &self,
        input: &[f32],
        channels: usize,
        output: &mut [f32],
        from: usize,
    ) {
        let output = &mut output[from * channels..];
        for (index, frame) in output.chunks_exact_mut(channels).enumerate() {
            let j = from + index;
            let centre = (2 * j + self.half) * channels;
            let middle = &input[centre..centre + channels];
            for (sample, x) in frame.iter_mut().zip(middle) {
                *sample = self.centre * x;
            }
            for (i, tap) in self.odd.iter().enumerate() {
                let distance = (2 * i + 1) * channels;
                let before = &input[centre - distance..centre - distance + channels];
                let after = &input[centre + distance..centre + distance + channels];
                for ((sample, a), b) in frame.iter_mut().zip(before).zip(after) {
                    *sample += tap * (a + b);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The loop as it was before [`sums`], frozen: what every kernel must
    /// still compute to the bit.
    pub(super) fn sums_as_before(
        low: &[f32],
        high: &[f32],
        blend: f32,
        source: &[f32],
        out: &mut [f32],
    ) {
        let channels = out.len();
        out.fill(0.0);
        for tap in 0..low.len() {
            let weight = low[tap] + blend * (high[tap] - low[tap]);
            let frame = &source[tap * channels..(tap + 1) * channels];
            for (sum, sample) in out.iter_mut().zip(frame) {
                *sum += weight * sample;
            }
        }
    }

    #[test]
    fn the_sums_are_those_of_the_loop_before_to_the_bit() {
        let mut random = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random >> 11
        };
        for (from, to) in [(48_000, 48_000), (96_000, 48_000), (48_000, 44_100)] {
            let kernel = SincKernel::for_rates(from, to);
            let mut before = SincKernel::for_rates(from, to);
            before.as_before = true;
            for channels in 1..=9 {
                for _ in 0..200 {
                    // Loud and faint samples together, and whole zeros.
                    let source: Vec<f32> = (0..TAPS * channels)
                        .map(|_| {
                            let sign = if next() % 2 == 0 { 1.0 } else { -1.0 };
                            let size = 2f32.powi(-((next() % 32) as i32));
                            let whole = (next() % (1 << 24)) as f32 / (1 << 24) as f32;
                            if next() % 8 == 0 {
                                0.0
                            } else {
                                sign * size * whole
                            }
                        })
                        .collect();
                    let fraction = match next() % 16 {
                        0 => 0.0,
                        1 => 1.0,
                        _ => next() as f64 / (1u64 << 53) as f64,
                    };
                    let (mut now, mut then) = (vec![0f32; channels], vec![9f32; channels]);
                    kernel.interpolate(&source, channels, fraction, &mut now);
                    before.interpolate(&source, channels, fraction, &mut then);
                    let bits = |v: &[f32]| v.iter().map(|s| s.to_bits()).collect::<Vec<_>>();
                    assert_eq!(
                        bits(&now),
                        bits(&then),
                        "{from} to {to}, {channels} channels, {fraction}"
                    );
                }
            }
        }
    }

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

    /// The kernel as it was with `TAPS` = 64 (before the 44.1 kHz fix),
    /// frozen: the 48 and 96 kHz kernels must still compute exactly this.
    struct Kernel64 {
        table: Vec<f32>,
    }

    impl Kernel64 {
        fn new(cutoff: f64) -> Self {
            const TAPS: usize = 64;
            let cutoff = cutoff.clamp(0.05, 1.0);
            let half = (TAPS / 2) as f64;
            let i0_beta = bessel_i0(BETA);
            let mut table = Vec::with_capacity((PHASES + 1) * TAPS);
            for phase in 0..=PHASES {
                let fraction = phase as f64 / PHASES as f64;
                let mut row = [0f64; TAPS];
                for (tap, weight) in row.iter_mut().enumerate() {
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
                let sum: f64 = row.iter().sum();
                table.extend(row.iter().map(|w| (w / sum) as f32));
            }
            Kernel64 { table }
        }

        fn interpolate(&self, source: &[f32], channels: usize, fraction: f64, out: &mut [f32]) {
            const TAPS: usize = 64;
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

    /// A deterministic, full-band test signal.
    fn noise(n: usize) -> f32 {
        let mut x = (n as u32).wrapping_mul(2_654_435_761) ^ 0x9e37_79b9;
        x ^= x >> 15;
        x = x.wrapping_mul(0x85eb_ca6b);
        x ^= x >> 13;
        (x as f64 / u32::MAX as f64 * 2.0 - 1.0) as f32
    }

    /// Kernels of one kind read one table; it goes with the last of them,
    /// and a kernel of another kind has its own.
    #[test]
    fn kernels_of_one_kind_share_a_table_that_goes_with_the_last() {
        // A cutoff no other test uses.
        let cutoff = 0.123_456_789;
        let (a, b) = (SincKernel::new(cutoff), SincKernel::new(cutoff));
        assert!(Arc::ptr_eq(&a.table, &b.table));
        assert!(!Arc::ptr_eq(&a.table, &SincKernel::new(0.2).table));
        assert_eq!(*a.table, weights(SHORT_TAPS, cutoff));
        let held = Arc::downgrade(&a.table);
        drop((a, b));
        assert!(held.upgrade().is_none());
        assert_eq!(*SincKernel::new(cutoff).table, weights(SHORT_TAPS, cutoff));
    }

    #[test]
    fn the_reach_is_96_frames_read_from_frame_47() {
        assert_eq!(TAPS, 96);
        // Each kernel, with a slice of exactly TAPS frames, returns frame
        // TAPS/2 - 1 at fraction 0 and the next at fraction 1.
        for (from, to) in [(44_100, 44_100), (48_000, 48_000), (96_000, 96_000)] {
            let kernel = SincKernel::for_rates(from, to);
            let source: Vec<f32> = (0..TAPS).map(noise).collect();
            let mut out = [0f32];
            kernel.interpolate(&source, 1, 0.0, &mut out);
            assert!((out[0] - source[47]).abs() < 1e-6, "{to}: {}", out[0]);
            kernel.interpolate(&source, 1, 1.0, &mut out);
            assert!((out[0] - source[48]).abs() < 1e-6, "{to}: {}", out[0]);
        }
    }

    #[test]
    fn the_44_1_khz_kernel_has_96_real_taps_and_the_others_64_centred() {
        assert_eq!(SincKernel::for_rates(44_100, 44_100).taps(), 96);
        assert_eq!(SincKernel::for_rates(48_000, 44_100).taps(), 96);
        assert_eq!(SincKernel::for_rates(96_000, 44_100).taps(), 96);
        for (from, to) in [
            (48_000, 48_000),
            (96_000, 96_000),
            (44_100, 48_000),
            (96_000, 48_000),
            (48_000, 96_000),
            (44_100, 96_000),
        ] {
            assert_eq!(SincKernel::for_rates(from, to).taps(), 64, "{from} to {to}");
        }
        assert_eq!(SincKernel::new(1.0).taps(), 64);
        // Only the outer 16 frames either side are set: the 64-tap kernel
        // does not see them, the 96-tap one does.
        let outer: Vec<f32> = (0..TAPS)
            .map(|n| if !(16..80).contains(&n) { 1.0 } else { 0.0 })
            .collect();
        let mut out = [0f32];
        SincKernel::for_rates(48_000, 48_000).interpolate(&outer, 1, 0.37, &mut out);
        assert_eq!(out[0], 0.0);
        SincKernel::for_rates(44_100, 44_100).interpolate(&outer, 1, 0.37, &mut out);
        assert!(out[0] != 0.0);
    }

    #[test]
    #[should_panic]
    fn a_slice_shorter_than_the_reach_is_refused() {
        // Even by a kernel whose non-zero taps would fit in it.
        let kernel = SincKernel::for_rates(48_000, 48_000);
        let source = vec![0f32; TAPS - 1];
        kernel.interpolate(&source, 1, 0.5, &mut [0f32]);
    }

    #[test]
    fn the_48_and_96_khz_kernels_compute_exactly_what_they_did() {
        // Every cutoff `for_rates` makes for a 48 or 96 kHz output, and the
        // plain constructor, against the frozen 64-tap kernel, bit for bit.
        // A playout no longer reads a source it halves first (see
        // `Halfband`) with these kernels at a low cutoff; the kernels
        // themselves are unchanged.
        let cases: [(u32, u32); 7] = [
            (48_000, 48_000),
            (96_000, 96_000),
            (44_100, 48_000),
            (96_000, 48_000),
            (192_000, 48_000),
            (48_000, 96_000),
            (192_000, 96_000),
        ];
        for channels in [1usize, 2, 3] {
            let source: Vec<f32> = (0..TAPS * channels).map(noise).collect();
            for (from, to) in cases {
                let cutoff = (to as f64 / from as f64).min(1.0);
                let old = Kernel64::new(cutoff);
                for kernel in [SincKernel::for_rates(from, to), SincKernel::new(cutoff)] {
                    for step in 0..=2048 {
                        let fraction = step as f64 / 2048.0 + 1e-4 * (step % 7) as f64;
                        let mut new_out = [0f32; 3];
                        let mut old_out = [0f32; 3];
                        kernel.interpolate(&source, channels, fraction, &mut new_out);
                        old.interpolate(&source[16 * channels..], channels, fraction, &mut old_out);
                        for (a, b) in new_out.iter().zip(&old_out) {
                            assert_eq!(a.to_bits(), b.to_bits(), "{from} to {to}, {fraction}");
                        }
                    }
                }
            }
        }
    }

    /// Reads a sine of `frequency` Hz at `rate`, 1 dB below full scale, at
    /// a ratio of 1 + `eps` (a clock `eps` off), for `frames` output frames,
    /// and fits a sine to what comes out. Returns the gain in dB and what
    /// is left after the fit (images, aliasing, noise) in dBFS, as peak.
    /// This is the `srcnear44` measurement (wan-links-study 2(b).5).
    fn near_unity(
        kernel: &SincKernel,
        rate: f64,
        eps: f64,
        frequency: f64,
        frames: usize,
    ) -> (f64, f64) {
        use std::f64::consts::TAU;
        let amplitude = 10f64.powf(-1.0 / 20.0);
        let step = 1.0 + eps;
        let start = TAPS as f64 + 0.3141;
        let inputs = (frames as f64 * step) as usize + 3 * TAPS + 8;
        let source: Vec<f32> = (0..inputs)
            .map(|n| (amplitude * (TAU * frequency * n as f64 / rate).sin()) as f32)
            .collect();
        let out: Vec<f64> = (0..frames)
            .map(|n| {
                let position = start + n as f64 * step;
                let whole = position.floor();
                let first = whole as usize - (TAPS / 2 - 1);
                let mut frame = [0f32];
                kernel.interpolate(
                    &source[first..first + TAPS],
                    1,
                    position - whole,
                    &mut frame,
                );
                frame[0] as f64
            })
            .collect();
        // Least-squares fit of a sine and cosine at the output frequency.
        let w = TAU * frequency * step / rate;
        let (mut ss, mut cc, mut sc, mut xs, mut xc) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for (n, &v) in out.iter().enumerate() {
            let (s, c) = (w * n as f64).sin_cos();
            ss += s * s;
            cc += c * c;
            sc += s * c;
            xs += v * s;
            xc += v * c;
        }
        let det = ss * cc - sc * sc;
        let a = (xs * cc - xc * sc) / det;
        let b = (xc * ss - xs * sc) / det;
        let mut residual = 0.0;
        for (n, &v) in out.iter().enumerate() {
            let (s, c) = (w * n as f64).sin_cos();
            let e = v - a * s - b * c;
            residual += e * e;
        }
        let residual = (residual / out.len() as f64).sqrt() * 2f64.sqrt();
        let db = |x: f64| 20.0 * x.max(1e-15).log10();
        (db((a * a + b * b).sqrt() / amplitude), db(residual))
    }

    /// The worst gain error (dB) and worst residual (dBFS) over tones from
    /// 997 Hz to 20 kHz at `rate`, both clock offsets.
    fn sweep(kernel: &SincKernel, rate: f64) -> (f64, f64) {
        let tones = [
            997.0, 10_000.0, 15_000.0, 18_000.0, 19_000.0, 19_250.0, 19_500.0, 19_750.0, 20_000.0,
        ];
        let mut worst_gain = 0f64;
        let mut worst_residual = f64::MIN;
        // +100 ppm sweeps the fraction once every 10,000 frames and
        // -1,000 ppm once every 1,000: 20,000 frames cover both whole.
        for eps in [100e-6, -1000e-6] {
            for frequency in tones {
                let (gain, residual) = near_unity(kernel, rate, eps, frequency, 20_000);
                if worst_gain.abs() < gain.abs() {
                    worst_gain = gain;
                }
                worst_residual = worst_residual.max(residual);
                if crate::env_alias::var_os("ANYWAY_STREAM_PRINT_RESPONSE").is_some() {
                    println!(
                        "{rate} Hz, {} taps, {:+} ppm, {frequency} Hz: gain {gain:+.4} dB, residual {residual:.1} dBFS",
                        kernel.taps(),
                        eps * 1e6
                    );
                }
            }
        }
        (worst_gain, worst_residual)
    }

    #[test]
    fn at_44_1_khz_flat_to_20_khz_and_no_image_near_it() {
        let (gain, residual) = sweep(&SincKernel::for_rates(44_100, 44_100), 44_100.0);
        // Measured: 0.0000 dB and -121.3 dBFS.
        assert!(gain.abs() <= 0.01, "gain off by {gain:.4} dB");
        assert!(residual <= -110.0, "image at {residual:.1} dBFS");
        // What the 64-tap kernel did there (-57 dBFS at 20 kHz), for the
        // record that this test can tell them apart.
        let (_, before) = sweep(&SincKernel::new(1.0), 44_100.0);
        assert!(
            before > -70.0,
            "the 64-tap kernel measured {before:.1} dBFS"
        );
    }

    #[test]
    fn at_48_and_96_khz_still_flat_to_20_khz_with_no_image_near_it() {
        for rate in [48_000u32, 96_000] {
            let (gain, residual) = sweep(&SincKernel::for_rates(rate, rate), rate as f64);
            assert!(gain.abs() <= 0.01, "{rate}: gain off by {gain:.4} dB");
            assert!(residual <= -110.0, "{rate}: image at {residual:.1} dBFS");
        }
    }

    /// A halfband's gain at `frequency` (Hz) for input at `rate`, in dB.
    fn halfband_db(band: &Halfband, rate: f64, frequency: f64) -> f64 {
        let w = std::f64::consts::TAU * frequency / rate;
        let mut sum = band.centre as f64;
        for (i, tap) in band.odd.iter().enumerate() {
            sum += 2.0 * *tap as f64 * (w * (2 * i + 1) as f64).cos();
        }
        20.0 * sum.abs().max(1e-15).log10()
    }

    #[test]
    fn every_halfband_passes_to_20_khz_and_stops_what_would_fold_below_it() {
        // The rates designed by search, and others that take Kaiser's
        // formula (a capture card at an unusual rate).
        for rate in [
            88_200.0, 96_000.0, 176_400.0, 192_000.0, 352_800.0, 384_000.0, 705_600.0, 768_000.0,
            100_000.0, 250_000.0, 500_000.0, 96_000.5,
        ] {
            let band = Halfband::for_rate(rate);
            assert_eq!(band.half() % 2, 1, "{rate}: the end taps are zero");
            let mut f = 0.0;
            while f <= 20_000.0 {
                let gain = halfband_db(&band, rate, f);
                assert!(gain.abs() <= 0.001, "{rate} Hz: {gain:+.5} dB at {f} Hz");
                f += 50.0;
            }
            let mut f = rate / 2.0 - 20_000.0;
            while f <= rate / 2.0 {
                let gain = halfband_db(&band, rate, f);
                assert!(gain <= -115.0, "{rate} Hz: {gain:.1} dB at {f} Hz");
                f += 50.0;
            }
        }
    }

    #[test]
    fn a_halfband_under_89_khz_has_a_transition_5_percent_wide_at_its_middle() {
        // A 44.1 or 48 kHz source for a card under 44.1 kHz: Kaiser's
        // formula with the transition at 5% of the rate.
        for rate in [44_100.0, 48_000.0, 64_000.0] {
            let band = Halfband::for_rate(rate);
            assert_eq!(band.half() % 2, 1, "{rate}: the end taps are zero");
            let (pass, stop) = (rate * 0.225, rate * 0.275);
            let mut f = 0.0;
            while f <= pass {
                let gain = halfband_db(&band, rate, f);
                assert!(gain.abs() <= 0.001, "{rate} Hz: {gain:+.5} dB at {f} Hz");
                f += 25.0;
            }
            let mut f = stop;
            while f <= rate / 2.0 {
                let gain = halfband_db(&band, rate, f);
                assert!(gain <= -115.0, "{rate} Hz: {gain:.1} dB at {f} Hz");
                f += 25.0;
            }
        }
    }

    #[test]
    fn a_halfband_keeps_dc_and_drops_every_other_frame() {
        let band = Halfband::for_rate(96_000.0);
        let input = vec![0.5f32; 2 * (2 * band.half() + 1 + 2 * 9)];
        let frames = band.output_frames(input.len() / 2);
        assert_eq!(frames, 10);
        let mut output = vec![0f32; frames * 2];
        band.decimate(&input, 2, &mut output);
        assert!(output.iter().all(|&s| (s - 0.5).abs() < 1e-6), "{output:?}");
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
