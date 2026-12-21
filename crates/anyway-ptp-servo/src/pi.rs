// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A proportional-integral clock servo with linuxptp's documented `pi`
//! gains, kept as the control for A-B-A comparisons with the Kalman servo.
//!
//! # Provenance
//!
//! Written clean-room on 2026-12-20 from the ptp4l(8) documentation (the
//! `pi_proportional_*`, `pi_integral_*`, `first_step_threshold`,
//! `step_threshold` and `max_frequency` options and their defaults), from
//! textbook PI control with conditional-integration anti-windup, and from
//! the behaviour seen in real ptp4l logs (the state printed on each line,
//! `s0` then `s1` or `s2`). No linuxptp source was read or used.
//!
//! # How it works
//!
//! The servo is in one of two phases (collecting, then tracking):
//!
//! 1. **Collecting.** It keeps the frequency already set and reports
//!    [`ServoState::Unlocked`] while it gathers [`PiConfig::fit_samples`]
//!    samples (2 by default, which gives ptp4l's observed one `s0` line).
//! 2. On the last of those it **estimates**: a least-squares line through
//!    the collected offsets against local time gives how fast the clock
//!    runs against the leader, so the frequency that would hold it still
//!    is the one set less that slope. That estimate seeds the integrator.
//!    If the offset is then beyond `first_step_threshold` the decision is
//!    [`ServoState::Jump`] (step the offset out, set the estimate);
//!    otherwise the loop closes at once ([`ServoState::Locked`]).
//! 3. **Tracking.** Each sample, with error `e` = the offset (ns):
//!    `output = integrator - kp * e`, and the integrator takes `-ki * e`
//!    unless the output is at the frequency limit and the update would push
//!    it further in (conditional integration). An offset beyond
//!    `step_threshold` (when set) steps the clock and keeps the integrator.
//!
//! # Gains
//!
//! As ptp4l(8) documents them, from the sync interval `T` in seconds:
//! `kp = min(kp_scale * T^kp_exponent, kp_norm_max / T)` and
//! `ki = min(ki_scale * T^ki_exponent, ki_norm_max / T)`, the scales
//! defaulting by stamp source (0.7 and 0.3 for hardware, 0.1 and 0.001 for
//! software). Both caps bound a product with `T`, so both gains are read
//! here as rates per second: over one interval the proportional term takes
//! out `kp * T` of the offset and each integrator step adds `ki * T` of it
//! per interval, both dimensionless and at most 0.7 and 0.3. With the
//! offset obeying `e[n+1] = e[n] - T * output[n]`, the loop's poles are the
//! roots of `z^2 - (2 - kp*T - ki*T) z + (1 - kp*T)`; at the caps they lie
//! at |z| = 0.55, well inside the unit circle.

use crate::math::{abs, powf};
use crate::{Decision, Estimate, Sample, Servo, ServoKind, ServoState, StampSource, StepPolicy};

/// The most samples the first frequency fit can take.
pub const MAX_FIT_SAMPLES: usize = 16;

/// The PI servo's settings: ptp4l's option names, with its defaults.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PiConfig {
    /// `pi_proportional_scale`; 0 means the default for the stamp source
    /// (0.7 hardware, 0.1 software).
    pub kp_scale: f64,
    /// `pi_proportional_exponent` (-0.3).
    pub kp_exponent: f64,
    /// `pi_proportional_norm_max` (0.7).
    pub kp_norm_max: f64,
    /// `pi_integral_scale`; 0 means the default for the stamp source (0.3
    /// hardware, 0.001 software).
    pub ki_scale: f64,
    /// `pi_integral_exponent` (0.4).
    pub ki_exponent: f64,
    /// `pi_integral_norm_max` (0.3).
    pub ki_norm_max: f64,
    /// Steps and the frequency limit.
    pub steps: StepPolicy,
    /// How many samples the first frequency estimate is fitted over (2 to
    /// [`MAX_FIT_SAMPLES`]); the servo reports `Unlocked` and leaves the
    /// frequency alone until it has them. 2, the default, matches the one
    /// `s0` line ptp4l prints before its first `s1` or `s2`; more samples
    /// give a better first estimate on noisy stamps, at one interval each.
    pub fit_samples: usize,
}

impl Default for PiConfig {
    fn default() -> Self {
        PiConfig {
            kp_scale: 0.0,
            kp_exponent: -0.3,
            kp_norm_max: 0.7,
            ki_scale: 0.0,
            ki_exponent: 0.4,
            ki_norm_max: 0.3,
            steps: StepPolicy::default(),
            fit_samples: 2,
        }
    }
}

/// Where the servo is in its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Gathering samples for the first frequency estimate; the frequency is
    /// left as it was.
    Collecting,
    /// The loop is closed.
    Tracking,
}

/// The collected samples for the first estimate: seconds since the first
/// one (local time), and the offset in ns. No allocation.
#[derive(Clone, Copy, Debug)]
struct Fit {
    origin_ns: i64,
    points: [(f64, f64); MAX_FIT_SAMPLES],
    len: usize,
}

impl Fit {
    fn new() -> Self {
        Fit {
            origin_ns: 0,
            points: [(0.0, 0.0); MAX_FIT_SAMPLES],
            len: 0,
        }
    }

    fn clear(&mut self) {
        self.len = 0;
    }

    /// Adds a sample; a time that does not move forward starts again from it.
    fn push(&mut self, local_ns: i64, offset_ns: f64) {
        if self.len == 0 {
            self.origin_ns = local_ns;
        }
        let t = (local_ns - self.origin_ns) as f64 * 1e-9;
        if self.len > 0 && t <= self.points[self.len - 1].0 {
            self.len = 0;
            self.origin_ns = local_ns;
            self.points[0] = (0.0, offset_ns);
            self.len = 1;
            return;
        }
        if self.len < MAX_FIT_SAMPLES {
            self.points[self.len] = (t, offset_ns);
            self.len += 1;
        }
    }

    /// The least-squares slope of offset against time, ns per second
    /// (= ppb): how much faster than the leader the clock runs.
    fn slope_ppb(&self) -> Option<f64> {
        let pts = &self.points[..self.len];
        if pts.len() < 2 {
            return None;
        }
        let n = pts.len() as f64;
        let (st, sx) = pts.iter().fold((0.0, 0.0), |(a, b), p| (a + p.0, b + p.1));
        let (mt, mx) = (st / n, sx / n);
        let (mut num, mut den) = (0.0, 0.0);
        for p in pts {
            num += (p.0 - mt) * (p.1 - mx);
            den += (p.0 - mt) * (p.0 - mt);
        }
        if den > 0.0 {
            Some(num / den)
        } else {
            None
        }
    }
}

/// A PI servo with linuxptp's documented gains, written from that
/// documentation alone. See the module documentation.
#[derive(Clone, Debug)]
pub struct PiServo {
    cfg: PiConfig,
    kp_scale: f64,
    ki_scale: f64,
    interval_s: f64,
    kp: f64,
    ki: f64,
    phase: Phase,
    fit: Fit,
    /// The frequency that would hold the clock at the leader's rate, ppb:
    /// the integral term.
    integrator_ppb: f64,
    /// The frequency set now, ppb.
    output_ppb: f64,
    /// The offset after the last decision was applied, ns.
    last_offset_ns: Option<f64>,
    /// Samples refused because their offset or delay was not finite.
    rejected: u64,
}

impl PiServo {
    /// A PI servo for stamps from `source`, starting with the frequency
    /// adjustment `current_freq_ppb` already set on the clock. The sync
    /// interval is 1 s until [`Servo::set_interval`] says otherwise.
    pub fn new(cfg: PiConfig, source: StampSource, current_freq_ppb: f64) -> Self {
        let hw = source.is_hardware();
        let pick = |v: f64, hw_default: f64, sw_default: f64| {
            if v > 0.0 {
                v
            } else if hw {
                hw_default
            } else {
                sw_default
            }
        };
        let cfg = PiConfig {
            fit_samples: cfg.fit_samples.clamp(2, MAX_FIT_SAMPLES),
            ..cfg
        };
        let mut servo = PiServo {
            kp_scale: pick(cfg.kp_scale, 0.7, 0.1),
            ki_scale: pick(cfg.ki_scale, 0.3, 0.001),
            cfg,
            interval_s: 1.0,
            kp: 0.0,
            ki: 0.0,
            phase: Phase::Collecting,
            fit: Fit::new(),
            integrator_ppb: current_freq_ppb,
            output_ppb: current_freq_ppb,
            last_offset_ns: None,
            rejected: 0,
        };
        servo.update_gains();
        servo
    }

    /// The proportional and integral gains now in use, per second.
    pub fn gains(&self) -> (f64, f64) {
        (self.kp, self.ki)
    }

    /// Samples refused because their offset or delay was not a finite
    /// number (NaN or infinite).
    pub fn rejected(&self) -> u64 {
        self.rejected
    }

    fn update_gains(&mut self) {
        let t = self.interval_s;
        let c = &self.cfg;
        self.kp = (self.kp_scale * powf(t, c.kp_exponent)).min(c.kp_norm_max / t);
        self.ki = (self.ki_scale * powf(t, c.ki_exponent)).min(c.ki_norm_max / t);
    }

    /// The frequency limit, ppb (none when 0 or less).
    fn limit(&self) -> f64 {
        let m = self.cfg.steps.max_freq_ppb;
        if m > 0.0 {
            m
        } else {
            f64::INFINITY
        }
    }

    fn within_limit(&self, v: f64) -> f64 {
        let m = self.limit();
        v.clamp(-m, m)
    }

    fn decide(
        &mut self,
        state: ServoState,
        freq_ppb: f64,
        step_ns: f64,
        offset_ns: f64,
    ) -> Decision {
        self.output_ppb = freq_ppb;
        self.last_offset_ns = Some(offset_ns + step_ns);
        Decision {
            state,
            freq_ppb,
            step_ns,
        }
    }

    /// The last collected sample: fit, seed the integrator, step or close
    /// the loop.
    fn estimate_and_start(&mut self, offset_ns: f64) -> Decision {
        let Some(slope) = self.fit.slope_ppb() else {
            // Not enough spread in time to fit: keep collecting.
            return self.decide(ServoState::Unlocked, self.output_ppb, 0.0, offset_ns);
        };
        self.integrator_ppb = self.within_limit(self.output_ppb - slope);
        self.fit.clear();
        self.phase = Phase::Tracking;
        let first = self.cfg.steps.first_step_threshold_ns;
        if first > 0.0 && abs(offset_ns) > first {
            let f = self.integrator_ppb;
            self.decide(ServoState::Jump, f, -offset_ns, offset_ns)
        } else {
            let f = self.within_limit(self.integrator_ppb - self.kp * offset_ns);
            self.decide(ServoState::Locked, f, 0.0, offset_ns)
        }
    }

    /// One closed-loop update.
    fn track(&mut self, offset_ns: f64) -> Decision {
        let threshold = self.cfg.steps.step_threshold_ns;
        if threshold > 0.0 && abs(offset_ns) > threshold {
            let f = self.within_limit(self.integrator_ppb);
            return self.decide(ServoState::Jump, f, -offset_ns, offset_ns);
        }
        let push = -self.ki * offset_ns;
        let candidate = self.integrator_ppb + push;
        let wanted = candidate - self.kp * offset_ns;
        let m = self.limit();
        // Conditional integration: at the limit, integrate only towards it
        // being lifted.
        let winding_up = (wanted > m && push > 0.0) || (wanted < -m && push < 0.0);
        if !winding_up {
            self.integrator_ppb = self.within_limit(candidate);
        }
        let f = self.within_limit(self.integrator_ppb - self.kp * offset_ns);
        self.decide(ServoState::Locked, f, 0.0, offset_ns)
    }
}

impl Servo for PiServo {
    fn sample(&mut self, s: &Sample) -> Decision {
        if !s.is_finite() {
            // A NaN or infinite offset or delay is not a measurement: one
            // would poison the integrator for good. Refuse it, keep the
            // frequency, count it.
            self.rejected += 1;
            return Decision {
                state: ServoState::Unlocked,
                freq_ppb: self.output_ppb,
                step_ns: 0.0,
            };
        }
        match self.phase {
            Phase::Collecting => {
                self.fit.push(s.local_ns, s.offset_ns);
                if self.fit.len >= self.cfg.fit_samples {
                    self.estimate_and_start(s.offset_ns)
                } else {
                    let f = self.output_ppb;
                    self.decide(ServoState::Unlocked, f, 0.0, s.offset_ns)
                }
            }
            Phase::Tracking => self.track(s.offset_ns),
        }
    }

    fn set_interval(&mut self, interval_s: f64) {
        if interval_s.is_finite() && interval_s > 0.0 {
            self.interval_s = interval_s;
            self.update_gains();
        }
    }

    fn reset(&mut self) {
        self.phase = Phase::Collecting;
        self.fit.clear();
        self.integrator_ppb = self.output_ppb;
        self.last_offset_ns = None;
    }

    fn freq_ppb(&self) -> f64 {
        self.output_ppb
    }

    fn estimate(&self) -> Option<Estimate> {
        if self.phase != Phase::Tracking {
            return None;
        }
        Some(Estimate {
            offset_ns: self.last_offset_ns?,
            freq_error_ppb: self.output_ppb - self.integrator_ppb,
            offset_std_ns: None,
            freq_std_ppb: None,
        })
    }

    fn uncertainty(&self, _elapsed_s: f64) -> Option<f64> {
        None
    }

    fn kind(&self) -> ServoKind {
        ServoKind::Pi
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;

    fn at(local_ns: i64, offset_ns: f64) -> Sample {
        Sample {
            local_ns,
            offset_ns,
            delay_ns: None,
            source: StampSource::Hardware,
        }
    }

    fn hw(steps: StepPolicy) -> PiServo {
        PiServo::new(
            PiConfig {
                steps,
                ..PiConfig::default()
            },
            StampSource::Hardware,
            0.0,
        )
    }

    #[test]
    fn the_gains_follow_the_documented_formula() {
        let mut s = hw(StepPolicy::default());
        let (kp, ki) = s.gains();
        assert!((kp - 0.7).abs() < 1e-12 && (ki - 0.3).abs() < 1e-12);
        s.set_interval(0.125);
        let (kp, ki) = s.gains();
        assert!((kp - 0.7 * 0.125f64.powf(-0.3)).abs() < 1e-9, "{kp}");
        assert!((ki - 0.3 * 0.125f64.powf(0.4)).abs() < 1e-9, "{ki}");
        // Long intervals hit the norm caps.
        s.set_interval(16.0);
        let (kp, ki) = s.gains();
        assert!((kp - 0.7 / 16.0).abs() < 1e-12, "{kp}");
        assert!((ki - (0.3 * 16f64.powf(0.4)).min(0.3 / 16.0)).abs() < 1e-12);
        let sw = PiServo::new(PiConfig::default(), StampSource::Software, 0.0);
        assert_eq!(sw.gains(), (0.1, 0.001));
    }

    #[test]
    fn two_samples_estimate_the_frequency_then_step_when_far() {
        let mut s = hw(StepPolicy::default());
        // 100 µs off and 1000 ppb fast.
        let d0 = s.sample(&at(0, 100_000.0));
        assert_eq!(d0.state, ServoState::Unlocked);
        assert_eq!(d0.freq_ppb, 0.0);
        assert!(s.estimate().is_none());
        let d1 = s.sample(&at(1_000_000_000, 101_000.0));
        assert_eq!(d1.state, ServoState::Jump);
        assert_eq!(d1.step_ns, -101_000.0);
        assert!((d1.freq_ppb + 1000.0).abs() < 1e-6, "{d1:?}");
        let e = s.estimate().unwrap();
        assert_eq!(e.offset_ns, 0.0);
        // Then it tracks.
        let d2 = s.sample(&at(2_000_000_000, 0.0));
        assert_eq!(d2.state, ServoState::Locked);
    }

    #[test]
    fn a_small_first_offset_closes_the_loop_without_a_step() {
        let mut s = hw(StepPolicy::default());
        s.sample(&at(0, 500.0));
        let d = s.sample(&at(1_000_000_000, 600.0));
        assert_eq!(d.state, ServoState::Locked);
        assert_eq!(d.step_ns, 0.0);
        // The estimate (-100) less kp * 600.
        assert!((d.freq_ppb - (-100.0 - 0.7 * 600.0)).abs() < 1e-6, "{d:?}");
    }

    #[test]
    fn a_longer_fit_waits_and_averages() {
        let mut s = PiServo::new(
            PiConfig {
                fit_samples: 4,
                ..PiConfig::default()
            },
            StampSource::Hardware,
            0.0,
        );
        // 50 ppb fast with ±10 ns of alternating noise.
        let noisy = [0.0, 60.0, 90.0, 160.0];
        for (k, x) in noisy.iter().enumerate() {
            let d = s.sample(&at(k as i64 * 1_000_000_000, *x));
            if k < 3 {
                assert_eq!(d.state, ServoState::Unlocked);
            } else {
                assert_eq!(d.state, ServoState::Locked);
            }
        }
        // Least squares through 0, 60, 90, 160 at 0..3 s: slope 51.
        let est = s.estimate().unwrap();
        assert!((s.freq_ppb() - (-51.0 - 0.7 * 160.0)).abs() < 1e-6);
        assert!((est.freq_error_ppb + 0.7 * 160.0).abs() < 1e-6);
    }

    #[test]
    fn the_loop_removes_a_frequency_error_and_its_offset() {
        // A clock 20 ppm fast, 8 Syncs a second, decisions applied.
        let mut s = hw(StepPolicy::default());
        s.set_interval(0.125);
        let natural = 20_000.0;
        let mut offset = 3_000.0;
        let mut t = 0i64;
        for _ in 0..800 {
            let d = s.sample(&at(t, offset));
            if d.state == ServoState::Jump {
                offset += d.step_ns;
            }
            offset += (natural + d.freq_ppb) * 0.125;
            t += 125_000_000;
        }
        assert!(offset.abs() < 1e-3, "{offset}");
        assert!((s.freq_ppb() + natural).abs() < 1e-3, "{}", s.freq_ppb());
    }

    #[test]
    fn the_integral_stops_when_the_output_is_at_the_limit() {
        let steps = StepPolicy {
            first_step_threshold_ns: 0.0,
            step_threshold_ns: 0.0,
            max_freq_ppb: 1_000.0,
        };
        let mut s = hw(steps);
        s.sample(&at(0, 0.0));
        s.sample(&at(1_000_000_000, 0.0));
        // A huge offset: the output sits at the limit, the integrator does
        // not run away.
        for k in 2..50 {
            let d = s.sample(&at(k * 1_000_000_000, 1e7));
            assert_eq!(d.freq_ppb, -1_000.0);
        }
        assert!(s.integrator_ppb.abs() <= 1_000.0);
        // With the offset gone, the output leaves the limit at once.
        let d = s.sample(&at(50_000_000_000, 0.0));
        assert!(d.freq_ppb.abs() < 1_000.0, "{d:?}");
    }

    #[test]
    fn a_later_step_keeps_the_frequency_and_reset_collects_again() {
        let steps = StepPolicy {
            step_threshold_ns: 1_000.0,
            ..StepPolicy::default()
        };
        let mut s = hw(steps);
        s.sample(&at(0, 0.0));
        s.sample(&at(1_000_000_000, 200.0));
        let i = s.integrator_ppb;
        let d = s.sample(&at(2_000_000_000, 5_000.0));
        assert_eq!(d.state, ServoState::Jump);
        assert_eq!(d.step_ns, -5_000.0);
        assert_eq!(d.freq_ppb, i);
        s.reset();
        assert!(s.estimate().is_none());
        let d = s.sample(&at(3_000_000_000, 10.0));
        assert_eq!(d.state, ServoState::Unlocked);
        assert_eq!(d.freq_ppb, i);
    }

    #[test]
    fn a_non_finite_sample_is_refused_and_changes_nothing() {
        // A clock 20 ppm fast, 8 Syncs a second, steered until locked.
        let mut s = hw(StepPolicy::default());
        s.set_interval(0.125);
        let natural = 20_000.0;
        let mut offset = 3_000.0;
        let mut freq = 0.0;
        for k in 0..400 {
            let d = s.sample(&at(k * 125_000_000, offset));
            if d.state == ServoState::Jump {
                offset += d.step_ns;
            }
            freq = d.freq_ppb;
            offset += (natural + freq) * 0.125;
        }
        let before = s.estimate().unwrap();
        let integrator = s.integrator_ppb;
        for bad in [
            at(401 * 125_000_000, f64::NAN),
            at(402 * 125_000_000, f64::INFINITY),
            Sample {
                delay_ns: Some(f64::NAN),
                ..at(403 * 125_000_000, 0.0)
            },
        ] {
            let d = s.sample(&bad);
            assert_eq!(d.state, ServoState::Unlocked);
            assert_eq!(d.freq_ppb, freq);
            assert_eq!(d.step_ns, 0.0);
        }
        assert_eq!(s.rejected(), 3);
        assert_eq!(s.freq_ppb(), freq);
        assert_eq!(s.integrator_ppb, integrator);
        assert_eq!(s.estimate().unwrap(), before);
        // And it goes on steering with good samples.
        let d = s.sample(&at(404 * 125_000_000, offset));
        assert_eq!(d.state, ServoState::Locked);
        assert!(d.freq_ppb.is_finite());
        assert!(s.estimate().unwrap().offset_ns.is_finite());
    }
}
