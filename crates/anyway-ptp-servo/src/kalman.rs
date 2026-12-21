// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The default servo: a Kalman filter on the clock's offset and frequency,
//! steering the frequency so the offset decays over a set time.
//!
//! Design references: the Rust PTP study (section 5.3), the textbook
//! two-state clock model (white and random-walk frequency noise, whose
//! process noise follows from the oscillator's Allan deviation), and the
//! published design of Statime's Kalman filter (`statime/src/filters/
//! kalman.rs`, Apache-2.0 OR MIT, and Tweede golf's note on estimating
//! measurement noise for clock-steering Kalman filters). The ideas taken
//! from Statime are a Kalman filter in place of PI, a measurement noise
//! estimated from the data, and steering from the filtered state; the
//! code here is written new and copies none of theirs.
//!
//! The model (seconds `t`, nanoseconds, ppb):
//!
//! * state `x = [theta, omega]`: local minus leader (ns), and how much
//!   faster the local clock runs (ppb, with the adjustment set now);
//! * `theta' = theta + omega * dt`; `omega' = omega` plus noise;
//! * process noise for white FM `q1` (ns²/s) and random-walk FM `q2`
//!   (ppb²/s): `Q = [[q1 dt + q2 dt³/3, q2 dt²/2], [q2 dt²/2, q2 dt]]`,
//!   with `q1 = (1e9 σ_wfm(1 s))²` and `q2 = 3 (1e9 σ_rwfm(1 s))²`;
//! * measurement `z = theta + v`, `v` of variance `R`.
//!
//! What it adds to a plain filter:
//!
//! * `R` is estimated from the innovations (`E[ν²] = P_θθ + R`), so no
//!   tuning per NIC or network is needed;
//! * an innovation beyond `gate_sigma` standard deviations is not used
//!   (packet delay variation, a rogue sample);
//! * a two-sided CUSUM of the clipped, normalised innovations tells a real
//!   change (a leader step, a path change, a frequency moving faster than
//!   modelled: a temperature step) from noise: eight far-off samples in a
//!   row, or a steady one-sigma bias for about 56. Then the offset's and
//!   the frequency's variances are widened by what was seen, the process
//!   noise is raised fourfold (relaxing back over about 512 samples), and
//!   the filter follows, or steps if the step policy says so;
//! * the variance it holds is the uncertainty to announce, and in holdover
//!   it grows as the model says ([`Servo::uncertainty`]), with the
//!   frequency's variance taken as the larger of the filter's and the
//!   frequency estimate's own scatter (packet delay variation through the
//!   delay median is not white noise, and the filter alone would be too
//!   sure of the frequency).

use crate::math::{abs, sqrt};
use crate::{Decision, Estimate, Sample, Servo, ServoKind, ServoState, StampSource, StepPolicy};

/// The Kalman servo's settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct KalmanConfig {
    /// Steps and the frequency limit (the same as the PI servo's).
    pub steps: StepPolicy,
    /// The local oscillator's white frequency noise, as its Allan deviation
    /// at 1 s (a fraction). A starting value; the process noise adapts.
    pub wfm_adev_1s: f64,
    /// The local oscillator's random-walk frequency noise, as its Allan
    /// deviation at 1 s (a fraction). A starting value; it adapts.
    pub rwfm_adev_1s: f64,
    /// Scale the process noise from the innovations (on by default).
    pub adapt_process_noise: bool,
    /// The measurement noise to start from, one standard deviation in ns;
    /// `None` for the stamp source's default (20 ns hardware and PPS, 5 µs
    /// software). It adapts.
    pub measurement_std_ns: Option<f64>,
    /// Innovations beyond this many standard deviations are not used.
    pub gate_sigma: f64,
    /// The level at which the CUSUM of normalised innovations (each
    /// clipped to `gate_sigma`, less a slack of 0.5) calls a real change:
    /// 28 is eight far-off samples in a row, or a steady bias of one
    /// standard deviation for about 56.
    pub change_threshold: f64,
    /// The time over which an offset is steered out, in sync intervals.
    pub steer_intervals: f64,
    /// The uncertainty of the frequency before the first estimate, ppb.
    pub initial_freq_std_ppb: f64,
}

impl Default for KalmanConfig {
    fn default() -> Self {
        KalmanConfig {
            steps: StepPolicy::default(),
            wfm_adev_1s: 3e-10,
            rwfm_adev_1s: 3e-11,
            adapt_process_noise: true,
            measurement_std_ns: None,
            gate_sigma: 4.0,
            change_threshold: 28.0,
            steer_intervals: 4.0,
            initial_freq_std_ppb: 100_000.0,
        }
    }
}

/// The smallest measurement variance it will believe, ns² (0.5 ns).
const R_FLOOR: f64 = 0.25;
/// The most the process noise is raised to, as a multiple of the
/// configured.
const Q_SCALE_MAX: f64 = 1e4;
/// The CUSUM's slack, in standard deviations.
const CUSUM_SLACK: f64 = 0.5;

/// The Kalman servo. See the module documentation.
#[derive(Clone, Debug)]
pub struct KalmanServo {
    cfg: KalmanConfig,
    source: StampSource,
    interval_s: f64,
    /// The frequency adjustment set now, ppb (positive = faster).
    freq: f64,
    started: bool,
    theta: f64,
    omega: f64,
    p: [[f64; 2]; 2],
    r: f64,
    q_scale: f64,
    count: u64,
    first_update: bool,
    last_local: i64,
    /// Steps asked for since `last_local`, ns, to take out of the next dt.
    stepped_ns: f64,
    cusum_hi: f64,
    cusum_lo: f64,
    hi_len: u32,
    lo_len: u32,
    bias: f64,
    gated: u64,
    rejected: u64,
    /// The measurement variance it started from, ns²: the floor of the
    /// estimate is a hundredth of it.
    r_config: f64,
    /// A slow average of the free oscillator's estimated frequency, and
    /// the variance of the estimate around it (ppb, ppb²).
    y_mean: f64,
    y_var: f64,
}

impl KalmanServo {
    /// A servo for stamps from `source`, with the frequency now set on the
    /// clock (`current_freq_ppb`).
    pub fn new(cfg: KalmanConfig, source: StampSource, current_freq_ppb: f64) -> Self {
        KalmanServo {
            cfg,
            source,
            interval_s: 1.0,
            freq: current_freq_ppb,
            started: false,
            theta: 0.0,
            omega: 0.0,
            p: [[0.0; 2]; 2],
            r: Self::default_r(&cfg, source),
            q_scale: 1.0,
            count: 0,
            first_update: true,
            last_local: 0,
            stepped_ns: 0.0,
            cusum_hi: 0.0,
            cusum_lo: 0.0,
            hi_len: 0,
            lo_len: 0,
            bias: 0.0,
            gated: 0,
            rejected: 0,
            r_config: Self::default_r(&cfg, source),
            y_mean: 0.0,
            y_var: 0.0,
        }
    }

    fn default_r(cfg: &KalmanConfig, source: StampSource) -> f64 {
        let sd = cfg.measurement_std_ns.unwrap_or(match source {
            StampSource::Hardware | StampSource::Pps => 20.0,
            StampSource::Software | StampSource::Unknown => 5_000.0,
        });
        (sd * sd).max(R_FLOOR)
    }

    /// The measurement noise it believes now, one standard deviation, ns.
    pub fn measurement_std_ns(&self) -> f64 {
        sqrt(self.r)
    }

    /// The process-noise scale it has adapted to (1 = as configured).
    pub fn process_noise_scale(&self) -> f64 {
        self.q_scale
    }

    /// Samples not used because they fell outside the gate.
    pub fn gated(&self) -> u64 {
        self.gated
    }

    /// Samples refused because their offset or delay was not a finite
    /// number (NaN or infinite).
    pub fn rejected(&self) -> u64 {
        self.rejected
    }

    /// The lowest measurement variance the estimate may reach, ns².
    fn r_floor(&self) -> f64 {
        (self.r_config / 100.0).max(R_FLOOR)
    }

    fn q(&self, dt: f64) -> [[f64; 2]; 2] {
        let q1 = sq(1e9 * self.cfg.wfm_adev_1s) * self.q_scale;
        let q2 = 3.0 * sq(1e9 * self.cfg.rwfm_adev_1s) * self.q_scale;
        [
            [q1 * dt + q2 * dt * dt * dt / 3.0, q2 * dt * dt / 2.0],
            [q2 * dt * dt / 2.0, q2 * dt],
        ]
    }

    fn predict(&mut self, dt: f64) {
        self.theta += self.omega * dt;
        let p = self.p;
        let q = self.q(dt);
        let p00 = p[0][0] + 2.0 * dt * p[0][1] + dt * dt * p[1][1] + q[0][0];
        let p01 = p[0][1] + dt * p[1][1] + q[0][1];
        let p11 = p[1][1] + q[1][1];
        self.p = [[p00, p01], [p01, p11]];
    }

    fn update(&mut self, nu: f64) {
        let p = self.p;
        let s = p[0][0] + self.r;
        let k0 = p[0][0] / s;
        let k1 = p[0][1] / s;
        self.theta += k0 * nu;
        self.omega += k1 * nu;
        // Joseph form, kept symmetric and positive.
        let a = 1.0 - k0;
        let p00 = a * a * p[0][0] + k0 * k0 * self.r;
        let p01 = a * (p[0][1] - k1 * p[0][0]) + k0 * k1 * self.r;
        let p11 = p[1][1] - 2.0 * k1 * p[0][1] + k1 * k1 * p[0][0] + k1 * k1 * self.r;
        self.p = [[p00.max(0.0), p01], [p01, p11.max(1e-12)]];
    }

    fn start(&mut self, s: &Sample) {
        self.started = true;
        self.theta = s.offset_ns;
        self.omega = 0.0;
        let f0 = self.cfg.initial_freq_std_ppb;
        self.p = [[self.r, 0.0], [0.0, f0 * f0]];
        self.count = 1;
        self.last_local = s.local_ns;
        self.stepped_ns = 0.0;
        self.cusum_hi = 0.0;
        self.cusum_lo = 0.0;
        self.hi_len = 0;
        self.lo_len = 0;
        self.bias = 0.0;
    }

    fn steer(&mut self, state: ServoState, step_ns: f64) -> Decision {
        let tau = (self.cfg.steer_intervals * self.interval_s).max(self.interval_s);
        let m = self.cfg.steps.max_freq_ppb;
        let target = self.freq - self.omega - self.theta / tau;
        let new = target.clamp(-m, m);
        self.omega += new - self.freq;
        self.freq = new;
        Decision {
            state,
            freq_ppb: new,
            step_ns,
        }
    }
}

fn sq(x: f64) -> f64 {
    x * x
}

impl Servo for KalmanServo {
    fn sample(&mut self, s: &Sample) -> Decision {
        if !s.is_finite() {
            // One NaN or infinity would poison the state for good: refuse
            // it, keep the frequency, count it.
            self.rejected += 1;
            return Decision {
                state: ServoState::Unlocked,
                freq_ppb: self.freq,
                step_ns: 0.0,
            };
        }
        if s.source != self.source && self.count == 0 {
            self.source = s.source;
            self.r = Self::default_r(&self.cfg, s.source);
            self.r_config = self.r;
        }
        if !self.started {
            self.start(s);
            return Decision {
                state: ServoState::Unlocked,
                freq_ppb: self.freq,
                step_ns: 0.0,
            };
        }
        let dt_ns = (s.local_ns.saturating_sub(self.last_local)) as f64 - self.stepped_ns;
        if dt_ns.is_nan() || dt_ns <= 0.0 {
            // A sample from the past (or a clock stepped by someone else).
            self.start(s);
            return Decision {
                state: ServoState::Unlocked,
                freq_ppb: self.freq,
                step_ns: 0.0,
            };
        }
        self.last_local = s.local_ns;
        self.stepped_ns = 0.0;
        let dt = dt_ns * 1e-9;
        self.predict(dt);
        self.count += 1;

        let z = s.offset_ns;
        let nu = z - self.theta;
        let p_prior = self.p[0][0];
        let sv = p_prior + self.r;
        let steps = self.cfg.steps;

        let g = self.cfg.gate_sigma;
        let u = nu / sqrt(sv);
        let uc = u.clamp(-g, g);
        let mut use_it = true;
        let mut confirmed_change = false;
        if self.count > 3 {
            // A two-sided CUSUM of the (clipped) normalised innovations:
            // noise keeps it near zero; a real move of the offset, or a
            // frequency the model does not expect, makes it climb.
            self.cusum_hi = (self.cusum_hi + uc - CUSUM_SLACK).max(0.0);
            self.cusum_lo = (self.cusum_lo - uc - CUSUM_SLACK).max(0.0);
            self.hi_len = if self.cusum_hi > 0.0 {
                self.hi_len + 1
            } else {
                0
            };
            self.lo_len = if self.cusum_lo > 0.0 {
                self.lo_len + 1
            } else {
                0
            };
            let h = self.cfg.change_threshold;
            if self.cusum_hi > h || self.cusum_lo > h {
                // Not noise. Widen the offset's variance by the move, and
                // the frequency's by a sixteenth of the move's square over
                // the time it took to show: a leader or path step leaves
                // the frequency as it was (widening it fully made the
                // filter wander for ten seconds after one), a frequency
                // change is learnt from the next samples with the raised
                // process noise.
                confirmed_change = true;
                let len = self.hi_len.max(self.lo_len).max(1) as f64;
                self.p[0][0] += nu * nu;
                self.p[1][1] += sq(nu / (len * dt)) / 16.0;
                self.cusum_hi = 0.0;
                self.cusum_lo = 0.0;
                self.hi_len = 0;
                self.lo_len = 0;
                self.bias = 0.0;
                if self.cfg.adapt_process_noise {
                    self.q_scale = (self.q_scale * 4.0).min(Q_SCALE_MAX);
                }
            } else if u * u > g * g {
                // Outside the gate: packet delay variation, a rogue sample.
                use_it = false;
                self.gated += 1;
            }
        }

        // A raised process noise relaxes back to the configured one over
        // about 512 samples once the change is followed.
        if self.cfg.adapt_process_noise && !confirmed_change {
            self.q_scale = 1.0 + (self.q_scale - 1.0) * (1.0 - 1.0 / 512.0);
        }

        if use_it {
            if !confirmed_change && self.count > 3 {
                // Measurement noise from the innovations.
                // At most 1/16 per sample at first (one small innovation
                // must not set R to its floor and gate the good samples
                // after it), down to 1/128.
                let alpha = 1.0 / ((self.count - 3) as f64).clamp(16.0, 128.0);
                let r_obs = nu * nu - p_prior;
                self.r = ((1.0 - alpha) * self.r + alpha * r_obs).max(self.r_floor());
            }
            self.update(nu);
        }

        // The scatter of the frequency estimate, for an honest holdover
        // bound: packet delay variation filtered through the delay median
        // is not white, so P can be more sure of the frequency than the
        // estimate's own wandering says it should be.
        let y = self.omega - self.freq;
        if self.count <= 4 {
            self.y_mean = y;
            self.y_var = 0.0;
        } else {
            let a = 1.0 / ((self.count - 4) as f64).min(1024.0);
            self.y_mean += (y - self.y_mean) * a;
            self.y_var += (sq(y - self.y_mean) - self.y_var) * a;
        }

        // Step decisions, on the same rules as the PI servo: on the first
        // decision (the second sample), and later on a confirmed change.
        let mut state = ServoState::Locked;
        let mut step_ns = 0.0;
        let first = self.first_update && self.count >= 2;
        let big_first = first
            && steps.first_step_threshold_ns > 0.0
            && abs(self.theta) > steps.first_step_threshold_ns;
        let big_later = (confirmed_change || first)
            && steps.step_threshold_ns > 0.0
            && abs(self.theta) > steps.step_threshold_ns;
        if first {
            self.first_update = false;
        }
        if big_first || big_later {
            state = ServoState::Jump;
            step_ns = -self.theta;
            self.theta = 0.0;
            self.stepped_ns = step_ns;
        }
        self.steer(state, step_ns)
    }

    fn set_interval(&mut self, interval_s: f64) {
        if interval_s > 0.0 {
            self.interval_s = interval_s;
        }
    }

    fn reset(&mut self) {
        self.started = false;
        self.count = 0;
        self.q_scale = 1.0;
        self.r = Self::default_r(&self.cfg, self.source);
        self.r_config = self.r;
    }

    fn freq_ppb(&self) -> f64 {
        self.freq
    }

    fn enter_holdover(&mut self) -> f64 {
        // Set the holdover frequency in the model too: the rate error it
        // estimates becomes zero (less any part the limit keeps), so that
        // when samples return its prediction matches the clock.
        let new = self.holdover_freq_ppb();
        self.omega += new - self.freq;
        self.freq = new;
        new
    }

    fn holdover_freq_ppb(&self) -> f64 {
        // The frequency that makes the estimated rate error zero: the one
        // set now less the part steering the last offset out.
        let m = self.cfg.steps.max_freq_ppb;
        (self.freq - self.omega).clamp(-m, m)
    }

    fn estimate(&self) -> Option<Estimate> {
        if !self.started {
            return None;
        }
        Some(Estimate {
            offset_ns: self.theta,
            freq_error_ppb: self.omega,
            offset_std_ns: Some(sqrt(self.p[0][0])),
            freq_std_ppb: Some(sqrt(self.p[1][1])),
        })
    }

    fn uncertainty(&self, elapsed_s: f64) -> Option<f64> {
        if !self.started || self.count < 2 {
            return None;
        }
        let t = elapsed_s.max(0.0);
        let p = self.p;
        let q = self.q(t);
        // The frequency's variance: the filter's, or the estimate's own
        // scatter if that is larger.
        let p11 = p[1][1].max(self.y_var);
        Some(sqrt(p[0][0] + 2.0 * t * p[0][1] + t * t * p11 + q[0][0]))
    }

    fn kind(&self) -> ServoKind {
        ServoKind::Kalman
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;

    #[test]
    fn learns_a_frequency_and_steers_it_out() {
        let mut k = KalmanServo::new(KalmanConfig::default(), StampSource::Hardware, 0.0);
        k.set_interval(1.0);
        // A clock 25 ppm fast, 5 µs ahead, perfect measurements.
        let mut theta = 5_000.0;
        let mut freq = 0.0;
        for i in 0..200 {
            let d = k.sample(&Sample {
                local_ns: i * 1_000_000_000,
                offset_ns: theta,
                delay_ns: None,
                source: StampSource::Hardware,
            });
            if d.state == ServoState::Jump {
                theta += d.step_ns;
            }
            freq = d.freq_ppb;
            theta += (25_000.0 + freq) * 1.0;
        }
        assert!((freq + 25_000.0).abs() < 1.0, "{freq}");
        assert!(theta.abs() < 5.0, "{theta}");
        assert!(k.uncertainty(0.0).unwrap() < 20.0);
        // In holdover the bound grows.
        assert!(k.uncertainty(1000.0).unwrap() > k.uncertainty(10.0).unwrap());
    }

    /// A clock `freq_err_ppb` fast, measured every `dt_s` with white
    /// noise of `noise_ns`, steered by `k` for `n` samples: the true
    /// errors after the first `skip`.
    fn steer_loop(
        k: &mut KalmanServo,
        seed: u64,
        n: usize,
        dt_s: f64,
        noise_ns: f64,
        freq_err_ppb: f64,
    ) -> (Vec<f64>, f64) {
        let mut rng = crate::sim::Rng::new(seed);
        k.set_interval(dt_s);
        let mut theta = 3_000.0;
        let mut freq = 0.0;
        let mut errs = Vec::new();
        for i in 0..n {
            let d = k.sample(&Sample {
                local_ns: (i as f64 * dt_s * 1e9) as i64,
                offset_ns: theta + noise_ns * rng.gauss(),
                delay_ns: None,
                source: StampSource::Hardware,
            });
            if d.state == ServoState::Jump {
                theta += d.step_ns;
            }
            freq = d.freq_ppb;
            theta += (freq_err_ppb + freq) * dt_s;
            errs.push(theta);
        }
        (errs, freq)
    }

    #[test]
    fn one_small_early_innovation_does_not_collapse_the_measurement_noise() {
        // Measurement noise of 30 ns, the configured guess 20 ns: over 60
        // seeds no run may gate more than 1 % of its samples or end with
        // an RMS error above the noise. (With the noise estimate's first
        // step weighted 1, one small innovation set it to its floor and
        // the gate then refused good samples in a third of the seeds.)
        for seed in 0..60 {
            let mut k = KalmanServo::new(KalmanConfig::default(), StampSource::Hardware, 0.0);
            let (errs, _) = steer_loop(&mut k, seed, 4_000, 0.125, 30.0, 12_000.0);
            let tail = &errs[800..];
            let rms = (tail.iter().map(|e| e * e).sum::<f64>() / tail.len() as f64).sqrt();
            assert!(k.gated() < 40, "seed {seed}: {} gated", k.gated());
            assert!(rms < 30.0, "seed {seed}: RMS {rms:.1} ns");
            let r = k.measurement_std_ns();
            assert!(
                r > 15.0 && r < 45.0,
                "seed {seed}: noise estimate {r:.1} ns"
            );
        }
    }

    #[test]
    fn a_non_finite_sample_is_refused_and_changes_nothing() {
        let mut k = KalmanServo::new(KalmanConfig::default(), StampSource::Hardware, 0.0);
        let (_, freq) = steer_loop(&mut k, 1, 400, 0.125, 10.0, 5_000.0);
        let before = k.estimate().unwrap();
        for bad in [
            Sample {
                local_ns: 401 * 125_000_000,
                offset_ns: f64::NAN,
                delay_ns: None,
                source: StampSource::Hardware,
            },
            Sample {
                local_ns: 402 * 125_000_000,
                offset_ns: f64::INFINITY,
                delay_ns: None,
                source: StampSource::Hardware,
            },
            Sample {
                local_ns: 403 * 125_000_000,
                offset_ns: 0.0,
                delay_ns: Some(f64::NAN),
                source: StampSource::Hardware,
            },
        ] {
            let d = k.sample(&bad);
            assert_eq!(d.state, ServoState::Unlocked);
            assert_eq!(d.freq_ppb, freq);
        }
        assert_eq!(k.rejected(), 3);
        assert_eq!(k.estimate().unwrap(), before);
        // And it goes on steering with good samples.
        let d = k.sample(&Sample {
            local_ns: 404 * 125_000_000,
            offset_ns: before.offset_ns,
            delay_ns: None,
            source: StampSource::Hardware,
        });
        assert_eq!(d.state, ServoState::Locked);
        assert!(d.freq_ppb.is_finite());
        assert!(k.estimate().unwrap().offset_ns.is_finite());
    }

    #[test]
    fn entering_holdover_sets_the_models_frequency_to_the_one_applied() {
        // Steer a large offset out (so the frequency set holds a large
        // steering part, omega = -theta/tau), then lose the samples.
        let mut k = KalmanServo::new(
            KalmanConfig {
                steps: StepPolicy {
                    first_step_threshold_ns: 0.0,
                    ..StepPolicy::default()
                },
                ..KalmanConfig::default()
            },
            StampSource::Hardware,
            0.0,
        );
        k.set_interval(0.125);
        // 15 µs off with no step allowed: a dozen samples in, most of the
        // frequency set is still steering that offset out.
        let mut theta = 15_000.0;
        let mut t = 0i64;
        let mut freq = 0.0;
        let dt = 125_000_000i64;
        for _ in 0..12 {
            let d = k.sample(&Sample {
                local_ns: t,
                offset_ns: theta,
                delay_ns: None,
                source: StampSource::Hardware,
            });
            freq = d.freq_ppb;
            theta += (2_000.0 + freq) * 0.125;
            t += dt;
        }
        let omega = k.estimate().unwrap().freq_error_ppb;
        assert!(
            omega.abs() > 100.0,
            "the test needs a large steering part: {omega}"
        );
        let hold = k.enter_holdover();
        assert_eq!(k.freq_ppb(), hold);
        assert!((hold - (freq - omega)).abs() < 1e-9);
        let e = k.estimate().unwrap();
        assert!(
            e.freq_error_ppb.abs() < 1e-9,
            "model rate error {}",
            e.freq_error_ppb
        );
        // 60 s without samples at the holdover frequency, then samples
        // again: the model's prediction matches the clock (no gated
        // samples, no change detected, offset still small).
        for _ in 0..480 {
            theta += (2_000.0 + hold) * 0.125;
            t += dt;
        }
        let gated = k.gated();
        for _ in 0..40 {
            let d = k.sample(&Sample {
                local_ns: t,
                offset_ns: theta,
                delay_ns: None,
                source: StampSource::Hardware,
            });
            theta += (2_000.0 + d.freq_ppb) * 0.125;
            t += dt;
        }
        assert_eq!(k.gated(), gated, "samples after holdover were refused");
        assert!(theta.abs() < 200.0, "{theta}");
    }

    #[test]
    fn steps_on_the_first_decision_when_far() {
        let mut k = KalmanServo::new(KalmanConfig::default(), StampSource::Hardware, 0.0);
        let s = |t: i64, o: f64| Sample {
            local_ns: t,
            offset_ns: o,
            delay_ns: None,
            source: StampSource::Hardware,
        };
        assert_eq!(k.sample(&s(0, 1e6)).state, ServoState::Unlocked);
        let d = k.sample(&s(1_000_000_000, 1e6));
        assert_eq!(d.state, ServoState::Jump);
        assert!((d.step_ns + 1e6).abs() < 100.0, "{}", d.step_ns);
    }
}
