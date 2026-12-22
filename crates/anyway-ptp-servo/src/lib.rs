// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Clock servos for PTP, with no I/O: they take measured offsets and say
//! how to steer the local clock. Stage 4 of the Rust PTP study
//! (aes-coordination `notes/ptp-rust-study-2026-12-20.md`, section 5.6).
//!
//! * [`Servo`]: the one trait. A sample in ([`Sample`]: when, the offset
//!   from the leader, the path delay, which kind of clock made the stamps),
//!   a [`Decision`] out (a frequency to set, in ppb, and whether to step).
//! * [`PiServo`]: a proportional-integral servo that behaves as linuxptp's
//!   `pi` servo does with its default settings, kept as the control for A-B-A
//!   comparisons. Written from the documented algorithm (ptp4l(8): `pi_*`
//!   options, `step_threshold`, `first_step_threshold`), not from its code.
//! * [`KalmanServo`]: the default. A two-state (offset, frequency) Kalman
//!   filter with measurement noise and process noise estimated online,
//!   outlier gating, and an uncertainty that grows honestly in holdover.
//! * [`AdaptiveServo`]: a bank of Kalman filters for clocks of every
//!   class, steering from the one that has lately predicted best, so no
//!   oscillator model is given (`anyway phc sys`'s default).
//! * [`DelayFilter`] and [`Exchange`]: from the four timestamps of IEEE
//!   1588-2019 11.3 to a [`Sample`], with a moving median of the path delay
//!   as ptp4l's default `delay_filter` does, so both servos see the same
//!   offsets.
//!
//! With the `std` feature (on by default) the crate also has the simulator
//! ([`sim`]), the figures of merit ([`metrics`]), the replay of recorded
//! ptp4l, ts2phc, phc2sys and `anyway phc sys` logs ([`replay`]) and a
//! system clock modelled from the bench's logs ([`bench`]); `RESULTS.md` holds the
//! numbers, and the `anyway-servo` tool runs both.
//!
//! # Sign conventions
//!
//! * `offset_ns` is local time minus leader time (offsetFromMaster, IEEE
//!   1588-2019 11.2 and 11.3): positive when the local clock is ahead.
//! * [`Decision::freq_ppb`] is the frequency adjustment to **set** on the
//!   local clock, in parts per billion, positive to make it run faster:
//!   what goes to `clock_adjtime` (as `freq` in units of 2^-16 ppm) as it
//!   is. ptp4l prints the opposite sign (its `freq` is the servo's output,
//!   and it sets the negative of it).
//! * [`Decision::step_ns`] is what to **add** to the local clock when the
//!   decision is [`ServoState::Jump`].
//!
//! # How a caller drives it
//!
//! For each Sync (with its Follow_Up) once a path delay is known:
//! build a [`Sample`] (or an [`Exchange`] through a [`DelayFilter`]), call
//! [`Servo::sample`], then apply the [`Decision`]: step the clock by
//! `step_ns` if the state is `Jump`, and set the frequency to `freq_ppb`.
//! The servo assumes every decision is applied; a caller that cannot steer
//! (a clock that only maps time, as Stream's `ClockModel` does today) keeps
//! the [`Servo::estimate`] instead. When samples stop, call
//! [`Servo::enter_holdover`], set the frequency it returns, and read [`Servo::uncertainty`] for the
//! error bound to announce.

#![cfg_attr(not(feature = "std"), no_std)]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod adaptive;
pub mod kalman;
pub mod math;
pub mod pi;

#[cfg(feature = "std")]
pub mod bench;
#[cfg(feature = "std")]
pub mod metrics;
#[cfg(feature = "std")]
pub mod replay;
#[cfg(feature = "std")]
pub mod report;
#[cfg(feature = "std")]
pub mod sim;

pub use adaptive::{AdaptiveConfig, AdaptiveServo};
pub use kalman::{KalmanConfig, KalmanServo};
pub use pi::{PiConfig, PiServo};

/// Which clock made a sample's timestamps: the servos pick their default
/// gains and noise from it, and a caller must never mix a hardware receive
/// stamp with a software transmit stamp in one sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StampSource {
    /// Stamped by the network interface's PTP hardware clock.
    Hardware,
    /// Stamped by the operating system (SO_TIMESTAMPING software, or a
    /// user-space read of the clock).
    Software,
    /// An external timestamp of a pulse-per-second edge on the clock being
    /// steered (ts2phc's input: PTP_EXTTS_REQUEST); no network, no delay.
    Pps,
    /// Not known: treated as software.
    Unknown,
}

impl StampSource {
    /// True for stamps made by hardware (a NIC's clock or an external
    /// timestamp), which get linuxptp's hardware PI constants.
    pub fn is_hardware(self) -> bool {
        matches!(self, StampSource::Hardware | StampSource::Pps)
    }
}

/// One measurement for a servo.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    /// The local clock's time when it was measured (the Sync's receive
    /// time t2), in nanoseconds. Only differences between samples are used;
    /// steps the servo asked for are taken out of them.
    pub local_ns: i64,
    /// Local time minus leader time, in nanoseconds, path delay already
    /// taken out.
    pub offset_ns: f64,
    /// The mean path delay used, in nanoseconds, when there is one.
    pub delay_ns: Option<f64>,
    /// Which clock made the stamps.
    pub source: StampSource,
}

impl Sample {
    /// True when the offset, and the delay if there is one, are finite
    /// numbers. A servo refuses a sample that is not.
    pub fn is_finite(&self) -> bool {
        self.offset_ns.is_finite() && self.delay_ns.is_none_or(f64::is_finite)
    }
}

/// The four timestamps of one delay request-response exchange (IEEE
/// 1588-2019 11.3), in nanoseconds, with the corrections already summed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Exchange {
    /// Sync sent, leader time (originTimestamp or preciseOriginTimestamp).
    pub t1: i64,
    /// Sync received, local time.
    pub t2: i64,
    /// Delay_Req sent, local time.
    pub t3: i64,
    /// Delay_Req received, leader time (receiveTimestamp of Delay_Resp).
    pub t4: i64,
    /// correctionField of Sync plus Follow_Up, in nanoseconds.
    pub sync_correction_ns: f64,
    /// correctionField of Delay_Resp, in nanoseconds.
    pub delay_correction_ns: f64,
}

impl Exchange {
    /// The raw mean path delay, ((t2 - t1) + (t4 - t3)) / 2 less the
    /// corrections (11.3.2).
    pub fn raw_delay_ns(&self) -> f64 {
        let ms = (self.t2 - self.t1) as f64 - self.sync_correction_ns;
        let sm = (self.t4 - self.t3) as f64 - self.delay_correction_ns;
        (ms + sm) / 2.0
    }
}

/// The state a servo reports, as linuxptp's servos do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServoState {
    /// Still collecting; the clock should not be touched beyond the
    /// frequency given (which is the one already set).
    Unlocked,
    /// Step the clock by [`Decision::step_ns`], then set the frequency.
    Jump,
    /// Tracking: set the frequency.
    Locked,
}

/// What to do with the local clock after a sample.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Decision {
    /// The state.
    pub state: ServoState,
    /// The frequency adjustment to set, ppb, positive to run faster.
    pub freq_ppb: f64,
    /// When the state is [`ServoState::Jump`], the amount to add to the
    /// local clock, in nanoseconds; otherwise 0.
    pub step_ns: f64,
}

/// What a servo believes about the local clock, with its uncertainty when
/// it has one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Estimate {
    /// Local minus leader, nanoseconds, at the last sample, after its
    /// decision was applied.
    pub offset_ns: f64,
    /// How much faster than the leader the local clock runs, ppb, with
    /// the frequency set now.
    pub freq_error_ppb: f64,
    /// One standard deviation of `offset_ns`, when the servo models it.
    pub offset_std_ns: Option<f64>,
    /// One standard deviation of `freq_error_ppb`, when the servo models it.
    pub freq_std_ppb: Option<f64>,
}

/// Which servo it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServoKind {
    /// [`PiServo`].
    Pi,
    /// [`KalmanServo`].
    Kalman,
    /// [`AdaptiveServo`].
    Adaptive,
}

impl ServoKind {
    /// A short name for tables and logs.
    pub fn name(self) -> &'static str {
        match self {
            ServoKind::Pi => "PI",
            ServoKind::Kalman => "Kalman",
            ServoKind::Adaptive => "adaptive",
        }
    }
}

/// When to step rather than slew, shared by both servos (ptp4l(8):
/// `first_step_threshold`, `step_threshold`; values in nanoseconds, 0 for
/// never).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StepPolicy {
    /// Step on the first decision if the offset is larger than this
    /// (ptp4l's default: 20 000 ns).
    pub first_step_threshold_ns: f64,
    /// Step at any later time if the offset is larger than this (ptp4l's
    /// default: 0, never).
    pub step_threshold_ns: f64,
    /// The largest frequency adjustment the clock takes, ppb (ptp4l's
    /// `max_frequency`, 900 000 000, and the clock's own limit: the
    /// smaller of the two).
    pub max_freq_ppb: f64,
}

impl Default for StepPolicy {
    fn default() -> Self {
        StepPolicy {
            first_step_threshold_ns: 20_000.0,
            step_threshold_ns: 0.0,
            max_freq_ppb: 900_000_000.0,
        }
    }
}

/// The interface every servo offers; the port code (Stream's follower, a
/// future ts2phc) drives a `dyn Servo` and does not know which one it is.
pub trait Servo {
    /// Takes one sample and says what to do to the local clock.
    fn sample(&mut self, sample: &Sample) -> Decision;
    /// The Sync (or pulse) interval, seconds: called before the first
    /// sample and whenever the leader's logSyncInterval changes (as
    /// linuxptp's `servo_sync_interval`).
    fn set_interval(&mut self, interval_s: f64);
    /// Forgets everything learnt except the frequency now set (a new
    /// leader, a link that came back).
    fn reset(&mut self);
    /// The frequency adjustment set now, ppb.
    fn freq_ppb(&self) -> f64;
    /// The frequency adjustment to set when samples stop (holdover), ppb:
    /// the servo's best estimate of the one that keeps the clock at the
    /// leader's rate, without the part that was steering an offset out.
    /// By default the frequency set now (linuxptp's behaviour).
    fn holdover_freq_ppb(&self) -> f64 {
        self.freq_ppb()
    }
    /// Samples have stopped: returns the frequency to set (the same as
    /// [`Servo::holdover_freq_ppb`]) and makes the servo's own model agree
    /// that it is now set. Call it once, when the caller's Sync timeout
    /// fires, and set the frequency it returns. By default only returns it.
    fn enter_holdover(&mut self) -> f64 {
        self.holdover_freq_ppb()
    }
    /// The servo's belief about the clock after the last sample, if it has
    /// had one.
    fn estimate(&self) -> Option<Estimate>;
    /// One standard deviation of the clock's error `elapsed_s` seconds
    /// after the last sample with no sample since (holdover), nanoseconds;
    /// `None` when the servo has no model of it (PI).
    fn uncertainty(&self, elapsed_s: f64) -> Option<f64>;
    /// Which servo this is.
    fn kind(&self) -> ServoKind;
}

/// The largest [`DelayFilter`] window.
pub const MAX_DELAY_WINDOW: usize = 64;

/// A moving median of the raw path delay, as ptp4l's default
/// (`delay_filter moving_median`, `delay_filter_length 10`), turning
/// exchanges into samples. No allocation.
#[derive(Clone, Debug)]
pub struct DelayFilter {
    window: [f64; MAX_DELAY_WINDOW],
    len: usize,
    filled: usize,
    next: usize,
}

impl DelayFilter {
    /// A filter over the last `len` delays (1 to [`MAX_DELAY_WINDOW`]).
    pub fn new(len: usize) -> Self {
        DelayFilter {
            window: [0.0; MAX_DELAY_WINDOW],
            len: len.clamp(1, MAX_DELAY_WINDOW),
            filled: 0,
            next: 0,
        }
    }

    /// Adds a raw delay, nanoseconds.
    pub fn push(&mut self, raw_ns: f64) {
        self.window[self.next] = raw_ns;
        self.next = (self.next + 1) % self.len;
        if self.filled < self.len {
            self.filled += 1;
        }
    }

    /// The median of the delays held (the mean of the middle two for an
    /// even count), or `None` before the first.
    pub fn delay_ns(&self) -> Option<f64> {
        if self.filled == 0 {
            return None;
        }
        let mut sorted = [0.0; MAX_DELAY_WINDOW];
        let held = &mut sorted[..self.filled];
        held.copy_from_slice(&self.window[..self.filled]);
        // Insertion sort: at most 64 values, no allocation.
        for i in 1..held.len() {
            let v = held[i];
            let mut j = i;
            while j > 0 && held[j - 1] > v {
                held[j] = held[j - 1];
                j -= 1;
            }
            held[j] = v;
        }
        let n = held.len();
        Some(if n % 2 == 1 {
            held[n / 2]
        } else {
            (held[n / 2 - 1] + held[n / 2]) / 2.0
        })
    }

    /// Empties the filter (a new leader).
    pub fn reset(&mut self) {
        self.filled = 0;
        self.next = 0;
    }

    /// The sample for a Sync with timestamps `t1` and `t2` (and its
    /// correction), using the filtered delay; `None` before any delay.
    pub fn sample(
        &self,
        t1: i64,
        t2: i64,
        sync_correction_ns: f64,
        source: StampSource,
    ) -> Option<Sample> {
        let delay = self.delay_ns()?;
        Some(Sample {
            local_ns: t2,
            offset_ns: (t2 - t1) as f64 - sync_correction_ns - delay,
            delay_ns: Some(delay),
            source,
        })
    }

    /// Adds the exchange's raw delay, then gives its Sync's sample.
    pub fn exchange(&mut self, e: &Exchange, source: StampSource) -> Option<Sample> {
        self.push(e.raw_delay_ns());
        self.sample(e.t1, e.t2, e.sync_correction_ns, source)
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;

    #[test]
    fn the_delay_filter_takes_the_median_of_its_window() {
        let mut f = DelayFilter::new(3);
        assert_eq!(f.delay_ns(), None);
        f.push(10.0);
        assert_eq!(f.delay_ns(), Some(10.0));
        f.push(30.0);
        assert_eq!(f.delay_ns(), Some(20.0));
        f.push(1000.0);
        assert_eq!(f.delay_ns(), Some(30.0));
        f.push(20.0); // 10 falls out: 30, 1000, 20
        assert_eq!(f.delay_ns(), Some(30.0));
    }

    #[test]
    fn an_exchange_gives_offset_and_delay_by_clause_11_3() {
        // Local clock 500 ns ahead, 2 000 ns each way.
        let e = Exchange {
            t1: 1_000_000,
            t2: 1_000_000 + 2_000 + 500,
            t3: 1_100_000 + 500,
            t4: 1_100_000 + 2_000,
            sync_correction_ns: 0.0,
            delay_correction_ns: 0.0,
        };
        assert_eq!(e.raw_delay_ns(), 2_000.0);
        let mut f = DelayFilter::new(10);
        let s = f.exchange(&e, StampSource::Hardware).unwrap();
        assert_eq!(s.offset_ns, 500.0);
        assert_eq!(s.delay_ns, Some(2_000.0));
    }
}
