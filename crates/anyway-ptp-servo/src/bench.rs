// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A system clock against a PHC, modelled from the bench's own logs, so
//! servos and read rates can be compared offline on the same noise.
//!
//! The model ([`ClockModel`]) is the two things the recorded runs show
//! (aes-coordination `notes/phc-cmp*`, a Raspberry Pi 5's system clock
//! against its Ethernet PHC, `PTP_SYS_OFFSET_EXTENDED`, 5 samples, 1 Hz):
//!
//! * **read noise**, white phase noise on each reading: the unsteered
//!   clock's TDEV at 1 s is 18 ns in every `anyway phc sys` run (four of
//!   them), falling as white phase noise does to 10.5 ns at 4 s;
//! * **wander**, random-walk frequency noise: the TDEV rises as τ^1.5
//!   from 8 s on (58 to 77 ns at 16 s, 147 to 248 ns at 32 s); a random
//!   walk of 1.75 × 10⁻⁹ at 1 s gives 22 / 60 / 150 ns at 8 / 16 / 32 s.
//!
//! The errors in the recorded runs are Gaussian: p99 is 2.3 to 2.6 times
//! the RMS and the largest of 540 samples 2.8 times, and no reading's
//! bracket was wider than usual after the first two seconds (24 of 3600
//! judge readings off the 1037 / 1055 / 1056 ns modes, all at the start).
//! So the tail is the RMS: what limits it is how much read noise and
//! wander the servo lets through, not outliers or late readings.
//!
//! [`synthetic`] makes a [`FreeRun`] from the model at any read rate,
//! with the true offset as its reference, so [`replay::replay`] gives
//! the **true** error. That a reading's noise stays 18 ns and independent
//! at rates above 1 Hz is an assumption (**UNVERIFIED**): the bench
//! protocol (`docs/phc-perf-protocol.md`) measures it.
//!
//! [`replay::replay`]: crate::replay::replay

use crate::metrics::lock_time;
use crate::replay::FreeRun;
use crate::sim::Rng;

/// A clock read against a reference with white phase noise, wandering as
/// white and random-walk frequency noise.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClockModel {
    /// One standard deviation of a reading's noise, ns (white, independent
    /// between readings).
    pub read_noise_ns: f64,
    /// White frequency noise, Allan deviation at 1 s (a fraction).
    pub wfm_adev_1s: f64,
    /// Random-walk frequency noise, Allan deviation at 1 s (a fraction),
    /// in the convention of [`crate::KalmanConfig::rwfm_adev_1s`].
    pub rwfm_adev_1s: f64,
    /// The offset at the start, ns.
    pub start_offset_ns: f64,
    /// The free clock's frequency error at the start, ppb.
    pub start_freq_ppb: f64,
}

impl ClockModel {
    /// A Raspberry Pi 5's system clock against its Ethernet PHC, as
    /// measured (see the module documentation). The start (300 µs off,
    /// 22 ppm fast) is of the recorded runs' size.
    pub const PI5_SYSTEM_CLOCK: ClockModel = ClockModel {
        read_noise_ns: 18.0,
        wfm_adev_1s: 0.0,
        rwfm_adev_1s: 1.75e-9,
        start_offset_ns: 300_000.0,
        start_freq_ppb: 22_300.0,
    };
}

/// The model's clock read every `interval_s` for `seconds`: the readings
/// as [`FreeRun::offset_ns`], the true offsets as
/// [`FreeRun::reference_ns`] (so [`crate::replay::replay`]'s error is the
/// true error). The wander is integrated on a grid of at most 1/16 s,
/// whatever the interval, so that one seed gives the same clock at every
/// read rate that divides into it.
pub fn synthetic(model: &ClockModel, interval_s: f64, seconds: f64, seed: u64) -> FreeRun {
    let mut clock = Rng::new(seed);
    let mut reads = Rng::new(seed ^ 0x005E_ED0F_4EAD);
    let fine = 1.0 / 16.0;
    let sub = ((interval_s / fine).round() as usize).max(1);
    let h = interval_s / sub as f64;
    let q1 = (1e9 * model.wfm_adev_1s).powi(2);
    let q2 = 3.0 * (1e9 * model.rwfm_adev_1s).powi(2);
    let n = (seconds / interval_s) as usize;
    let mut out = FreeRun {
        interval_s,
        free_running: true,
        ..FreeRun::default()
    };
    let mut x = model.start_offset_ns;
    let mut y = model.start_freq_ppb;
    for k in 0..n {
        out.t_s.push(k as f64 * interval_s);
        out.reference_ns.push(x);
        let z = x + model.read_noise_ns * reads.gauss();
        out.offset_ns.push(z);
        out.recorded_ns.push(z);
        out.delay_ns.push(None);
        for _ in 0..sub {
            x += y * h + (q1 * h).sqrt() * clock.gauss();
            y += (q2 * h).sqrt() * clock.gauss();
        }
    }
    out.recorded_error_ns = out.reference_ns.clone();
    out
}

/// Figures of a true error series after `warmup_s`, for the comparison of
/// the bench protocol: median, p99, p99.9 and largest |error|, the RMS,
/// and the settling time (|error| under `settle_ns` from then on for at
/// least a minute, or to the end, from the series' start).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Tail {
    /// Median |error|, ns.
    pub median_ns: f64,
    /// 99th percentile of |error|, ns.
    pub p99_ns: f64,
    /// 99.9th percentile of |error|, ns.
    pub p999_ns: f64,
    /// Largest |error|, ns.
    pub max_ns: f64,
    /// RMS error, ns.
    pub rms_ns: f64,
    /// Settling time, s; `None` if it never settles.
    pub settle_s: Option<f64>,
}

/// The nearest-rank percentile `p` (0 to 1) of sorted values.
pub fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let i = ((sorted.len() as f64 * p).ceil() as usize).clamp(1, sorted.len());
    sorted[i - 1]
}

/// [`Tail`] of `error_ns`, sampled every `dt_s`.
pub fn tail(error_ns: &[f64], dt_s: f64, warmup_s: f64, settle_ns: f64) -> Tail {
    let skip = ((warmup_s / dt_s).ceil() as usize).min(error_ns.len());
    let after = &error_ns[skip..];
    let mut a: Vec<f64> = after.iter().map(|e| e.abs()).collect();
    a.sort_by(|x, y| x.total_cmp(y));
    let rms = if after.is_empty() {
        f64::NAN
    } else {
        (after.iter().map(|e| e * e).sum::<f64>() / after.len() as f64).sqrt()
    };
    Tail {
        median_ns: percentile(&a, 0.5),
        p99_ns: percentile(&a, 0.99),
        p999_ns: percentile(&a, 0.999),
        max_ns: a.last().copied().unwrap_or(f64::NAN),
        rms_ns: rms,
        settle_s: lock_time(error_ns, dt_s, settle_ns),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_model_has_the_measured_noise() {
        let m = ClockModel::PI5_SYSTEM_CLOCK;
        let f = synthetic(&m, 1.0, 4000.0, 7);
        assert_eq!(f.offset_ns.len(), 4000);
        let noise: Vec<f64> = f
            .offset_ns
            .iter()
            .zip(&f.reference_ns)
            .map(|(z, x)| z - x)
            .collect();
        let sd = (noise.iter().map(|v| v * v).sum::<f64>() / noise.len() as f64).sqrt();
        assert!((sd - 18.0).abs() < 1.0, "{sd}");
        // The start: 300 µs off, then 22.3 ppm fast.
        assert!((f.reference_ns[0] - 300_000.0).abs() < 1e-9);
        assert!((f.reference_ns[1] - f.reference_ns[0] - 22_300.0).abs() < 50.0);
    }

    #[test]
    fn one_seed_is_one_clock_at_any_rate() {
        let m = ClockModel::PI5_SYSTEM_CLOCK;
        let slow = synthetic(&m, 1.0, 64.0, 3);
        let fast = synthetic(&m, 0.25, 64.0, 3);
        for k in 0..64 {
            assert!((slow.reference_ns[k] - fast.reference_ns[4 * k]).abs() < 1e-6);
        }
    }

    #[test]
    fn percentiles_are_nearest_rank() {
        let v: Vec<f64> = (1..=1000).map(f64::from).collect();
        assert_eq!(percentile(&v, 0.5), 500.0);
        assert_eq!(percentile(&v, 0.99), 990.0);
        assert_eq!(percentile(&v, 0.999), 999.0);
        let t = tail(&[1000.0, -3.0, 4.0, -5.0], 1.0, 1.0, 10.0);
        assert_eq!((t.median_ns, t.max_ns), (4.0, 5.0));
        assert_eq!(t.settle_s, Some(1.0));
    }
}
