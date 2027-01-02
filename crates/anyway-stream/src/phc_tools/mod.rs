// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Clock tools for a card's PTP hardware clock (PHC), in the roles
//! linuxptp's `phc2sys` and `ts2phc` play, and for the system clock on a
//! PTP leader's time without one (`ptp4l -S`'s), written from the kernel's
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
//! * [`ptp_sys`]: the system clock kept on a PTP leader's time, the
//!   engine's follower read as [`sys`] reads a card's clock; follower only.
//!
//! The cores ([`sys::SysSync`], [`gnss::GnssDiscipline`]) do no I/O, so
//! that tests feed them synthetic readings, pulses and sentences. The
//! Linux part (`run`, built on Linux only) opens the devices and drives
//! them.
//!
//! None of them serves PTP.

pub mod gnss;
pub mod nmea;
pub mod ptp_sys;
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
/// clock by default ([`Oscillator::CRYSTAL`]): an uncompensated crystal, whose frequency wanders far more than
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

/// The oscillator a clock runs on, as the Kalman servo is to model it:
/// its white and random-walk frequency noise, each as an Allan deviation
/// at 1 s. The model sets how far the filter trusts its frequency and so
/// the holdover bound it states ([`anyway_ptp_servo::Servo::uncertainty`]):
/// a steadier oscillator, a slower-growing bound and a longer class 7 in
/// holdover. The PI servo takes no model.
///
/// [`Oscillator::CRYSTAL`] is measured (see [`CRYSTAL_WFM_ADEV_1S`]);
/// [`Oscillator::TCXO`] and [`Oscillator::OCXO`] are typical figures for
/// the class, from published datasheet figures, not measured here: give
/// the numbers ([`Oscillator::parse`]) for a part that has been measured.
///
/// A model steadier than the clock is the worse mistake: on a clock that
/// wanders more than about three times the model (a Raspberry Pi running
/// hot against the crystal model, say), the PI servo follows it more
/// closely than the Kalman servo. To choose: measure the free clock's
/// Allan deviation (`anyway phc offset` with the servo off, or a
/// replay through `anyway-servo`) and take a model at or a little above
/// it; if the clock's wander changes with load and temperature beyond
/// that, use `--servo pi`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Oscillator {
    /// White frequency noise, Allan deviation at 1 s (a fraction).
    pub wfm_adev_1s: f64,
    /// Random-walk frequency noise, Allan deviation at 1 s (a fraction).
    pub rwfm_adev_1s: f64,
    /// The longest holdover stated as clockClass 7 with this model, s,
    /// whatever the bound says, for a model whose holdover has not been
    /// measured: `None`, no cap beyond the configured one.
    pub unmeasured_holdover_max_s: Option<u32>,
}

impl Oscillator {
    /// An uncompensated crystal (the default): [`CRYSTAL_WFM_ADEV_1S`],
    /// [`CRYSTAL_RWFM_ADEV_1S`], measured on a Raspberry Pi 5.
    pub const CRYSTAL: Oscillator = Oscillator {
        wfm_adev_1s: CRYSTAL_WFM_ADEV_1S,
        rwfm_adev_1s: CRYSTAL_RWFM_ADEV_1S,
        unmeasured_holdover_max_s: None,
    };

    /// A temperature-compensated crystal (TCXO; the TimeHAT's card clock
    /// runs on one). Typical, not measured: white FM 3 × 10⁻¹⁰ at 1 s,
    /// between a Super-TCXO's (distributors list 1.5 to 3 × 10⁻¹¹ at
    /// 10 s for SiTime's SiT5356) and the crystal's measured 10⁻⁹;
    /// random-walk FM 3 × 10⁻¹⁰ at 1 s, from Meinberg's oscillator table
    /// (TCXO: ±1 × 10⁻⁷ after 24 h free-running at a constant
    /// temperature), taken as a random walk, 10⁻⁷ / √(3 × 86 400) ≈
    /// 2 × 10⁻¹⁰, rounded up.
    ///
    /// Its holdover is capped at [`UNMEASURED_HOLDOVER_MAX_S`] as
    /// class 7 until a TCXO's holdover has been measured: the bound
    /// assumes no frequency step when holdover starts, and a step of
    /// of 10 to 50 ppb (plausible on a cheap TCXO: a temperature change
    /// as the antenna is lost, say) takes the error past the bound within
    /// the bound's first minutes. 20 s is about the crystal model's own
    /// time in class 7 at the default limit, so the preset steers better
    /// than the crystal model but never claims class 7 longer. Once its
    /// holdover has been measured, give the figures as numbers to lift
    /// the cap.
    pub const TCXO: Oscillator = Oscillator {
        wfm_adev_1s: 3e-10,
        rwfm_adev_1s: 3e-10,
        unmeasured_holdover_max_s: Some(UNMEASURED_HOLDOVER_MAX_S),
    };

    /// An oven-controlled crystal (OCXO), of the standard grade. Typical,
    /// not measured: white FM 1 × 10⁻¹⁰ at 1 s (Micro Crystal's standard
    /// OCXO datasheet: Allan deviation under 0.5 ppb from 0.1 to 30 s;
    /// better ovens are far below); random-walk FM 1 × 10⁻¹¹ at 1 s, from
    /// Meinberg's oscillator table (OCXO SQ: ±5 × 10⁻⁹ after 24 h
    /// free-running), as for the TCXO: 5 × 10⁻⁹ / √(3 × 86 400) ≈
    /// 1 × 10⁻¹¹.
    ///
    /// Capped at [`UNMEASURED_HOLDOVER_MAX_S`] as class 7 until its
    /// holdover has been measured, as [`Oscillator::TCXO`] is: its slow
    /// bound makes a frequency step when holdover starts worse, not
    /// better (simulated, uncapped, with a 10 ppb step: class 7 for
    /// 912 s while the error grew to 9.1 µs).
    /// The model still steers better; give the figures as numbers to lift
    /// the cap once holdover is measured.
    pub const OCXO: Oscillator = Oscillator {
        wfm_adev_1s: 1e-10,
        rwfm_adev_1s: 1e-11,
        unmeasured_holdover_max_s: Some(UNMEASURED_HOLDOVER_MAX_S),
    };

    /// Reads `crystal`, `tcxo`, `ocxo` (both capped, see
    /// [`Oscillator::TCXO`]), or two numbers `WFM,RWFM` (uncapped; each
    /// an Allan deviation at 1 s, such as `3e-10,3e-10`), each positive
    /// and under 10⁻⁵.
    pub fn parse(text: &str) -> Result<Oscillator, String> {
        match text.to_ascii_lowercase().as_str() {
            "crystal" => return Ok(Oscillator::CRYSTAL),
            "tcxo" => return Ok(Oscillator::TCXO),
            "ocxo" => return Ok(Oscillator::OCXO),
            _ => {}
        }
        let (w, r) = text.split_once(',').ok_or_else(|| {
            format!("{text}: not crystal, tcxo, ocxo, or WFM,RWFM (Allan deviations at 1 s)")
        })?;
        let number = |t: &str| -> Result<f64, String> {
            let v: f64 = t.trim().parse().map_err(|_| format!("{t}: not a number"))?;
            if v > 0.0 && v < 1e-5 {
                Ok(v)
            } else {
                Err(format!(
                    "{t}: an Allan deviation at 1 s is above 0 and below 1e-5"
                ))
            }
        };
        Ok(Oscillator {
            wfm_adev_1s: number(w)?,
            rwfm_adev_1s: number(r)?,
            unmeasured_holdover_max_s: None,
        })
    }
}

/// The longest class 7 stated with an unmeasured preset
/// ([`Oscillator::TCXO`], [`Oscillator::OCXO`]), s.
pub const UNMEASURED_HOLDOVER_MAX_S: u32 = 20;

impl Default for Oscillator {
    fn default() -> Self {
        Oscillator::CRYSTAL
    }
}

/// A servo of the kind asked for, with the step policy given, starting
/// from the frequency adjustment set now. The Kalman servo models
/// `oscillator`.
///
/// # Panics
///
/// For a kind added to `anyway-ptp-servo` after this version of
/// `anyway-stream`.
pub fn make_servo(
    kind: ServoKind,
    steps: StepPolicy,
    source: StampSource,
    oscillator: Oscillator,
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
            kalman_config(steps, oscillator),
            source,
            current_freq_ppb,
        )),
        // `ServoKind` is non-exhaustive from anyway-ptp-servo 0.1.0-beta.9,
        // so a later release may add a servo. Another servo in its place
        // would steer a clock in a way nobody asked for.
        other => unreachable!("a servo this crate does not know: {other:?}"),
    }
}

/// The Kalman servo's configuration for `oscillator`.
fn kalman_config(steps: StepPolicy, oscillator: Oscillator) -> KalmanConfig {
    KalmanConfig {
        steps,
        wfm_adev_1s: oscillator.wfm_adev_1s,
        rwfm_adev_1s: oscillator.rwfm_adev_1s,
        ..KalmanConfig::default()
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

    /// The median magnitude of the last `n`: what the values usually are,
    /// whatever a single one is. `None` with none.
    pub(crate) fn usual(&self, n: usize) -> Option<f64> {
        let mut last: Vec<f64> = self.last(n).map(f64::abs).collect();
        last.sort_by(f64::total_cmp);
        let (above, below) = (last.get(last.len() / 2)?, last.get((last.len() - 1) / 2)?);
        Some((above + below) / 2.0)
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
    fn what_is_usual_is_the_median_magnitude() {
        let mut r = Recent::default();
        assert_eq!(r.usual(8), None);
        for (v, usual) in [(-4.0, 4.0), (2.0, 3.0), (900.0, 4.0), (-6.0, 5.0)] {
            r.push(v);
            assert_eq!(r.usual(8), Some(usual));
        }
        assert_eq!(r.usual(1), Some(6.0));
    }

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

    #[test]
    fn the_kalman_model_is_the_oscillator_s() {
        let k = kalman_config(StepPolicy::default(), Oscillator::default());
        // Both figures of the crystal, white FM as well as random walk.
        assert_eq!(k.wfm_adev_1s, 1e-9);
        assert_eq!(k.rwfm_adev_1s, 3e-9);
        let k = kalman_config(StepPolicy::default(), Oscillator::TCXO);
        assert_eq!((k.wfm_adev_1s, k.rwfm_adev_1s), (3e-10, 3e-10));
        // The rest is the servo crate's.
        let d = KalmanConfig::default();
        assert_eq!(k.gate_sigma, d.gate_sigma);
        assert_eq!(k.initial_freq_std_ppb, d.initial_freq_std_ppb);
    }

    #[test]
    fn oscillators_are_named_or_given() {
        assert_eq!(Oscillator::parse("crystal"), Ok(Oscillator::CRYSTAL));
        assert_eq!(Oscillator::parse("TCXO"), Ok(Oscillator::TCXO));
        assert_eq!(Oscillator::parse("ocxo"), Ok(Oscillator::OCXO));
        assert_eq!(
            Oscillator::parse("2e-10, 5e-11"),
            Ok(Oscillator {
                wfm_adev_1s: 2e-10,
                rwfm_adev_1s: 5e-11,
                unmeasured_holdover_max_s: None,
            })
        );
        for bad in [
            "rubidium",
            "1e-10",
            "0,1e-10",
            "1e-10,-1",
            "1e-3,1e-10",
            "a,b",
        ] {
            assert!(Oscillator::parse(bad).is_err(), "{bad}");
        }
        // Steadier in order, both figures.
        let [x, t, o] = [Oscillator::CRYSTAL, Oscillator::TCXO, Oscillator::OCXO];
        assert!(x.wfm_adev_1s > t.wfm_adev_1s && t.wfm_adev_1s > o.wfm_adev_1s);
        assert!(x.rwfm_adev_1s > t.rwfm_adev_1s && t.rwfm_adev_1s > o.rwfm_adev_1s);
    }
}
