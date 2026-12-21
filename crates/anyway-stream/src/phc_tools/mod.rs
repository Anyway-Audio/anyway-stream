// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Two clock tools for a card's PTP hardware clock (PHC), in the roles
//! linuxptp's `phc2sys` and `ts2phc` play, written from the kernel's
//! interface (`linux/ptp_clock.h`, Documentation/driver-api/ptp.rst), the
//! NMEA 0183 sentence formats and the documented behaviour of those
//! programs, not from their code:
//!
//! * [`sys`]: the system clock (`CLOCK_REALTIME`) kept in step with a PHC.
//!   The offset is read with `PTP_SYS_OFFSET_PRECISE` where the card
//!   offers it, else the best (narrowest) of N `PTP_SYS_OFFSET_EXTENDED`
//!   readings, else `PTP_SYS_OFFSET`; an `anyway-ptp-servo` servo steers
//!   the system clock through `clock_adjtime`.
//! * [`gnss`]: a PHC disciplined from a GNSS receiver's pulse per second
//!   on one of the card's pins (`PTP_PIN_SETFUNC` to external timestamps,
//!   `PTP_EXTTS_REQUEST`, the events read from the clock's device), each
//!   second labelled from the receiver's NMEA RMC or ZDA ([`nmea`]).
//!   Pulse-width and spacing filters, holdover, and a clock quality that
//!   states only what is shown.
//!
//! The cores ([`sys::SysSync`], [`gnss::GnssDiscipline`]) do no I/O, so
//! that tests feed them synthetic readings, pulses and sentences. The
//! Linux part (`run`, built on Linux only) opens the devices and drives
//! them.
//!
//! Neither tool serves PTP.

pub mod gnss;
pub mod nmea;
pub mod sys;
pub mod utc_offset;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
pub mod run;

pub use anyway_ptp_servo::ServoKind;
use anyway_ptp_servo::{
    KalmanConfig, KalmanServo, PiConfig, PiServo, Servo, StampSource, StepPolicy,
};

/// The timescale a PHC keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timescale {
    /// TAI, PTP's timescale (IEEE 1588-2019 7.2.1): what a PHC serving or
    /// following PTP holds.
    Tai,
    /// UTC (an arbitrary timescale, in PTP's terms).
    Utc,
}

/// What a core asks of the clock it steers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action {
    /// Add this many nanoseconds to the clock.
    Step(i64),
    /// Set the clock's frequency adjustment, ppb (positive: faster).
    SetFrequency(f64),
}

/// The Kalman servo's oscillator model for a card's clock or a system
/// clock: an uncompensated crystal, whose frequency wanders far more than
/// the servo's defaults assume (they suit a disciplined network leader).
///
/// Measured on a Raspberry Pi 5 (its system clock against its Ethernet
/// PHC, 2026-12-21, from phc2sys's own run): the free frequency's Allan
/// deviation rises as the square root of τ from about 8 s on, 14 ppb at
/// 64 s, 20 ppb at 128 s: random-walk FM of about 1.75 × 10⁻⁹ at 1 s,
/// sixty times the default's 3 × 10⁻¹¹. With the default the filter
/// believed its frequency too long and the offset wandered by hundreds
/// of ns (median 59 to 179 ns against phc2sys's 18). These figures put
/// the model a little above what was measured, as the filter does worse
/// when the clock wanders more than it thinks than less (simulated with
/// the measured noise: 11 ns median, phc2sys's PI 13 ns).
pub const CRYSTAL_WFM_ADEV_1S: f64 = 1e-9;
/// See [`CRYSTAL_WFM_ADEV_1S`].
pub const CRYSTAL_RWFM_ADEV_1S: f64 = 3e-9;

/// A servo of the kind asked for, with the step policy given, starting
/// from the frequency adjustment set now. The Kalman servo models a
/// crystal ([`CRYSTAL_RWFM_ADEV_1S`]).
pub fn make_servo(
    kind: ServoKind,
    steps: StepPolicy,
    source: StampSource,
    current_freq_ppb: f64,
) -> Box<dyn Servo + Send> {
    match kind {
        ServoKind::Pi => Box::new(PiServo::new(
            PiConfig {
                steps,
                ..PiConfig::default()
            },
            source,
            current_freq_ppb,
        )),
        ServoKind::Kalman => Box::new(KalmanServo::new(
            KalmanConfig {
                steps,
                wfm_adev_1s: CRYSTAL_WFM_ADEV_1S,
                rwfm_adev_1s: CRYSTAL_RWFM_ADEV_1S,
                ..KalmanConfig::default()
            },
            source,
            current_freq_ppb,
        )),
    }
}

/// The last few offsets, for their mean and spread.
#[derive(Debug, Clone)]
pub struct Recent {
    values: [f64; Recent::LEN],
    len: usize,
    next: usize,
}

impl Default for Recent {
    fn default() -> Self {
        Recent {
            values: [0.0; Recent::LEN],
            len: 0,
            next: 0,
        }
    }
}

impl Recent {
    /// How many are kept.
    pub const LEN: usize = 16;

    /// Adds one.
    pub fn push(&mut self, v: f64) {
        self.values[self.next] = v;
        self.next = (self.next + 1) % Self::LEN;
        self.len = (self.len + 1).min(Self::LEN);
    }

    /// Forgets them.
    pub fn clear(&mut self) {
        self.len = 0;
        self.next = 0;
    }

    /// How many are held.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether none are held.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn held(&self) -> &[f64] {
        &self.values[..self.len]
    }

    /// The last `n` (at most [`Recent::LEN`]), newest last.
    pub fn last(&self, n: usize) -> impl Iterator<Item = f64> + '_ {
        let n = n.min(self.len);
        (0..n).map(move |i| self.values[(self.next + Self::LEN - n + i) % Self::LEN])
    }

    /// The mean, if any are held.
    pub fn mean(&self) -> Option<f64> {
        (!self.is_empty()).then(|| self.held().iter().sum::<f64>() / self.len as f64)
    }

    /// The sample standard deviation, with at least two.
    pub fn std(&self) -> Option<f64> {
        if self.len < 2 {
            return None;
        }
        let mean = self.mean()?;
        let ss: f64 = self.held().iter().map(|v| (v - mean).powi(2)).sum();
        Some((ss / (self.len - 1) as f64).sqrt())
    }

    /// The largest magnitude held.
    pub fn max_abs(&self) -> Option<f64> {
        self.held().iter().map(|v| v.abs()).reduce(f64::max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_keeps_the_last_sixteen() {
        let mut r = Recent::default();
        assert_eq!(r.mean(), None);
        for v in 0..20 {
            r.push(f64::from(v));
        }
        assert_eq!(r.len(), 16);
        assert_eq!(r.mean(), Some(11.5));
        assert_eq!(r.last(3).collect::<Vec<_>>(), [17.0, 18.0, 19.0]);
        assert_eq!(r.max_abs(), Some(19.0));
        assert!((r.std().unwrap() - 4.760952).abs() < 1e-5);
    }
}
