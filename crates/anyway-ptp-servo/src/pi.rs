// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A proportional-integral servo that behaves as linuxptp's `pi` servo
//! with its defaults: the control for A-B-A comparisons, so that a
//! difference between Anyway's stack and linuxptp's comes from the filter
//! and not from the plumbing.
//!
//! Written from the documented behaviour (ptp4l(8), options `pi_*`,
//! `step_threshold`, `first_step_threshold`, `max_frequency`) and the Rust
//! PTP study (section 5.3); no linuxptp code was used. The behaviour:
//!
//! * Gains from the sync interval `I` (seconds):
//!   `kp = min(kp_scale * I^kp_exponent, kp_norm_max / I)` and
//!   `ki = min(ki_scale * I^ki_exponent, ki_norm_max / I)`, with
//!   `kp_scale, ki_scale` = 0.7, 0.3 for hardware stamps and 0.1, 0.001 for
//!   software, exponents -0.3 and 0.4, norm maxima 0.7 and 0.3.
//! * First sample: kept, nothing done (unlocked).
//! * Second sample: the frequency error is estimated from the two offsets
//!   and their local times; then a step if the offset exceeds
//!   `first_step_threshold` (or `step_threshold`), else locked.
//! * Later: output = `kp * offset + integral + ki * offset`, clamped to
//!   the maximum frequency; the integral takes `ki * offset` only when the
//!   output was not clamped (no wind-up). An offset beyond
//!   `step_threshold` (when set) starts over from the first sample.
//!
//! Like linuxptp it works in "how fast the local clock runs" (positive
//! when fast) and the adjustment it gives is the opposite; see the crate's
//! sign conventions.

use crate::math::{abs, powf};
use crate::{Decision, Estimate, Sample, Servo, ServoKind, ServoState, StampSource, StepPolicy};

/// The PI servo's settings, named as ptp4l's options.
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
        }
    }
}

/// linuxptp's PI servo, re-implemented. See the module documentation.
#[derive(Clone, Debug)]
pub struct PiServo {
    cfg: PiConfig,
    hardware: bool,
    interval_s: f64,
    kp: f64,
    ki: f64,
    /// The integral term, ppb, "local runs fast" sign.
    drift: f64,
    /// The last output, "local runs fast" sign.
    last: f64,
    offsets: [f64; 2],
    locals: [i64; 2],
    count: u8,
    first_update: bool,
    last_offset: Option<f64>,
}

impl PiServo {
    /// A servo for stamps from `source`, with the frequency now set on the
    /// clock (`current_freq_ppb`, positive = running faster), as linuxptp
    /// reads it from the clock at start.
    pub fn new(cfg: PiConfig, source: StampSource, current_freq_ppb: f64) -> Self {
        let mut s = PiServo {
            cfg,
            hardware: source.is_hardware(),
            interval_s: 1.0,
            kp: 0.0,
            ki: 0.0,
            drift: -current_freq_ppb,
            last: -current_freq_ppb,
            offsets: [0.0; 2],
            locals: [0; 2],
            count: 0,
            first_update: true,
            last_offset: None,
        };
        s.set_interval(1.0);
        s
    }

    /// The proportional and integral gains in use.
    pub fn gains(&self) -> (f64, f64) {
        (self.kp, self.ki)
    }

    fn clamp(&self, v: f64) -> f64 {
        let m = self.cfg.steps.max_freq_ppb;
        v.clamp(-m, m)
    }
}

impl Servo for PiServo {
    fn sample(&mut self, s: &Sample) -> Decision {
        let offset = s.offset_ns;
        let steps = self.cfg.steps;
        let mut out = self.last;
        let mut step_ns = 0.0;
        let state;
        match self.count {
            0 => {
                self.offsets[0] = offset;
                self.locals[0] = s.local_ns;
                self.count = 1;
                state = ServoState::Unlocked;
            }
            1 => {
                self.offsets[1] = offset;
                self.locals[1] = s.local_ns;
                let dt = self.locals[1].saturating_sub(self.locals[0]);
                if dt <= 0 {
                    // A sample from the past: start again.
                    self.count = 0;
                    state = ServoState::Unlocked;
                } else {
                    // The two offsets were measured with the frequency
                    // unchanged; their slope is the clock's frequency error
                    // with it, scaled for the adjustment already in place.
                    self.drift +=
                        (1e9 - self.drift) * (self.offsets[1] - self.offsets[0]) / dt as f64;
                    self.drift = self.clamp(self.drift);
                    let big_first = self.first_update
                        && steps.first_step_threshold_ns > 0.0
                        && abs(offset) > steps.first_step_threshold_ns;
                    let big =
                        steps.step_threshold_ns > 0.0 && abs(offset) > steps.step_threshold_ns;
                    if big_first || big {
                        state = ServoState::Jump;
                        step_ns = -offset;
                    } else {
                        state = ServoState::Locked;
                    }
                    self.first_update = false;
                    out = self.drift;
                    self.count = 2;
                }
            }
            _ => {
                if steps.step_threshold_ns > 0.0 && abs(offset) > steps.step_threshold_ns {
                    self.count = 0;
                    state = ServoState::Unlocked;
                } else {
                    let ki_term = self.ki * offset;
                    let v = self.kp * offset + self.drift + ki_term;
                    let m = steps.max_freq_ppb;
                    if v < -m {
                        out = -m;
                    } else if v > m {
                        out = m;
                    } else {
                        out = v;
                        self.drift += ki_term;
                    }
                    state = ServoState::Locked;
                }
            }
        }
        self.last = out;
        self.last_offset = Some(if state == ServoState::Jump {
            0.0
        } else {
            offset
        });
        Decision {
            state,
            freq_ppb: -out,
            step_ns,
        }
    }

    fn set_interval(&mut self, interval_s: f64) {
        if interval_s.is_nan() || interval_s <= 0.0 {
            return;
        }
        self.interval_s = interval_s;
        let (kp_scale, ki_scale) = match (self.cfg.kp_scale, self.cfg.ki_scale) {
            (kp, ki) if kp > 0.0 && ki > 0.0 => (kp, ki),
            _ if self.hardware => (0.7, 0.3),
            _ => (0.1, 0.001),
        };
        self.kp = (kp_scale * powf(interval_s, self.cfg.kp_exponent))
            .min(self.cfg.kp_norm_max / interval_s);
        self.ki = (ki_scale * powf(interval_s, self.cfg.ki_exponent))
            .min(self.cfg.ki_norm_max / interval_s);
    }

    fn reset(&mut self) {
        self.count = 0;
        self.drift = self.last;
        self.last_offset = None;
    }

    fn freq_ppb(&self) -> f64 {
        -self.last
    }

    fn estimate(&self) -> Option<Estimate> {
        // A PI servo has no model of its error: the last offset and the
        // integral term (its frequency estimate) are all it holds.
        self.last_offset.map(|o| Estimate {
            offset_ns: o,
            freq_error_ppb: self.drift - self.last,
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

    fn sample(local_ns: i64, offset_ns: f64) -> Sample {
        Sample {
            local_ns,
            offset_ns,
            delay_ns: None,
            source: StampSource::Hardware,
        }
    }

    #[test]
    fn gains_follow_ptp4l_defaults() {
        let mut pi = PiServo::new(PiConfig::default(), StampSource::Hardware, 0.0);
        let (kp, ki) = pi.gains();
        assert!((kp - 0.7).abs() < 1e-12 && (ki - 0.3).abs() < 1e-12);
        // Hardware stamps at 8 per second: 0.7 * 0.125^-0.3 and
        // 0.3 * 0.125^0.4 (computed, not yet seen from ptp4l).
        pi.set_interval(0.125);
        let (kp, ki) = pi.gains();
        assert!((kp - 1.3062).abs() < 1e-3, "{kp}");
        assert!((ki - 0.1306).abs() < 1e-3, "{ki}");
        // Software, 1 s: ptp4l 4.4 printed "PI servo: sync interval 1.000
        // kp 0.100 ki 0.001000" on a software-stamped port.
        let sw = PiServo::new(PiConfig::default(), StampSource::Software, 0.0);
        let (kp, ki) = sw.gains();
        assert!((kp - 0.1).abs() < 1e-12 && (ki - 0.001).abs() < 1e-12);
    }

    #[test]
    fn two_samples_estimate_frequency_then_step_if_far() {
        let mut pi = PiServo::new(PiConfig::default(), StampSource::Hardware, 0.0);
        // Local runs 10 ppm fast and is 1 ms ahead.
        let d = pi.sample(&sample(0, 1_000_000.0));
        assert_eq!(d.state, ServoState::Unlocked);
        let d = pi.sample(&sample(1_000_000_000, 1_010_000.0));
        assert_eq!(d.state, ServoState::Jump);
        assert!((d.step_ns + 1_010_000.0).abs() < 1e-6);
        assert!((d.freq_ppb + 10_000.0).abs() < 1e-6, "{}", d.freq_ppb);
        let d = pi.sample(&sample(2_000_000_000, 0.0));
        assert_eq!(d.state, ServoState::Locked);
    }

    #[test]
    fn the_integral_stops_when_the_output_is_clamped() {
        let cfg = PiConfig {
            steps: StepPolicy {
                max_freq_ppb: 1000.0,
                ..StepPolicy::default()
            },
            ..PiConfig::default()
        };
        let mut pi = PiServo::new(cfg, StampSource::Hardware, 0.0);
        pi.sample(&sample(0, 0.0));
        pi.sample(&sample(1_000_000_000, 0.0));
        let d = pi.sample(&sample(2_000_000_000, 1e9));
        assert_eq!(d.freq_ppb, -1000.0);
        let d = pi.sample(&sample(3_000_000_000, 0.0));
        assert_eq!(d.freq_ppb, 0.0, "no wind-up");
    }
}
