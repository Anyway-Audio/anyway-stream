//! How steady this machine's own clock is, measured while it follows a
//! better clock, and announced as offsetScaledLogVariance.
//!
//! IEEE 1588-2019 7.6.3.5 asks a clock to state how much its own time
//! varies when not synchronized, measured against a suitable reference.
//! A follower has one: the master's Syncs. Each one gives a time residual,
//! the master's time less this machine's raw clock at arrival (the same
//! `y` the follower fits). Its second differences over an observation
//! interval τ cancel the constant offset (path delay included) and the
//! constant rate difference, and leave what the local oscillator, the
//! master and the timestamps add between them: 7.6.3.2's PTP variance,
//! `σ²(τ) = (1/(6(N−2))) Σ (x[k+2] − 2x[k+1] + x[k])²`, here with one
//! sampling interval per observation interval (n = 1).
//!
//! τ is [`TAU_NS`], 1 s: AES67 and SMPTE ST 2059-2 define none, 7.6.3.2
//! asks for a multiple of the Sync interval, and every Sync interval of
//! either profile (1 s or less, by powers of two) divides 1 s. Syncs do
//! not arrive exactly on that grid, so one residual is kept per interval of
//! at least τ, at its own arrival time, and each second difference is
//! taken for the spacings as they are (the rate term then still cancels).
//! A spacing a Sync interval longer than τ can only add variation: the
//! estimate errs on the large side, as 7.6.3.2 allows.
//!
//! The estimate is reported per 7.6.3.3: log2 of the variance in s²,
//! scaled by 2^8 and rounded up (a conservative estimate, which 7.6.3.2
//! allows), held within [`HYSTERESIS`] of the value last reported, and
//! offset by 0x8000 into a UInteger16 no larger than 0xFFFE. Until a value
//! is reported the clock states 0xFFFF, not computed.
//!
//! The residuals include the master's own noise, so what is measured is an
//! upper bound on this clock's variation, and says as much about the
//! master. Measured against a peer (a clock that ranks equal to this one
//! on everything before the variance), it is no evidence that either is
//! the steadier, and is not reported ([`OrdinaryClock`] decides). Against a
//! better clock (a device at priority1 249, a GPS-locked grandmaster) it is
//! this clock's own variation to within that clock's.
//!
//! How long the value stays meaningful: it is kept for the rest of the run
//! (while following a peer, and while serving), and describes the
//! variation over a second of this machine as it was when measured: the
//! same oscillator, load, temperature and power state, and the same kind
//! of timestamps. It says nothing of wander over minutes or hours, which
//! a free-running computer clock has far more of (its rate follows its
//! temperature). It is measured afresh whenever a better clock is
//! followed for half a minute again. A Route engine that shows it should
//! show with it the grandmaster it was measured against
//! ([`crate::ordinary_clock::Steadiness::measured_against`]).
//!
//! The clockAccuracy stays 0xFE (unknown): this library stamps departures
//! in software and arrivals at best in the kernel (`SO_TIMESTAMPNS`), not
//! on the network card, so no bound on the time error can be justified
//! (IEEE 1588-2019 7.6.2.6 states accuracy as a bound). Should hardware
//! timestamping come, an accuracy would be justified by measurement, not
//! by the kind of stamp alone.
//!
//! [`OrdinaryClock`]: crate::ordinary_clock::OrdinaryClock

use std::collections::VecDeque;

/// The observation interval τ: 1 s.
pub const TAU_NS: i64 = 1_000_000_000;

/// Residuals kept: two minutes of them at one per [`TAU_NS`]. The
/// estimate is over the last two minutes, so it follows a change of load
/// or temperature within that.
pub const MAX_RESIDUALS: usize = 121;

/// Residuals needed before an estimate is made: 31, so 29 second
/// differences, about half a minute after the follower locks.
pub const MIN_RESIDUALS: usize = 31;

/// PTP_SCALED_LOG_VARIANCE_HYSTERESIS (IEEE 1588-2019 7.6.3.3): 2^7, half
/// a step of log2 of the variance.
pub const HYSTERESIS: i32 = 1 << 7;

/// The offsetScaledLogVariance that says the variance is not computed (or
/// too large to state): 0xFFFF.
pub const NOT_COMPUTED: u16 = 0xffff;

/// Time residuals of the clock followed, one per observation interval.
#[derive(Debug, Clone, Default)]
pub(crate) struct Residuals {
    /// (arrival, local ns; residual, ns), oldest first.
    points: VecDeque<(i64, i64)>,
    /// The estimate from them, made as each is kept (once a second).
    variance: Option<f64>,
}

impl Residuals {
    /// Notes the residual `y_ns` (master's time less local time) of a Sync
    /// that arrived at local time `rx_ns`; kept if [`TAU_NS`] or more after
    /// the last one kept.
    pub(crate) fn add(&mut self, rx_ns: i64, y_ns: i64) {
        if let Some(&(last, _)) = self.points.back() {
            if rx_ns.saturating_sub(last) < TAU_NS {
                return;
            }
        }
        self.points.push_back((rx_ns, y_ns));
        while self.points.len() > MAX_RESIDUALS {
            self.points.pop_front();
        }
        self.variance = self.estimate();
    }

    /// Forgets them all: a new master, or the master's time moved.
    pub(crate) fn clear(&mut self) {
        self.points.clear();
        self.variance = None;
    }

    /// The PTP variance at τ = [`TAU_NS`], in s², once
    /// [`MIN_RESIDUALS`] are held.
    pub(crate) fn variance_s2(&self) -> Option<f64> {
        self.variance
    }

    fn estimate(&self) -> Option<f64> {
        if self.points.len() < MIN_RESIDUALS {
            return None;
        }
        let mut sum = 0.0;
        let mut count = 0usize;
        let (a, b) = self.points.as_slices();
        let points = a.iter().chain(b);
        for ((&(t0, x0), &(t1, x1)), &(t2, x2)) in points
            .clone()
            .zip(points.clone().skip(1))
            .zip(points.skip(2))
        {
            let (d1, d2) = ((t1 - t0) as f64, (t2 - t1) as f64);
            // x2 less its value by the line through x0 and x1 at t2: the
            // second difference, for spacings as they came (equal ones
            // give x2 − 2x1 + x0).
            let second = (x2 - x1) as f64 - (x1 - x0) as f64 * d2 / d1;
            sum += second * second;
            count += 1;
        }
        Some(sum / (6.0 * count as f64) * 1e-18)
    }
}

/// The offsetScaledLogVariance a clock reports, with the state 7.6.3.3's
/// hysteresis needs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Reported {
    /// log2 of the variance in s², scaled by 2^8, as last reported.
    scaled: Option<i32>,
}

impl Reported {
    /// Takes a new estimate (s²): reported if it is 2^7 or more (scaled)
    /// from the value reported, or the first.
    pub(crate) fn update(&mut self, variance_s2: f64) {
        let actual = scaled_log(variance_s2);
        match self.scaled {
            Some(now) if (actual - now).abs() < HYSTERESIS => {}
            _ => self.scaled = Some(actual),
        }
    }

    /// The offsetScaledLogVariance to announce: [`NOT_COMPUTED`] until an
    /// estimate is reported.
    pub(crate) fn value(self) -> u16 {
        self.scaled.map_or(NOT_COMPUTED, offset_scaled)
    }
}

/// log2 of `variance_s2` scaled by 2^8, rounded up, held to what an
/// Integer16 holds (a variance of 0 or less as the least).
fn scaled_log(variance_s2: f64) -> i32 {
    if variance_s2.is_nan() || variance_s2 <= 0.0 {
        return i32::from(i16::MIN);
    }
    let scaled = (variance_s2.log2() * 256.0).ceil();
    scaled.clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i32
}

/// The scaled value offset by 0x8000 into a UInteger16, at most 0xFFFE
/// (0xFFFF says not computed).
fn offset_scaled(scaled: i32) -> u16 {
    let offset = scaled.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) + 0x8000;
    (offset as u16).min(0xfffe)
}

/// The offsetScaledLogVariance for a variance of `variance_s2` (s²), with
/// no hysteresis: for display and tests.
pub fn offset_scaled_log_variance(variance_s2: f64) -> u16 {
    offset_scaled(scaled_log(variance_s2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_representation_is_the_standards() {
        // 7.6.3.3's worked example: 1.414 × 2^−73 s² is 0x3780.
        assert_eq!(
            offset_scaled_log_variance(std::f64::consts::SQRT_2 * 2f64.powi(-73)),
            0x3780
        );
        // The least it states is 2^−128 s², as 0x0000; the most 0xFFFE.
        assert_eq!(offset_scaled_log_variance(2f64.powi(-128)), 0x0000);
        assert_eq!(offset_scaled_log_variance(2f64.powi(-140)), 0x0000);
        assert_eq!(offset_scaled_log_variance(2f64.powi(200)), 0xfffe);
        assert_eq!(offset_scaled_log_variance(0.0), 0x0000);
        // Rounded up: a little more than 2^−60 states more than 2^−60.
        assert_eq!(
            offset_scaled_log_variance(2f64.powi(-60)),
            0x8000 - 60 * 256
        );
        assert_eq!(
            offset_scaled_log_variance(2f64.powi(-60) * 1.001),
            0x8000 - 60 * 256 + 1
        );
    }

    #[test]
    fn nothing_is_stated_until_measured_and_small_changes_are_held() {
        let mut reported = Reported::default();
        assert_eq!(reported.value(), NOT_COMPUTED);
        let v = 2f64.powi(-60);
        reported.update(v);
        let first = reported.value();
        assert_eq!(first, 0x8000 - 60 * 256);
        // Less than half a log2 step either way: held.
        reported.update(v * 1.4);
        reported.update(v / 1.4);
        assert_eq!(reported.value(), first);
        // Half a step or more: reported.
        reported.update(v * 1.5);
        assert!(reported.value() > first);
        reported.update(v / 1.5);
        assert!(reported.value() < first);
    }

    /// Residuals of a clock off by `offset` ns and running `rate` fast,
    /// with Syncs every `interval` ns arriving up to `late` ns late, and
    /// `noise(k)` ns added to the k-th.
    fn residuals(interval: i64, late: i64, noise: impl Fn(i64) -> i64) -> Residuals {
        let mut residuals = Residuals::default();
        let (offset, rate) = (150_000i64, 80e-6);
        for k in 0..2_000 {
            let rx = k * interval + (k * 7919 % 13) * late / 13;
            let y = offset + (rx as f64 * rate) as i64 + noise(k);
            residuals.add(rx, y);
        }
        residuals
    }

    #[test]
    fn offset_and_rate_cancel_however_the_syncs_land() {
        for interval in [125_000_000, 250_000_000, 1_000_000_000] {
            let variance = residuals(interval, 30_000_000, |_| 0)
                .variance_s2()
                .unwrap();
            // Rounding to whole nanoseconds is all that is left.
            assert!(variance < 1e-18, "{interval}: {variance}");
        }
    }

    #[test]
    fn white_noise_of_known_size_is_measured_as_such() {
        // ±10 µs uniform each residual, independent: variance 10^2/3 µs²;
        // a second difference holds 6 of it, the estimator divides by 6,
        // so the estimate is near 33 µs² = 3.3e-11 s².
        let mut seed = 12345u64;
        let noise: Vec<i64> = (0..2_000)
            .map(|_| {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                ((seed >> 33) % 20_001) as i64 - 10_000
            })
            .collect();
        let variance = residuals(125_000_000, 0, |k| noise[k as usize])
            .variance_s2()
            .unwrap();
        assert!((1.5e-11..7e-11).contains(&variance), "{variance}");
    }

    #[test]
    fn an_estimate_needs_half_a_minute_and_forgets_on_clear() {
        let mut residuals = Residuals::default();
        for k in 0..(MIN_RESIDUALS as i64 - 1) {
            residuals.add(k * TAU_NS, 0);
        }
        assert_eq!(residuals.variance_s2(), None);
        residuals.add((MIN_RESIDUALS as i64) * TAU_NS, 0);
        assert_eq!(residuals.variance_s2(), Some(0.0));
        residuals.clear();
        assert_eq!(residuals.variance_s2(), None);
    }
}
