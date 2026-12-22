// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A servo that picks its own bandwidth: a bank of two-state Kalman
//! filters, each assuming a different wander of the clock, and steering
//! from whichever has lately predicted the readings best.
//!
//! Why: a single filter must be told how much the clock wanders. Told
//! too little, it trusts its frequency too long and the offset drifts
//! away when the clock warms up; told too much, it follows the reading
//! noise as PI does. Replayed on the bench's six recorded runs of a
//! Raspberry Pi 5's system clock (aes-coordination `notes/phc-cmp*`), the
//! Kalman servo with the crystal model has a p99 of 130 and 160 ns in the
//! two runs taken while the board warmed, where PI has 92 and 59; this
//! servo has 83 and 56 there, and a p99 at or under PI's in all six runs
//! against the 16 s stand-in for the truth (five of six against an 8 s
//! one: the first warm-up run, 60 against 51 ns, is the exception). On
//! the modelled clock it is within 4 % of a Kalman filter told the true
//! model, at every read rate. See `RESULTS.md`, "The system clock".
//!
//! How (no allocation, `no_std`):
//!
//! * The servo keeps the phase it put in itself (its frequency changes
//!   and steps), so the filters see the clock as if unsteered, and all of
//!   them see the same readings whatever is chosen.
//! * Filter `i` models random-walk frequency noise of
//!   `rwfm_min_adev_1s × 2^i` at 1 s (`q = 3 (1e9 σ)²` ppb²/s, as
//!   [`crate::KalmanServo`]), from 10⁻¹¹ to 2 × 10⁻⁸ by default: an OCXO
//!   to a Pi running hot.
//! * Each filter's one-step prediction error is averaged (exponentially,
//!   over `select_time_s`, 32 s); the filter with the
//!   smallest is followed. This is the textbook choice between models by
//!   their prediction error; the clock's wander may change, and the
//!   choice follows it within tens of seconds.
//! * The reading noise is estimated from the unsteered phase's second
//!   differences, which wander does not reach at these intervals, so the
//!   filters' gains do not depend on a stated noise.
//! * A reading whose prediction error is beyond `gate_sigma` standard
//!   deviations of the chosen filter is not used, unless
//!   `gate_max_run` come in a row (then the clock really moved).
//! * Steering: the frequency is set to cancel the chosen filter's rate
//!   and remove its offset over `steer_intervals` intervals (1: all of it
//!   by the next reading, as the estimate is already filtered).
//! * Steps follow the [`StepPolicy`], on the chosen filter's offset.

use crate::math::{abs, sqrt};
use crate::{Decision, Estimate, Sample, Servo, ServoKind, ServoState, StampSource, StepPolicy};

/// The number of filters in the bank.
pub const FILTERS: usize = 12;

/// The adaptive servo's settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AdaptiveConfig {
    /// Steps and the frequency limit (the same as the other servos').
    pub steps: StepPolicy,
    /// The first filter's random-walk frequency noise, Allan deviation at
    /// 1 s; each next filter's is twice the one before.
    pub rwfm_min_adev_1s: f64,
    /// The time over which each filter's prediction error is averaged, s
    /// (an exponential average with this time constant).
    pub select_time_s: f64,
    /// The time over which an offset is steered out, in intervals.
    pub steer_intervals: f64,
    /// Readings beyond this many standard deviations are not used ...
    pub gate_sigma: f64,
    /// ... unless this many come in a row.
    pub gate_max_run: u32,
    /// The reading noise to start from, one standard deviation, ns;
    /// `None` for the stamp source's (20 ns hardware and PPS, 5 µs
    /// software). It is then estimated.
    pub measurement_std_ns: Option<f64>,
}

impl Default for AdaptiveConfig {
    fn default() -> Self {
        AdaptiveConfig {
            steps: StepPolicy::default(),
            rwfm_min_adev_1s: 1e-11,
            select_time_s: 32.0,
            steer_intervals: 1.0,
            gate_sigma: 6.0,
            gate_max_run: 3,
            measurement_std_ns: None,
        }
    }
}

/// The smallest reading variance it will believe, ns² (0.5 ns).
const R_FLOOR: f64 = 0.25;
/// Readings before the gate is used: until then the filters' variances
/// still come from the start, not from the clock, and a reading the
/// gate threw out would be one the frequency estimate needed (simulated
/// at 4 per second: a start that took 2.5 s to stay within 100 ns, with
/// three good readings passed over).
const GATE_AFTER: u64 = 20;
/// The frequency's variance before the first estimate, ppb² (100 ppm).
const P11_START: f64 = 1e10;

#[derive(Clone, Copy, Debug, Default)]
struct Filter {
    /// Unsteered phase (ns) and its rate (ppb) relative to the frequency
    /// set when the servo started.
    theta: f64,
    omega: f64,
    p: [[f64; 2]; 2],
    /// The averaged squared prediction error, ns².
    err: f64,
    /// Its random-walk FM, ppb²/s.
    q: f64,
}

impl Filter {
    fn predict(&mut self, dt: f64) {
        self.theta += self.omega * dt;
        let p = self.p;
        let q = self.q;
        let p00 = p[0][0] + 2.0 * dt * p[0][1] + dt * dt * p[1][1] + q * dt * dt * dt / 3.0;
        let p01 = p[0][1] + dt * p[1][1] + q * dt * dt / 2.0;
        let p11 = p[1][1] + q * dt;
        self.p = [[p00, p01], [p01, p11]];
    }

    fn update(&mut self, nu: f64, r: f64) {
        let p = self.p;
        let s = p[0][0] + r;
        let k0 = p[0][0] / s;
        let k1 = p[0][1] / s;
        self.theta += k0 * nu;
        self.omega += k1 * nu;
        // Joseph form, kept symmetric and positive.
        let a = 1.0 - k0;
        let p00 = a * a * p[0][0] + k0 * k0 * r;
        let p01 = a * (p[0][1] - k1 * p[0][0]) + k0 * k1 * r;
        let p11 = p[1][1] - 2.0 * k1 * p[0][1] + k1 * k1 * p[0][0] + k1 * k1 * r;
        self.p = [[p00.max(0.0), p01], [p01, p11.max(1e-12)]];
    }

    /// The variance of the phase `t` seconds on with no reading.
    fn variance_after(&self, t: f64) -> f64 {
        let p = self.p;
        p[0][0] + 2.0 * t * p[0][1] + t * t * p[1][1] + self.q * t * t * t / 3.0
    }
}

/// The adaptive servo. See the module documentation.
#[derive(Clone, Debug)]
pub struct AdaptiveServo {
    cfg: AdaptiveConfig,
    source: StampSource,
    interval_s: f64,
    /// The frequency set now, and the one set when it started, ppb.
    freq: f64,
    freq0: f64,
    /// The phase the servo put in since it started, ns.
    control: f64,
    filters: [Filter; FILTERS],
    chosen: usize,
    r: f64,
    count: u64,
    last_local: i64,
    stepped_ns: f64,
    /// The last two unsteered phases and the interval between them.
    u1: f64,
    u2: f64,
    dt1: f64,
    gated_run: u32,
    gated: u64,
    rejected: u64,
}

fn sq(x: f64) -> f64 {
    x * x
}

impl AdaptiveServo {
    /// A servo for stamps from `source`, with the frequency now set on the
    /// clock (`current_freq_ppb`).
    pub fn new(cfg: AdaptiveConfig, source: StampSource, current_freq_ppb: f64) -> Self {
        let mut s = AdaptiveServo {
            cfg,
            source,
            interval_s: 1.0,
            freq: current_freq_ppb,
            freq0: current_freq_ppb,
            control: 0.0,
            filters: [Filter::default(); FILTERS],
            chosen: FILTERS - 1,
            r: Self::default_r(&cfg, source),
            count: 0,
            last_local: 0,
            stepped_ns: 0.0,
            u1: 0.0,
            u2: 0.0,
            dt1: 0.0,
            gated_run: 0,
            gated: 0,
            rejected: 0,
        };
        let mut sigma = cfg.rwfm_min_adev_1s;
        for f in s.filters.iter_mut() {
            f.q = 3.0 * sq(1e9 * sigma);
            sigma *= 2.0;
        }
        s
    }

    fn default_r(cfg: &AdaptiveConfig, source: StampSource) -> f64 {
        let sd = cfg.measurement_std_ns.unwrap_or(match source {
            StampSource::Hardware | StampSource::Pps => 20.0,
            StampSource::Software | StampSource::Unknown => 5_000.0,
        });
        (sd * sd).max(R_FLOOR)
    }

    /// The reading noise it believes now, one standard deviation, ns.
    pub fn measurement_std_ns(&self) -> f64 {
        sqrt(self.r)
    }

    /// The filter followed now: its random-walk FM, Allan deviation at 1 s.
    pub fn chosen_rwfm_adev_1s(&self) -> f64 {
        sqrt(self.filters[self.chosen].q / 3.0) * 1e-9
    }

    /// Readings not used because they fell outside the gate.
    pub fn gated(&self) -> u64 {
        self.gated
    }

    /// Samples refused because their offset was not a finite number.
    pub fn rejected(&self) -> u64 {
        self.rejected
    }

    fn start(&mut self, s: &Sample) {
        self.freq0 = self.freq;
        self.control = 0.0;
        let u = s.offset_ns;
        for f in self.filters.iter_mut() {
            f.theta = u;
            f.omega = 0.0;
            f.p = [[self.r, 0.0], [0.0, P11_START]];
            f.err = 0.0;
        }
        self.chosen = FILTERS - 1;
        self.count = 1;
        self.last_local = s.local_ns;
        self.stepped_ns = 0.0;
        self.u2 = u;
        self.dt1 = 0.0;
        self.gated_run = 0;
    }

    fn hold(&self, state: ServoState) -> Decision {
        Decision {
            state,
            freq_ppb: self.freq,
            step_ns: 0.0,
        }
    }

    /// The reading noise from the unsteered phase's second difference:
    /// for white phase noise of variance R, readings `dt1` then `dt2`
    /// apart, `u2 - u1 - (u1 - u0) dt2/dt1` has variance
    /// `R (1 + (1 + ρ)² + ρ²)`, ρ = dt2/dt1.
    fn learn_r(&mut self, u: f64, dt2: f64) {
        if self.count < 3 || self.dt1 <= 0.0 {
            return;
        }
        let rho = dt2 / self.dt1;
        let d2 = u - self.u2 - (self.u2 - self.u1) * rho;
        let k = 1.0 + sq(1.0 + rho) + sq(rho);
        let obs = (d2 * d2 / k).min(25.0 * self.r);
        let alpha = 1.0 / ((self.count - 2) as f64).clamp(1.0, 128.0);
        self.r = ((1.0 - alpha) * self.r + alpha * obs).max(R_FLOOR);
    }
}

impl Servo for AdaptiveServo {
    fn sample(&mut self, s: &Sample) -> Decision {
        if !s.is_finite() {
            self.rejected += 1;
            return self.hold(ServoState::Unlocked);
        }
        if s.source != self.source && self.count == 0 {
            self.source = s.source;
            self.r = Self::default_r(&self.cfg, s.source);
        }
        if self.count == 0 {
            self.start(s);
            return self.hold(ServoState::Unlocked);
        }
        let dt_ns = (s.local_ns.saturating_sub(self.last_local)) as f64 - self.stepped_ns;
        if dt_ns.is_nan() || dt_ns <= 0.0 {
            // A sample from the past, or a clock stepped by someone else.
            self.start(s);
            return self.hold(ServoState::Unlocked);
        }
        let dt = dt_ns * 1e-9;
        self.last_local = s.local_ns;
        self.stepped_ns = 0.0;
        // The phase this servo put in over the interval.
        self.control += (self.freq - self.freq0) * dt;
        let u = s.offset_ns - self.control;
        self.count += 1;
        self.learn_r(u, dt);
        self.u1 = self.u2;
        self.u2 = u;
        self.dt1 = dt;

        // The gate, on the filter followed now.
        let g = self.cfg.gate_sigma;
        let chosen = self.filters[self.chosen];
        let mut c = chosen;
        c.predict(dt);
        let s_chosen = c.p[0][0] + self.r;
        let far = sq(u - c.theta) > g * g * s_chosen;
        let use_it = if self.count > GATE_AFTER && far && self.gated_run < self.cfg.gate_max_run {
            self.gated_run += 1;
            self.gated += 1;
            false
        } else {
            self.gated_run = 0;
            true
        };

        let alpha = (dt / self.cfg.select_time_s.max(dt)).min(1.0);
        let r = self.r;
        let first = self.count == 2;
        for f in self.filters.iter_mut() {
            f.predict(dt);
            if use_it {
                let nu = u - f.theta;
                let e = nu * nu;
                f.err = if first {
                    e
                } else {
                    (1.0 - alpha) * f.err + alpha * e
                };
                f.update(nu, r);
            }
        }
        if self.count > 3 {
            let mut best = 0;
            for (i, f) in self.filters.iter().enumerate() {
                if f.err < self.filters[best].err {
                    best = i;
                }
            }
            self.chosen = best;
        }
        let f = self.filters[self.chosen];
        let mut offset = f.theta + self.control;

        let steps = self.cfg.steps;
        let mut state = ServoState::Locked;
        let mut step_ns = 0.0;
        let big_first = first
            && steps.first_step_threshold_ns > 0.0
            && abs(offset) > steps.first_step_threshold_ns;
        let big_later =
            !first && steps.step_threshold_ns > 0.0 && abs(offset) > steps.step_threshold_ns;
        if big_first || big_later {
            state = ServoState::Jump;
            step_ns = -offset;
            self.control += step_ns;
            self.stepped_ns = step_ns;
            offset = 0.0;
        }
        let tau = (self.cfg.steer_intervals * self.interval_s).max(1e-6);
        let m = steps.max_freq_ppb;
        self.freq = (self.freq0 - f.omega - offset / tau).clamp(-m, m);
        Decision {
            state,
            freq_ppb: self.freq,
            step_ns,
        }
    }

    fn set_interval(&mut self, interval_s: f64) {
        if interval_s > 0.0 {
            self.interval_s = interval_s;
        }
    }

    fn reset(&mut self) {
        self.count = 0;
        self.r = Self::default_r(&self.cfg, self.source);
    }

    fn freq_ppb(&self) -> f64 {
        self.freq
    }

    fn holdover_freq_ppb(&self) -> f64 {
        if self.count < 2 {
            return self.freq;
        }
        let m = self.cfg.steps.max_freq_ppb;
        (self.freq0 - self.filters[self.chosen].omega).clamp(-m, m)
    }

    fn enter_holdover(&mut self) -> f64 {
        self.freq = self.holdover_freq_ppb();
        self.freq
    }

    fn estimate(&self) -> Option<Estimate> {
        if self.count == 0 {
            return None;
        }
        let f = &self.filters[self.chosen];
        Some(Estimate {
            offset_ns: f.theta + self.control,
            freq_error_ppb: f.omega + (self.freq - self.freq0),
            offset_std_ns: Some(sqrt(f.p[0][0])),
            freq_std_ppb: Some(sqrt(f.p[1][1])),
        })
    }

    fn uncertainty(&self, elapsed_s: f64) -> Option<f64> {
        if self.count < 2 {
            return None;
        }
        Some(sqrt(
            self.filters[self.chosen].variance_after(elapsed_s.max(0.0)),
        ))
    }

    fn kind(&self) -> ServoKind {
        ServoKind::Adaptive
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use crate::sim::Rng;

    fn servo() -> AdaptiveServo {
        let mut s = AdaptiveServo::new(AdaptiveConfig::default(), StampSource::Hardware, 0.0);
        s.set_interval(1.0);
        s
    }

    /// Runs a clock `fast_ppb` fast, `start_ns` ahead, with white reading
    /// noise and random-walk FM, for `n` one-second readings; returns the
    /// true offsets after each reading's decision.
    fn run(
        s: &mut AdaptiveServo,
        n: usize,
        fast_ppb: f64,
        start_ns: f64,
        noise: f64,
        rw: f64,
    ) -> Vec<f64> {
        let mut rng = Rng::new(9);
        let (mut theta, mut y, mut freq) = (start_ns, fast_ppb, 0.0);
        let mut out = Vec::new();
        for i in 0..n {
            let d = s.sample(&Sample {
                local_ns: i as i64 * 1_000_000_000,
                offset_ns: theta + noise * rng.gauss(),
                delay_ns: None,
                source: StampSource::Hardware,
            });
            if d.state == ServoState::Jump {
                theta += d.step_ns;
            }
            freq = d.freq_ppb;
            theta += y + freq;
            y += rw * rng.gauss();
            out.push(theta);
        }
        let _ = freq;
        out
    }

    #[test]
    fn steps_then_learns_the_frequency() {
        let mut s = servo();
        let th = run(&mut s, 60, 25_000.0, 400_000.0, 0.0, 0.0);
        assert!(th[1].abs() < 1.0, "stepped and slewed at once: {}", th[1]);
        assert!(th[59].abs() < 1.0, "{}", th[59]);
        assert!((s.freq_ppb() + 25_000.0).abs() < 0.1, "{}", s.freq_ppb());
        assert!(s.uncertainty(1000.0).unwrap() > s.uncertainty(10.0).unwrap());
    }

    #[test]
    fn learns_the_reading_noise_and_a_quiet_clock() {
        let mut s = servo();
        run(&mut s, 2000, 1_000.0, 0.0, 18.0, 0.0);
        let sd = s.measurement_std_ns();
        assert!((sd - 18.0).abs() < 3.0, "{sd}");
        // A clock that does not wander: one of the two quietest models.
        assert!(
            s.chosen_rwfm_adev_1s() < 2.5e-11,
            "{}",
            s.chosen_rwfm_adev_1s()
        );
    }

    #[test]
    fn follows_a_clock_that_wanders() {
        let mut s = servo();
        // 1.75 × 10⁻⁹ at 1 s: a random walk of √3 × 1.75 ppb per second.
        run(&mut s, 2000, 1_000.0, 0.0, 18.0, 3.0_f64.sqrt() * 1.75);
        let a = s.chosen_rwfm_adev_1s();
        assert!((2e-10..2e-8).contains(&a), "{a}");
    }

    #[test]
    fn a_rogue_reading_is_passed_over_but_a_real_move_is_followed() {
        let mut s = servo();
        let mut rng = Rng::new(4);
        let mut theta = 0.0;
        let mut out = |s: &mut AdaptiveServo, i: i64, extra: f64, theta: &mut f64| {
            let d = s.sample(&Sample {
                local_ns: i * 1_000_000_000,
                offset_ns: *theta + extra + 10.0 * rng.gauss(),
                delay_ns: None,
                source: StampSource::Hardware,
            });
            *theta += d.freq_ppb;
        };
        for i in 0..200 {
            out(&mut s, i, 0.0, &mut theta);
        }
        out(&mut s, 200, 5_000.0, &mut theta);
        assert_eq!(s.gated(), 1);
        assert!(theta.abs() < 60.0, "{theta}");
        // A real 2 µs move of the reference: followed after the gate's run.
        for i in 201..260 {
            out(&mut s, i, 2_000.0, &mut theta);
        }
        assert!((theta + 2_000.0).abs() < 60.0, "{theta}");
    }

    #[test]
    fn holdover_keeps_the_learnt_rate() {
        let mut s = servo();
        run(&mut s, 300, 12_345.0, 0.0, 5.0, 0.0);
        let h = s.enter_holdover();
        assert!((h + 12_345.0).abs() < 0.5, "{h}");
        assert_eq!(s.freq_ppb(), h);
        assert_eq!(s.kind(), ServoKind::Adaptive);
    }

    #[test]
    fn a_nan_is_refused() {
        let mut s = servo();
        let d = s.sample(&Sample {
            local_ns: 0,
            offset_ns: f64::NAN,
            delay_ns: None,
            source: StampSource::Hardware,
        });
        assert_eq!(d.state, ServoState::Unlocked);
        assert_eq!(s.rejected(), 1);
        assert!(s.estimate().is_none());
    }
}
