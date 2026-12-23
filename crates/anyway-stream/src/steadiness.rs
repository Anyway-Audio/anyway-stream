// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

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
//! τ is [`TAU_NS`], 1 s, AES67-2023's default (Table A.1); 7.6.3.2
//! asks for a multiple of the Sync interval, and every Sync interval of
//! either profile (1 s or less, by powers of two) divides 1 s. Syncs do
//! not arrive exactly on that grid, so one residual is kept per interval of
//! at least τ, at its own arrival time, and each second difference is
//! taken for the spacings as they are (the rate term then still cancels).
//! A spacing a Sync interval longer than τ can only add variation: the
//! estimate errs on the large side, as 7.6.3.2 allows.
//!
//! τ = 1 s is this library's choice. AES67 and ST 2059-2 set none, and
//! 7.6.3.2 leaves τ to the profile so that values compare: a value another
//! vendor's clock states is not comparable with these.
//!
//! What is measured is the receive path: the residuals come from Syncs as
//! this machine stamps their arrival (in the kernel on Linux and macOS,
//! else in the receiving thread). To that estimate, the larger of the
//! second differences' and the mean square distance from the fit of every
//! Sync taken while locked (outliers beyond the lock bound counted, not
//! dropped), the stated variance adds what the receive path cannot see:
//! this clock's own departures, which 7.6.3.1 and 7.6.3.5 count, and which
//! are stamped in software after the send returns. The receive estimate is
//! doubled (the outbound path from stamp to wire is taken as no quieter
//! than the inbound path from wire to stamp, which is measured), and the
//! mean square of half of each recent send call (the most a stamp at the
//! call's middle can be off from the call alone) is added. The doubling
//! is a model: the outbound path has not been measured on the bench.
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
//! better clock (one ahead on priority1, clockClass or clockAccuracy: a
//! device at priority1 249, a GPS-locked grandmaster, or a computer told
//! to serve at a lower priority1, whose software stamps then count against
//! this clock, which errs on the large side) it is this clock's own
//! variation to within that clock's.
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

use crate::proto::ptp::quality;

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
pub const HYSTERESIS: i32 = quality::VARIANCE_HYSTERESIS;

/// The offsetScaledLogVariance that says the variance is not computed (or
/// too large to state): 0xFFFF ([`quality::VARIANCE_UNKNOWN`]).
pub const NOT_COMPUTED: u16 = quality::VARIANCE_UNKNOWN;

/// Arrivals kept for the scatter term of the receive path: at most this many,
/// over at most two minutes (16 Syncs a second fill it in two minutes).
pub const MAX_OFFSETS: usize = 2048;

/// Sends kept for the departure term: the last this many.
pub const MAX_DEPARTURES: usize = 256;

/// Time residuals of the clock followed: one per observation interval for
/// the second differences, and the distance from the fit of every Sync
/// taken while locked, those beyond the lock bound included.
#[derive(Debug, Clone, Default)]
pub(crate) struct Residuals {
    /// (arrival, local ns; residual, ns), oldest first.
    points: VecDeque<(i64, i64)>,
    /// (arrival, local ns; distance from the fit, ns), oldest first.
    offsets: VecDeque<(i64, i64)>,
    /// The estimate from them, made as each point is kept (once a second).
    variance: Option<f64>,
}

impl Residuals {
    /// Notes a Sync taken while locked that arrived at local time `rx_ns`
    /// with residual `y_ns` (master's time less local time), `off_ns` from
    /// the follower's fit. Every one counts towards the scatter term,
    /// outliers too; its residual is kept for the second differences if
    /// [`TAU_NS`] or more after the last one kept.
    pub(crate) fn add(&mut self, rx_ns: i64, y_ns: i64, off_ns: i64) {
        self.offsets.push_back((rx_ns, off_ns));
        while self.offsets.len() > MAX_OFFSETS
            || self
                .offsets
                .front()
                .is_some_and(|&(at, _)| rx_ns.saturating_sub(at) > MAX_RESIDUALS as i64 * TAU_NS)
        {
            self.offsets.pop_front();
        }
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
        self.offsets.clear();
        self.variance = None;
    }

    /// The receive-path variance at τ = [`TAU_NS`], in s², once
    /// [`MIN_RESIDUALS`] are held: the larger of 7.6.3.2's estimate from
    /// the second differences and the mean square distance from the fit of
    /// every Sync taken (for white noise of the stamps the two agree; the
    /// second keeps every outlier, where one residual a second would miss
    /// most of them).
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
        let differences = sum / (6.0 * count as f64);
        let scatter = self
            .offsets
            .iter()
            .map(|&(_, off)| (off as f64).powi(2))
            .sum::<f64>()
            / self.offsets.len().max(1) as f64;
        Some(differences.max(scatter) * 1e-18)
    }
}

/// How exactly this clock stamps what it sends: a send the kernel does not
/// stamp is taken at the middle of the call that made it, so it can be off
/// by up to half the call ([`crate::ordinary_clock::OrdinaryClock::sent_between`]). Kept for
/// the last [`MAX_DEPARTURES`] sends, Delay_Reqs while following, Syncs
/// while serving.
#[derive(Debug, Clone, Default)]
pub(crate) struct Departures {
    /// (half the call, ns)², newest last.
    squares: VecDeque<f64>,
}

impl Departures {
    /// Notes a send that took `took_ns`.
    pub(crate) fn sent(&mut self, took_ns: i64) {
        self.squares
            .push_back((took_ns.max(0) as f64 / 2.0).powi(2));
        while self.squares.len() > MAX_DEPARTURES {
            self.squares.pop_front();
        }
    }

    /// Whether any send remembered was stamped, by the kernel (length 0),
    /// not timed by its call.
    pub(crate) fn any_stamped(&self) -> bool {
        self.squares.contains(&0.0)
    }

    /// Whether as many sends as are remembered were all timed by their
    /// call alone.
    pub(crate) fn none_stamped(&self) -> bool {
        self.squares.len() >= MAX_DEPARTURES && !self.any_stamped()
    }

    /// The mean square of half a send, s²: a bound on the variance of the
    /// error of a departure stamp from the call alone. `None` before any.
    pub(crate) fn variance_s2(&self) -> Option<f64> {
        (!self.squares.is_empty())
            .then(|| self.squares.iter().sum::<f64>() / self.squares.len() as f64 * 1e-18)
    }
}

/// The variance this clock states from what it measured: twice the
/// receive path's ([`Residuals::variance_s2`]), as the path a departure
/// takes from the stamp to the wire is not seen and is taken to be no
/// quieter than the path an arrival takes from the wire to its stamp, plus
/// the departure stamps' own error from the length of the send call
/// ([`Departures::variance_s2`]).
pub(crate) fn stated_variance(receive_s2: f64, departure_s2: Option<f64>) -> f64 {
    2.0 * receive_s2 + departure_s2.unwrap_or(0.0)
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
    /// from the value reported, or the first. An estimate with nothing
    /// true to state (0 or less, not a number, too large:
    /// [`quality::scaled_log_variance`]) withdraws the value reported:
    /// the clock says not computed again, never the best figure.
    pub(crate) fn update(&mut self, variance_s2: f64) {
        let Some(actual) = quality::scaled_log_variance(variance_s2) else {
            self.scaled = None;
            return;
        };
        match self.scaled {
            Some(now) if (actual - now).abs() < HYSTERESIS => {}
            _ => self.scaled = Some(actual),
        }
    }

    /// The offsetScaledLogVariance to announce: [`NOT_COMPUTED`] until an
    /// estimate is reported.
    pub(crate) fn value(self) -> u16 {
        self.scaled.map_or(NOT_COMPUTED, quality::offset_scaled)
    }
}

/// The offsetScaledLogVariance for a variance of `variance_s2` (s²), with
/// no hysteresis: for display and tests. 0xFFFF ([`NOT_COMPUTED`]) for a
/// variance of 0 or less, not a number, or too large to be represented;
/// up to 0.1.0-beta.6 a variance of 0 or less gave 0x0000, the best
/// figure, and a too large one 0xFFFE. The encoding is
/// [`quality::offset_scaled_log_variance`], shared with every Anyway
/// clock.
pub fn offset_scaled_log_variance(variance_s2: f64) -> u16 {
    quality::offset_scaled_log_variance(variance_s2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_representation_is_the_standards() {
        // 7.6.3.3's worked example: 1.414 × 2^−73 s² is 0x3780.
        assert_eq!(offset_scaled_log_variance(1.414 * 2f64.powi(-73)), 0x3780);
        // The least it states is 2^−128 s², as 0x0000; the most 0xFFFE.
        assert_eq!(offset_scaled_log_variance(2f64.powi(-128)), 0x0000);
        assert_eq!(offset_scaled_log_variance(2f64.powi(-140)), 0x0000);
        assert_eq!(offset_scaled_log_variance(2f64.powf(127.99)), 0xfffe);
        // Nothing true to state: not computed, never the best figure.
        assert_eq!(offset_scaled_log_variance(2f64.powi(200)), NOT_COMPUTED);
        assert_eq!(offset_scaled_log_variance(0.0), NOT_COMPUTED);
        assert_eq!(offset_scaled_log_variance(-1.0), NOT_COMPUTED);
        assert_eq!(offset_scaled_log_variance(f64::NAN), NOT_COMPUTED);
        assert_eq!(offset_scaled_log_variance(f64::INFINITY), NOT_COMPUTED);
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

    /// IEEE 1588-2019 I.3.2 and ST 2059-2 6.5.4: the variance is over 1 s,
    /// whatever the Sync rate. A time error that swings by A either way with
    /// a period of T gives second differences of 4 A (so 16/6 A squared)
    /// where half of T is the averaging time, and of 0 where T is.
    #[test]
    fn the_variance_is_over_one_second() {
        let a = 1_000i64;
        for syncs_a_second in [1, 8, 128] {
            let step = 1_000_000_000 / syncs_a_second;
            for (period_s, squares) in [(2, 16.0 / 6.0), (1, 0.0)] {
                let mut residuals = Residuals::default();
                for k in 0..100 * syncs_a_second {
                    let at = k * step;
                    let half = at * 2 / (period_s * 1_000_000_000);
                    let y = if half % 2 == 0 { a } else { -a };
                    // As far from the fit as nothing: the other term is out.
                    residuals.add(at, y, 0);
                }
                let variance = residuals.variance_s2().unwrap() * 1e18;
                let want = squares * (a * a) as f64;
                assert!(
                    (variance - want).abs() <= 0.01 * (a * a) as f64,
                    "{syncs_a_second} a second, period {period_s} s: {variance}"
                );
            }
        }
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
        // A variance of 0 is no measurement: withdrawn, not the best.
        reported.update(0.0);
        assert_eq!(reported.value(), NOT_COMPUTED);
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
            residuals.add(rx, y, noise(k));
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
            residuals.add(k * TAU_NS, 0, 0);
        }
        assert_eq!(residuals.variance_s2(), None);
        residuals.add((MIN_RESIDUALS as i64) * TAU_NS, 0, 0);
        assert_eq!(residuals.variance_s2(), Some(0.0));
        residuals.clear();
        assert_eq!(residuals.variance_s2(), None);
    }

    #[test]
    fn outliers_off_the_one_a_second_grid_are_counted() {
        // Eight Syncs a second, steady but for one in every 64 that comes
        // 1 ms late: few of those land on a kept residual, all count.
        let quiet = residuals(125_000_000, 0, |_| 0).variance_s2().unwrap();
        let late = |k: i64| if k % 64 == 3 { 1_000_000 } else { 0 };
        let variance = residuals(125_000_000, 0, late).variance_s2().unwrap();
        // Mean square: (1 ms)² / 64 = 1.6e-8 s².
        assert!(variance >= 1.5e-8 && quiet < 1e-15, "{variance} {quiet}");
    }

    #[test]
    fn departures_count_half_of_each_send_call() {
        let mut departures = Departures::default();
        assert_eq!(departures.variance_s2(), None);
        departures.sent(4_000);
        departures.sent(8_000);
        // ((2 µs)² + (4 µs)²) / 2 = 10 µs² = 1e-11 s².
        assert!((departures.variance_s2().unwrap() - 1e-11).abs() < 1e-15);
        for _ in 0..MAX_DEPARTURES {
            departures.sent(2_000);
        }
        assert!((departures.variance_s2().unwrap() - 1e-12).abs() < 1e-16);
    }

    #[test]
    fn the_stated_variance_doubles_the_receive_path_and_adds_the_departures() {
        assert_eq!(stated_variance(1e-12, None), 2e-12);
        assert!((stated_variance(1e-12, Some(1e-11)) - 1.2e-11).abs() < 1e-20);
    }
}
