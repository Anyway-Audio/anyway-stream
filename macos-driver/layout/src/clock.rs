// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The card's clock.
//!
//! The plug-in keeps the card's frame count in a [`CardClock`]. It hands Core
//! Audio a zero timestamp every [`ZERO_PERIOD`] frames: a host time, a frame
//! count that is a multiple of the period, and the rate until the next one.
//!
//! One owning program may publish a [`ClockTarget`], a line saying which frame
//! the card should be at for any host time. At each zero timestamp the clock
//! picks the rate it wants for the next period: the target's ratio plus a
//! correction toward the line, held within 1 ± [`MAX_PPM`] ppm. Without a
//! target (never published, or the owner's heartbeat older than
//! [`STALE_TICKS_SECS`] or stamped in the future) it wants 1.0, the
//! machine's own clock. Either way the rate in force moves toward the one
//! wanted by at most [`SLEW_PPM`] per period, so Core Audio sees a ramp, never
//! a step. The frame count never jumps and never restarts.
//!
//! The rate is picked once a period, at each period boundary, from the
//! frame error against the target's line at that boundary. The correction
//! is the smallest of three: the frame error removed over about a second;
//! [`MAX_CORRECTION_PPM`]; and the brake, the most the slew limit can still
//! take back, one step a period, before the error reaches zero. Running an
//! offset `u` from the ratio for a period, then `u - s`, `u - 2s` and so on,
//! the last step whatever is left (slew `s`), gains at most
//! `ZERO_PERIOD * (u * (u + s) / (2 s) + s / 8)` frames; an offset no larger
//! than the one for which that equals the error can always be brought back
//! to the ratio as the error closes, so the error does not overshoot. An
//! offset of one step or less needs no staircase, so the brake allows at
//! least that; the one-second term keeps it to a third of the error a
//! period.
//!
//! The plug-in steps the clock when Core Audio asks for a zero timestamp
//! (while a program runs IO) and, otherwise, from a thread of its own every
//! quarter period (a plug-in without the idle ticker has no such thread:
//! its clock stands still with no IO). Neither comes exactly once a
//! period. [`CardClock::advance`] steps every period that
//! has ended since the last call one at a time, each at its own rate,
//! picking each next rate as above, so for gaps of up to [`MAX_STEPS`]
//! periods the card's timeline is identical, period for period, to one
//! asked once a period, whatever the cadence of the calls (a test checks
//! this against random gaps). A gap longer than that runs its oldest
//! periods at the rate in force, as an idle card would; the loop then
//! settles again. What Core Audio sees between calls is the last zero
//! timestamp's line; after a gap of `k` periods with the rate moving, the
//! new zero timestamp can lie off that line by up to
//! `ZERO_PERIOD * s * k * (k - 1) / 2` frames (none for `k = 1`): the frame
//! numbers stay whole periods and never go back, but the host time Core
//! Audio had extrapolated for them is corrected. While IO runs Core Audio
//! asks many times a period, so `k` is 1; with no IO the plug-in's thread
//! keeps it at 1, or 2 when a wake comes late. A target whose
//! ratio sits at the [`MAX_PPM`] limit leaves any phase error uncorrected, by
//! design of the clamp.
//!
//! The shared region carries the target (written by the owner, with its
//! heartbeat) and the card time (written by the plug-in), each behind its own
//! sequence counter: odd while its one writer changes it. A reader that sees
//! the same even value before and after reading has a whole update.
//!
//! `CardClock::advance`, `Region::target`, `Region::publish_card_time` and
//! `Region::card_time_rt` run on the plug-in's real-time thread: nothing here
//! locks, allocates or makes a system call.

use core::sync::atomic::{fence, Ordering};

use crate::region::Region;
use crate::SAMPLE_RATE;

/// Frames between Core Audio zero timestamps.
pub const ZERO_PERIOD: u32 = 16_384;
/// Furthest the card's rate may stray from 48 kHz, in parts per million.
pub const MAX_PPM: f64 = 1_000.0;
/// A target whose heartbeat is older than this many seconds is ignored.
pub const STALE_TICKS_SECS: f64 = 0.5;
/// Most the rate in force may change from one zero period to the next, in
/// ppm: about 59 ppm per second.
pub const SLEW_PPM: f64 = 20.0;
/// Most the rate may run away from the target's ratio to remove a phase
/// error, in ppm.
pub const MAX_CORRECTION_PPM: f64 = 100.0;
/// Most periods [`CardClock::advance`] works out one at a time; the older
/// periods of a longer gap run at the rate in force.
pub const MAX_STEPS: u64 = 64;

/// Time over which the frame error against the target is removed, once the
/// other limits on the correction allow.
const CORRECTION_SECS: f64 = 1.0;
/// Most a heartbeat may lie ahead of the reader's host clock and still count,
/// in seconds: the owner's and the reader's clocks, read in close order.
pub const HEARTBEAT_AHEAD_SECS: f64 = 0.001;

/// True when a heartbeat stamped `beat` is no more than `max_age_secs` old
/// at `now_ticks`, and no more than [`HEARTBEAT_AHEAD_SECS`] in its future.
pub(crate) fn heartbeat_fresh(
    beat: u64,
    now_ticks: u64,
    ticks_per_second: f64,
    max_age_secs: f64,
) -> bool {
    if beat > now_ticks {
        ((beat - now_ticks) as f64) <= HEARTBEAT_AHEAD_SECS * ticks_per_second
    } else {
        ((now_ticks - beat) as f64) <= max_age_secs * ticks_per_second
    }
}

/// At `host_ticks` the card's frame count should be `frame`, running at
/// `ratio` times 48 kHz.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct ClockTarget {
    pub host_ticks: u64,
    pub frame: f64,
    pub ratio: f64,
}

/// A zero timestamp: the card was at `frame` at `host_ticks`, and each frame
/// until the next one lasts `ticks_per_frame` host ticks.
#[derive(Clone, Copy, PartialEq, Debug)]
#[repr(C)]
pub struct CardTime {
    pub host_ticks: u64,
    pub frame: u64,
    pub ticks_per_frame: f64,
}

impl CardTime {
    /// The card's frame count at `host_ticks` on this timestamp's line.
    pub fn frame_at(&self, host_ticks: u64) -> f64 {
        let dt = host_ticks.wrapping_sub(self.host_ticks) as i64 as f64;
        self.frame as f64 + dt / self.ticks_per_frame
    }
}

/// The card's frame count. Plain data; the plug-in keeps one. `repr(C)`
/// so that a C caller (the Windows driver) can hold one in storage of
/// the right size.
#[repr(C)]
pub struct CardClock {
    ticks_per_second: f64,
    /// The latest zero timestamp, in host ticks: `host` plus `host_frac`.
    host: u64,
    host_frac: f64,
    frame: u64,
    /// Multiple of 48 kHz in force since the latest zero timestamp.
    rate: f64,
}

impl CardClock {
    /// A clock at frame 0 at `now_ticks`, running at 48 kHz.
    pub fn new(now_ticks: u64, ticks_per_second: f64) -> Self {
        debug_assert!(ticks_per_second.is_finite() && ticks_per_second > 0.0);
        CardClock {
            ticks_per_second,
            host: now_ticks,
            host_frac: 0.0,
            frame: 0,
            rate: 1.0,
        }
    }

    fn ticks_per_frame(&self) -> f64 {
        self.ticks_per_second / (SAMPLE_RATE as f64 * self.rate)
    }

    /// Steps over every whole period that ended at or before `now_ticks` and
    /// returns the latest zero timestamp at or before `now_ticks`.
    ///
    /// Cadence: the periods are stepped one at a time, each at the rate in
    /// force during it, and at each boundary the next period's rate is
    /// picked from `target` (moved at most [`SLEW_PPM`]), exactly as if
    /// `advance` had been called once in every period. So the loop behaves
    /// the same however often Core Audio asks, for gaps of up to
    /// [`MAX_STEPS`] periods: the result is identical, period for period.
    /// To stay bounded on the real-time thread, a longer gap has its oldest
    /// periods (all but the last `MAX_STEPS`) stepped in one go at the rate
    /// in force, as an idle card would run, and only the rest one at a time.
    /// At most about `2 * MAX_STEPS` iterations of float arithmetic however
    /// long since the last call.
    pub fn advance(&mut self, now_ticks: u64, target: Option<ClockTarget>) -> CardTime {
        let n = self.periods_by(now_ticks);
        if n > MAX_STEPS {
            self.step(n - MAX_STEPS);
        }
        // About MAX_STEPS are left; a rising rate can fit one or two more.
        for _ in 0..2 * MAX_STEPS {
            if self.periods_by(now_ticks) == 0 {
                break;
            }
            self.step(1);
            self.rate = self.next_rate(target);
        }
        CardTime {
            host_ticks: self.host,
            frame: self.frame,
            ticks_per_frame: self.ticks_per_frame(),
        }
    }

    /// Whole periods, at the rate in force, from the latest zero timestamp
    /// to `now_ticks`, never so many that the zero timestamp after them
    /// would fall after `now_ticks`.
    fn periods_by(&self, now_ticks: u64) -> u64 {
        if now_ticks <= self.host {
            return 0;
        }
        let period = ZERO_PERIOD as f64 * self.ticks_per_frame();
        let since = (now_ticks - self.host) as f64 - self.host_frac;
        let mut n = floor(since / period).max(0.0) as u64;
        // Rounding must not put the zero timestamp after now.
        while n > 0
            && self
                .host
                .saturating_add((n as f64 * period + self.host_frac) as u64)
                > now_ticks
        {
            n -= 1;
        }
        n
    }

    /// Moves the zero timestamp `n` periods on at the rate in force.
    fn step(&mut self, n: u64) {
        let period = ZERO_PERIOD as f64 * self.ticks_per_frame();
        let span = n as f64 * period + self.host_frac;
        let whole = floor(span);
        self.host += whole as u64;
        self.host_frac = span - whole;
        self.frame += n * ZERO_PERIOD as u64;
    }

    /// The rate for the period starting at the current zero timestamp: the
    /// rate in force moved at most `SLEW_PPM` toward the one wanted.
    fn next_rate(&self, target: Option<ClockTarget>) -> f64 {
        let max = MAX_PPM * 1e-6;
        let slew = SLEW_PPM * 1e-6;
        let want = match target {
            Some(t) => {
                let dt = (self.host as i128 - t.host_ticks as i128) as f64 + self.host_frac;
                let line = t.frame + dt * t.ratio * SAMPLE_RATE as f64 / self.ticks_per_second;
                t.ratio + correction(line - self.frame as f64)
            }
            None => 1.0,
        };
        if want.is_nan() {
            return self.rate;
        }
        let want = want.clamp(1.0 - max, 1.0 + max);
        if (want - self.rate).abs() <= slew {
            want
        } else {
            self.rate + slew.copysign(want - self.rate)
        }
    }
}

/// The offset from the target's ratio that works off a frame error of
/// `error` (positive: the card is behind the line), for a rate in force for
/// one period. NaN for a NaN error.
fn correction(error: f64) -> f64 {
    if error.is_nan() {
        return f64::NAN;
    }
    let s = SLEW_PPM * 1e-6;
    let e = error.abs();
    let over_time = e / (SAMPLE_RATE as f64 * CORRECTION_SECS);
    // The brake: the largest u whose staircase down to 0 gains no more than
    // e, from ZERO_PERIOD * (u * (u + s) / (2 s) + s / 8) >= the staircase's
    // gain (see the module notes). An offset of one step or less can always
    // be dropped in the next period, so the brake never asks for less than s.
    let room = (e / ZERO_PERIOD as f64 - s / 8.0).max(0.0);
    let brake = ((-s + sqrt(s * s + 8.0 * s * room)) / 2.0).max(s);
    over_time
        .min(brake)
        .min(MAX_CORRECTION_PPM * 1e-6)
        .copysign(error)
}

/// `f64::floor`; through `libm` without the standard library. Both are
/// exact (a test checks the clock's golden vectors under both).
#[cfg(feature = "std")]
fn floor(x: f64) -> f64 {
    x.floor()
}
#[cfg(all(not(feature = "std"), feature = "libm"))]
fn floor(x: f64) -> f64 {
    libm::floor(x)
}

/// `f64::sqrt`; through `libm` without the standard library. Both are
/// correctly rounded (IEEE 754), so they agree bit for bit.
#[cfg(feature = "std")]
fn sqrt(x: f64) -> f64 {
    x.sqrt()
}
#[cfg(all(not(feature = "std"), feature = "libm"))]
fn sqrt(x: f64) -> f64 {
    libm::sqrt(x)
}

/// Seqlock read attempts before a reader on the real-time thread gives up.
const RT_TRIES: u32 = 4;
/// Seqlock read attempts for `card_time`, which no real-time thread calls.
const TRIES: u32 = 1 << 16;

impl Region {
    /// Owner side: publishes the target line, and with it the heartbeat at
    /// `now_ticks`. Call it at least every few hundred milliseconds. Only the
    /// owning program calls this, from one thread.
    pub fn publish_target(&self, t: ClockTarget, now_ticks: u64) {
        let h = self.header();
        let gen = self.generation();
        let s = h.target_seq.load(Ordering::Relaxed);
        h.target_seq.store(s.wrapping_add(1) | 1, Ordering::Relaxed);
        fence(Ordering::Release);
        h.target_gen.store(gen, Ordering::Relaxed);
        h.target_host.store(t.host_ticks, Ordering::Relaxed);
        h.target_frame.store(t.frame.to_bits(), Ordering::Relaxed);
        h.target_ratio.store(t.ratio.to_bits(), Ordering::Relaxed);
        h.heartbeat.store(now_ticks, Ordering::Relaxed);
        h.target_seq
            .store((s | 1).wrapping_add(1), Ordering::Release);
    }

    /// Unsets the target, as if never published: a generation that never
    /// matches. Only the owner (or whoever just took the card from it) calls
    /// this, as the target's one writer.
    #[cfg(feature = "std")]
    pub(crate) fn clear_target(&self) {
        let h = self.header();
        let s = h.target_seq.load(Ordering::Relaxed);
        h.target_seq.store(s.wrapping_add(1) | 1, Ordering::Relaxed);
        fence(Ordering::Release);
        h.target_gen.store(0, Ordering::Relaxed);
        h.target_seq
            .store((s | 1).wrapping_add(1), Ordering::Release);
    }

    /// Host time of the owner's latest heartbeat: the last `publish_target`
    /// or fresh claim. 0 after init.
    #[cfg(feature = "std")]
    pub(crate) fn heartbeat(&self) -> u64 {
        self.header().heartbeat.load(Ordering::Acquire)
    }

    /// Stamps the heartbeat without publishing a target (a fresh claim).
    #[cfg(feature = "std")]
    pub(crate) fn set_heartbeat(&self, now_ticks: u64) {
        self.header().heartbeat.store(now_ticks, Ordering::Release);
    }

    /// Plug-in side: the owner's target, or None if it was never published
    /// in this generation, its heartbeat is more than `STALE_TICKS_SECS` old
    /// or more than `HEARTBEAT_AHEAD_SECS` in the future, or the owner is in
    /// the middle of writing it.
    pub fn target(&self, now_ticks: u64, ticks_per_second: f64) -> Option<ClockTarget> {
        self.target_for(self.generation(), now_ticks, ticks_per_second)
    }

    /// [`Region::target`] for a reader that keeps the generation itself
    /// (the Windows driver: it never reads back what it wrote). Each shared
    /// field is loaded once per try. Never panics.
    pub(crate) fn target_for(
        &self,
        gen: u32,
        now_ticks: u64,
        ticks_per_second: f64,
    ) -> Option<ClockTarget> {
        let h = self.header();
        for _ in 0..RT_TRIES {
            let before = h.target_seq.load(Ordering::Acquire);
            if before % 2 == 1 {
                core::hint::spin_loop();
                continue;
            }
            let target_gen = h.target_gen.load(Ordering::Relaxed);
            let t = ClockTarget {
                host_ticks: h.target_host.load(Ordering::Relaxed),
                frame: f64::from_bits(h.target_frame.load(Ordering::Relaxed)),
                ratio: f64::from_bits(h.target_ratio.load(Ordering::Relaxed)),
            };
            let beat = h.heartbeat.load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            if h.target_seq.load(Ordering::Relaxed) != before {
                continue;
            }
            let fresh = heartbeat_fresh(beat, now_ticks, ticks_per_second, STALE_TICKS_SECS);
            return (target_gen == gen && fresh).then_some(t);
        }
        None
    }

    /// Plug-in side: publishes the latest zero timestamp. Only the plug-in
    /// calls this, from one thread.
    pub fn publish_card_time(&self, t: CardTime) {
        let s = self.header().card_seq.load(Ordering::Relaxed);
        self.publish_card_time_seq(t, s);
    }

    /// Writes the card time under the seqlock whose current (even) value
    /// is `seq`, without reading it from the header; returns the next one.
    pub(crate) fn publish_card_time_seq(&self, t: CardTime, seq: u32) -> u32 {
        let h = self.header();
        h.card_seq.store(seq.wrapping_add(1) | 1, Ordering::Relaxed);
        fence(Ordering::Release);
        h.card_host.store(t.host_ticks, Ordering::Relaxed);
        h.card_frame.store(t.frame, Ordering::Relaxed);
        h.card_ticks_per_frame
            .store(t.ticks_per_frame.to_bits(), Ordering::Relaxed);
        let next = (seq | 1).wrapping_add(1);
        h.card_seq.store(next, Ordering::Release);
        next
    }

    /// For a real-time thread: the plug-in's latest zero timestamp, or None
    /// if the plug-in was in the middle of writing it on each of a few tries.
    pub fn card_time_rt(&self) -> Option<CardTime> {
        self.read_card_time(RT_TRIES)
    }

    /// The plug-in's latest zero timestamp. All zeros if none was published
    /// since init (or, after very many tries, if the plug-in stopped in the
    /// middle of writing one). Not for a real-time thread: see `card_time_rt`.
    pub fn card_time(&self) -> CardTime {
        self.read_card_time(TRIES).unwrap_or(CardTime {
            host_ticks: 0,
            frame: 0,
            ticks_per_frame: 0.0,
        })
    }

    fn read_card_time(&self, tries: u32) -> Option<CardTime> {
        let h = self.header();
        for _ in 0..tries {
            let before = h.card_seq.load(Ordering::Acquire);
            if before & 1 == 0 {
                let t = CardTime {
                    host_ticks: h.card_host.load(Ordering::Relaxed),
                    frame: h.card_frame.load(Ordering::Relaxed),
                    ticks_per_frame: f64::from_bits(h.card_ticks_per_frame.load(Ordering::Relaxed)),
                };
                fence(Ordering::Acquire);
                if h.card_seq.load(Ordering::Relaxed) == before {
                    return Some(t);
                }
            }
            core::hint::spin_loop();
        }
        None
    }

    /// Unsets the target and zeroes the card time. For init only.
    pub(crate) fn clear_clock(&self) {
        let h = self.header();
        for a in [&h.target_seq, &h.target_gen, &h.card_seq] {
            a.store(0, Ordering::Relaxed);
        }
        for a in [
            &h.target_host,
            &h.target_frame,
            &h.target_ratio,
            &h.heartbeat,
            &h.card_host,
            &h.card_frame,
            &h.card_ticks_per_frame,
        ] {
            a.store(0, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::test_support::Buf;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    const TPS: f64 = 24_000_000.0;
    /// Host ticks per nominal period: 16,384 frames of 500 ticks.
    const PERIOD: u64 = 8_192_000;
    const START: u64 = 1_000_000_007;

    fn secs(s: f64) -> u64 {
        (s * TPS) as u64
    }

    /// The rate of a timestamp's period, in ppm away from 48 kHz.
    fn ppm(t: &CardTime) -> f64 {
        (TPS / (SAMPLE_RATE as f64 * t.ticks_per_frame) - 1.0) * 1e6
    }

    fn line(t: &ClockTarget, host: u64) -> f64 {
        t.frame + (host as f64 - t.host_ticks as f64) * t.ratio * SAMPLE_RATE as f64 / TPS
    }

    #[test]
    fn free_runs_at_nominal() {
        let mut c = CardClock::new(START, TPS);
        let t = c.advance(START + secs(10.0), None);
        assert_eq!(t.frame, 475_136);
        assert_eq!(t.host_ticks, START + 29 * PERIOD);
        assert_eq!(t.ticks_per_frame, 500.0);
    }

    #[test]
    fn follows_ratio() {
        let mut c = CardClock::new(START, TPS);
        let target = ClockTarget {
            host_ticks: START,
            frame: 0.0,
            ratio: 1.001,
        };
        let at = |s: f64, c: &mut CardClock| {
            let now = START + secs(s);
            c.advance(now, Some(target)).frame_at(now)
        };
        let mut f50 = 0.0;
        for i in 1..=600 {
            let f = at(i as f64 * 0.1, &mut c);
            if i == 500 {
                f50 = f;
            }
            if i == 600 {
                let per_sec = (f - f50) / 10.0;
                assert!((per_sec - 48_048.0).abs() <= 0.048, "{per_sec}");
            }
        }
    }

    #[test]
    fn removes_phase_error_without_exceeding_limit() {
        // 480 frames is 10 ms. Before the slew limit the card closed it at
        // the 1,000 ppm limit in about 10 s; now the correction is held to
        // MAX_CORRECTION_PPM (100 ppm, 4.8 frames a second), about 100 s.
        let mut c = CardClock::new(START, TPS);
        let target = ClockTarget {
            host_ticks: START,
            frame: 480.0,
            ratio: 1.0,
        };
        let mut fastest = f64::MIN;
        for i in 1..=1_500 {
            let now = START + secs(i as f64 * 0.1);
            let t = c.advance(now, Some(target));
            fastest = fastest.max(ppm(&t));
            let err = line(&target, now) - t.frame_at(now);
            if i == 500 {
                assert!(err > 200.0, "closed faster than the limit allows: {err}");
            }
            if i == 1_500 {
                assert!(err.abs() < 5.0, "{err}");
            }
        }
        assert!(fastest <= MAX_CORRECTION_PPM + 1e-6, "{fastest}");
        assert!(fastest >= MAX_CORRECTION_PPM - 1e-6, "{fastest}");
    }

    /// The host time just past the zero timestamp after `t`.
    fn next_period(t: &CardTime) -> u64 {
        // host_ticks drops the fraction of a tick, so step one tick past.
        t.host_ticks + (ZERO_PERIOD as f64 * t.ticks_per_frame).ceil() as u64 + 1
    }

    #[test]
    fn clamps_wild_ratio() {
        // Before the slew limit the clamp was reached in one period; now it
        // is reached in 50 periods of 20 ppm, and held.
        for (ratio, limit) in [(1.5, 1_000.0), (0.5, -1_000.0)] {
            let mut c = CardClock::new(START, TPS);
            let target = ClockTarget {
                host_ticks: START,
                frame: 0.0,
                ratio,
            };
            let mut t = c.advance(START, Some(target));
            let mut seen = Vec::new();
            for _ in 0..60 {
                t = c.advance(next_period(&t), Some(target));
                seen.push(ppm(&t));
            }
            for (k, p) in seen.iter().enumerate() {
                let want = (SLEW_PPM * (k + 1) as f64).min(1_000.0).copysign(limit);
                assert!(
                    (p - want).abs() < 1e-6,
                    "{ratio}, period {k}: {p} ppm, want {want}"
                );
            }
            assert_eq!(
                t.ticks_per_frame,
                TPS / (SAMPLE_RATE as f64 * (1.0 + limit * 1e-6)),
                "{ratio}"
            );
        }
    }

    #[test]
    fn bad_targets_hold_the_rate_or_ramp_to_the_clamp() {
        let mut c = CardClock::new(START, TPS);
        let mut t = c.advance(START, None);
        let step = |c: &mut CardClock, t: &mut CardTime, ratio: f64, frame: f64| {
            let target = ClockTarget {
                host_ticks: t.host_ticks,
                frame,
                ratio,
            };
            *t = c.advance(next_period(t), Some(target));
            ppm(t)
        };
        for _ in 0..5 {
            step(&mut c, &mut t, 1.5, 0.0);
        }
        assert!((ppm(&t) - 100.0).abs() < 1e-6);
        // NaN anywhere: the rate in force is kept.
        for (ratio, frame) in [(f64::NAN, 0.0), (1.0, f64::NAN), (f64::INFINITY, f64::NAN)] {
            let p = step(&mut c, &mut t, ratio, frame);
            assert!((p - 100.0).abs() < 1e-6, "{ratio} {frame}: {p}");
        }
        // Infinite ratios: a ramp to the clamp, no faster.
        let mut last = ppm(&t);
        for _ in 0..50 {
            let p = step(&mut c, &mut t, f64::INFINITY, 0.0);
            assert!(
                p >= last && p - last <= SLEW_PPM + 1e-6 && p <= MAX_PPM + 1e-6,
                "{last} to {p}"
            );
            last = p;
        }
        assert!((last - MAX_PPM).abs() < 1e-6);
        for _ in 0..100 {
            let p = step(&mut c, &mut t, f64::NEG_INFINITY, 0.0);
            assert!(
                p <= last && last - p <= SLEW_PPM + 1e-6 && p >= -MAX_PPM - 1e-6,
                "{last} to {p}"
            );
            last = p;
        }
        assert!((last + MAX_PPM).abs() < 1e-6);
    }

    #[test]
    fn eases_home_when_target_goes() {
        // Before the slew limit the rate eased home at 50 ppm a period; now
        // at SLEW_PPM, the same limit as on the way out.
        let mut c = CardClock::new(START, TPS);
        let target = ClockTarget {
            host_ticks: START,
            frame: 0.0,
            ratio: 1.5,
        };
        let mut t = c.advance(START, Some(target));
        for _ in 0..60 {
            t = c.advance(next_period(&t), Some(target));
        }
        assert!((ppm(&t) - 1_000.0).abs() < 1e-6);
        let mut seen = Vec::new();
        for _ in 0..55 {
            t = c.advance(next_period(&t), None);
            seen.push(ppm(&t));
        }
        for (k, p) in seen.iter().enumerate() {
            let want = (1_000.0 - SLEW_PPM * (k + 1) as f64).max(0.0);
            assert!((p - want).abs() < 1e-6, "period {k}: {p} ppm, want {want}");
        }
        assert_eq!(t.ticks_per_frame, 500.0);
    }

    #[test]
    fn idle_gap_is_constant_time_and_continuous() {
        let mut c = CardClock::new(START, TPS);
        let a = c.advance(START + 1_000, None);
        let now = START + secs(3_600.0);
        let b = c.advance(now, None);
        assert_eq!(b.frame % ZERO_PERIOD as u64, 0);
        assert!(b.frame > a.frame);
        assert!(
            (b.frame_at(now) - 3_600.0 * 48_000.0).abs() <= 1.0,
            "{}",
            b.frame_at(now)
        );
    }

    #[test]
    fn never_goes_backwards() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut c = CardClock::new(START, TPS);
        let mut now = START;
        let mut last = c.advance(now, None);
        for _ in 0..10_000 {
            now += rnd() % secs(2.0);
            let target = match rnd() % 4 {
                0 => None,
                k => Some(ClockTarget {
                    host_ticks: now.saturating_sub(rnd() % secs(5.0)),
                    frame: last.frame_at(now) + (rnd() % 200_000) as f64 - 100_000.0,
                    ratio: match k {
                        1 => 1.0 + ((rnd() % 4_001) as f64 - 2_000.0) * 1e-6,
                        2 => (rnd() % 3) as f64,
                        _ => [f64::NAN, f64::INFINITY, -1.0][(rnd() % 3) as usize],
                    },
                }),
            };
            let t = c.advance(now, target);
            assert!(t.frame >= last.frame && t.host_ticks >= last.host_ticks);
            assert!(t.host_ticks <= now);
            assert!(t.ticks_per_frame.is_finite() && t.ticks_per_frame > 0.0);
            last = t;
        }
    }

    fn region() -> (Buf, Region) {
        let b = Buf::new();
        let r = unsafe { Region::init(b.0, 2, 2, 1) };
        (b, r)
    }

    #[test]
    fn stale_heartbeat_hides_target() {
        let (_b, r) = region();
        let t = ClockTarget {
            host_ticks: START - 5,
            frame: 12.5,
            ratio: 1.0001,
        };
        r.publish_target(t, START);
        assert_eq!(r.target(START + secs(0.4), TPS), Some(t));
        assert_eq!(r.target(START + secs(0.6), TPS), None);
    }

    #[test]
    fn heartbeat_from_the_future_hides_target() {
        let (_b, r) = region();
        let t = ClockTarget {
            host_ticks: START,
            frame: 0.0,
            ratio: 1.0001,
        };
        // Stamped 10 s ahead of the plug-in's clock: stale, now and later.
        r.publish_target(t, START + secs(10.0));
        assert_eq!(r.target(START, TPS), None);
        assert_eq!(r.target(START + secs(5.0), TPS), None);
        // Two clocks read in close order: up to a millisecond ahead counts.
        r.publish_target(t, START + secs(0.000_9));
        assert_eq!(r.target(START, TPS), Some(t));
        r.publish_target(t, START + secs(0.001_1));
        assert_eq!(r.target(START, TPS), None);
    }

    #[test]
    fn target_unset_after_init_and_reconfigure() {
        let b = Buf::new();
        let r = unsafe { Region::init(b.0, 2, 2, 1) };
        assert_eq!(r.target(10, TPS), None);
        let t = ClockTarget {
            host_ticks: 0,
            frame: 0.0,
            ratio: 1.0,
        };
        r.publish_target(t, 10);
        assert_eq!(r.target(10, TPS), Some(t));
        r.reconfigure(4, 4);
        assert_eq!(r.target(10, TPS), None);
        r.publish_target(t, 10);
        assert_eq!(r.target(10, TPS), Some(t));
        // A fresh init over an old region unsets it too.
        let r = unsafe { Region::init(b.0, 2, 2, 2) };
        assert_eq!(r.target(10, TPS), None);
    }

    #[test]
    fn real_time_card_time_gives_up_while_written() {
        let (_b, r) = region();
        let t = CardTime {
            host_ticks: 77,
            frame: 16_384,
            ticks_per_frame: 499.75,
        };
        r.publish_card_time(t);
        assert_eq!(r.card_time_rt(), Some(t));
        // The plug-in stopped between its two stores.
        let h = r.header();
        let s = h.card_seq.load(Ordering::Relaxed);
        h.card_seq.store(s | 1, Ordering::Relaxed);
        assert_eq!(r.card_time_rt(), None);
        h.card_seq.store((s | 1) + 1, Ordering::Relaxed);
        assert_eq!(r.card_time_rt(), Some(t));
    }

    #[test]
    fn card_time_survives_reconfigure_not_init() {
        let b = Buf::new();
        let r = unsafe { Region::init(b.0, 2, 2, 1) };
        let zero = CardTime {
            host_ticks: 0,
            frame: 0,
            ticks_per_frame: 0.0,
        };
        assert_eq!(r.card_time(), zero);
        let t = CardTime {
            host_ticks: 77,
            frame: 16_384,
            ticks_per_frame: 499.75,
        };
        r.publish_card_time(t);
        assert_eq!(r.card_time(), t);
        r.reconfigure(8, 2);
        assert_eq!(r.card_time(), t);
        let r = unsafe { Region::init(b.0, 2, 2, 2) };
        assert_eq!(r.card_time(), zero);
    }

    #[test]
    fn readers_never_see_half_an_update() {
        let (_b, r) = region();
        let stop = Arc::new(AtomicBool::new(false));
        let writer = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut i = 1u64;
                while !stop.load(Ordering::Relaxed) {
                    let x = i as f64;
                    r.publish_target(
                        ClockTarget {
                            host_ticks: i,
                            frame: x,
                            ratio: -x,
                        },
                        i,
                    );
                    r.publish_card_time(CardTime {
                        host_ticks: i,
                        frame: i,
                        ticks_per_frame: x,
                    });
                    i += 1;
                }
            })
        };
        let mut seen = 0u64;
        while seen < 100_000 {
            let c = r.card_time();
            assert_eq!(c.frame, c.host_ticks);
            assert_eq!(c.ticks_per_frame, c.host_ticks as f64);
            // The writer's heartbeat is behind the card time just read, so
            // the target is fresh at that host time.
            if let Some(t) = r.target(c.host_ticks, TPS) {
                assert_eq!(t.frame, t.host_ticks as f64);
                assert_eq!(t.ratio, -(t.host_ticks as f64));
                seen += 1;
            }
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
    }

    // ---- the slew limit, by simulation ------------------------------------

    /// Host ticks in a millisecond.
    const MS: u64 = 24_000;

    /// A simulated card and owner. Every millisecond the owner picks its
    /// target, seeing the card time the plug-in last published; half a
    /// millisecond later the plug-in is asked for a zero timestamp, as Core
    /// Audio asks many times a period.
    struct Sim {
        clock: CardClock,
        now: u64,
        card: CardTime,
        /// The rate of each zero period so far, in ppm, oldest first.
        rates: Vec<f64>,
    }

    impl Sim {
        fn new() -> Sim {
            let mut clock = CardClock::new(START, TPS);
            let card = clock.advance(START, None);
            Sim {
                clock,
                now: START,
                card,
                rates: vec![ppm(&card)],
            }
        }

        /// Runs `ms` milliseconds. `look` sees the host time and the
        /// card's frame error against `owner`'s target (0 without one).
        fn run(
            &mut self,
            ms: u64,
            owner: impl FnMut(u64, &CardTime) -> Option<ClockTarget>,
            mut look: impl FnMut(u64, f64),
        ) {
            self.run_sparse(ms, 1, owner, |at, e, _| look(at, e));
        }

        /// As `run`, but the plug-in is asked only every `every`
        /// milliseconds (never, if `every` exceeds `ms`), and `look`, which
        /// also sees the new rate in ppm, only when it is asked. Between
        /// asks the card's timeline is not yet decided: the plug-in steps
        /// the periods since the last ask when asked (see `advance`).
        fn run_sparse(
            &mut self,
            ms: u64,
            every: u64,
            mut owner: impl FnMut(u64, &CardTime) -> Option<ClockTarget>,
            mut look: impl FnMut(u64, f64, f64),
        ) {
            for k in 1..=ms {
                self.now += MS;
                let target = owner(self.now, &self.card);
                let at = self.now + MS / 2;
                if k % every != 0 {
                    continue;
                }
                let t = self.clock.advance(at, target);
                // The frame count never jumps: after k periods each zero
                // timestamp lies on the line of the one before to within the
                // tick it drops, plus what the rate's changes within the gap
                // moved it (nothing for k = 1); and the rate changed at most
                // SLEW_PPM a period.
                let k = (t.frame - self.card.frame) / ZERO_PERIOD as u64;
                let moved =
                    ZERO_PERIOD as f64 * SLEW_PPM * 1e-6 * (k * k.saturating_sub(1)) as f64 / 2.0;
                let drift = self.card.frame_at(t.host_ticks) - t.frame as f64;
                assert!(
                    drift.abs() <= moved + 2.0 / t.ticks_per_frame.min(self.card.ticks_per_frame),
                    "jumped {drift} frames over {k} periods"
                );
                let change = (ppm(&t) - ppm(&self.card)).abs();
                assert!(
                    change <= k as f64 * SLEW_PPM + 1e-9,
                    "{change} ppm over {k} periods"
                );
                assert!(t.host_ticks <= at, "zero timestamp after now");
                if t.host_ticks != self.card.host_ticks {
                    self.rates.push(ppm(&t));
                }
                self.card = t;
                look(
                    at,
                    target.map_or(0.0, |g| line(&g, at) - t.frame_at(at)),
                    ppm(&t),
                );
            }
        }
    }

    /// The owner of `Card::publish_clock`: a line through the card's
    /// current frame at `ratio`, drawn afresh each time.
    fn re_anchored(ratio: f64) -> impl FnMut(u64, &CardTime) -> Option<ClockTarget> {
        move |now, card| {
            Some(ClockTarget {
                host_ticks: now,
                frame: card.frame_at(now),
                ratio,
            })
        }
    }

    fn assert_slew(rates: &[f64]) {
        for (k, w) in rates.windows(2).enumerate() {
            let step = (w[1] - w[0]).abs();
            assert!(
                step <= SLEW_PPM + 1e-9,
                "period {k}: {} to {} ppm",
                w[0],
                w[1]
            );
        }
    }

    /// How often `x` swings from above `band` to below `-band` or back.
    /// The band keeps out the dither of whole host ticks: a zero timestamp
    /// carries whole ticks, 1/500 of a frame here, so an error that has
    /// settled wanders by a few thousandths of a frame either side of zero.
    fn sign_changes(x: &[f64], band: f64) -> usize {
        let signs: Vec<bool> = x
            .iter()
            .filter(|v| v.abs() > band)
            .map(|v| *v > 0.0)
            .collect();
        signs.windows(2).filter(|w| w[0] != w[1]).count()
    }

    /// Frames of error, and ppm of rate, within which a settled card
    /// dithers on whole host ticks (see `sign_changes`).
    const FRAME_DITHER: f64 = 0.01;
    const PPM_DITHER: f64 = 0.01;

    #[test]
    fn re_anchored_target_is_reached_by_a_ramp() {
        let mut s = Sim::new();
        s.run(40_000, re_anchored(1.0005), |_, _| {});
        let r = &s.rates;
        assert_slew(r);
        // The owner draws its line from the card time it read, whose host
        // time is cut to whole ticks: the line sits up to 1/500 of a frame
        // ahead, and the card runs a few thousandths of a ppm fast to keep
        // on it. That dither is all the overshoot and all the fall allowed.
        for (k, w) in r.windows(2).enumerate() {
            assert!(
                w[1] >= w[0] - PPM_DITHER,
                "period {k}: fell from {} to {} ppm",
                w[0],
                w[1]
            );
        }
        let top = r.iter().cloned().fold(f64::MIN, f64::max);
        assert!(top <= 500.0 + PPM_DITHER, "went past the target: {top} ppm");
        let reached = r
            .iter()
            .position(|p| *p >= 499.0)
            .expect("never reached +499 ppm");
        assert!(reached <= 26, "took {reached} periods");
        for (k, p) in r[reached..].iter().enumerate() {
            assert!((p - 500.0).abs() <= 1.0, "period {}: {p} ppm", reached + k);
        }
    }

    #[test]
    fn fixed_line_is_reached_without_ringing() {
        let target = ClockTarget {
            host_ticks: START,
            frame: 0.0,
            ratio: 1.0005,
        };
        let mut s = Sim::new();
        let mut errors = Vec::new();
        s.run(180_000, |_, _| Some(target), |_, e| errors.push(e));
        let r = &s.rates;
        assert_slew(r);
        let top = r.iter().cloned().fold(f64::MIN, f64::max);
        assert!(top <= 500.0 + 150.0, "{top} ppm");
        let worst = errors.iter().cloned().fold(0.0, f64::max);
        assert!(worst > 50.0, "the ramp built up only {worst} frames");
        // Settled: every later error under a frame and every later rate
        // within 1 ppm, for at least the last 60 s of the run.
        let ms_settled = errors
            .iter()
            .rposition(|e| e.abs() >= 1.0)
            .map_or(0, |k| k + 1);
        let period_settled = r
            .iter()
            .rposition(|p| (p - 500.0).abs() > 1.0)
            .map_or(0, |k| k + 1);
        let periods_60s = (60.0 * SAMPLE_RATE as f64 / ZERO_PERIOD as f64) as usize;
        assert!(
            ms_settled <= errors.len() - 60_000,
            "error over a frame at {} s",
            ms_settled as f64 / 1e3
        );
        assert!(
            period_settled <= r.len() - periods_60s,
            "rate settled only at period {period_settled}"
        );
        assert!(
            errors.last().unwrap().abs() < FRAME_DITHER,
            "{}",
            errors.last().unwrap()
        );
        // No oscillation: the error never crosses zero, the rate crosses
        // the target's ratio once (on its way up) and never again.
        assert_eq!(sign_changes(&errors, FRAME_DITHER), 0);
        let off: Vec<f64> = r.iter().map(|p| p - 500.0).collect();
        assert_eq!(sign_changes(&off, PPM_DITHER), 1);
    }

    #[test]
    fn small_ratio_with_a_big_start_error_converges_without_ringing() {
        let target = ClockTarget {
            host_ticks: START,
            frame: 480.0,
            ratio: 1.000_005,
        };
        let mut s = Sim::new();
        let mut errors = Vec::new();
        s.run(300_000, |_, _| Some(target), |_, e| errors.push(e));
        assert_slew(&s.rates);
        assert!(
            sign_changes(&errors, FRAME_DITHER) <= 1,
            "{}",
            sign_changes(&errors, FRAME_DITHER)
        );
        let last = *errors.last().unwrap();
        assert!(last.abs() < FRAME_DITHER, "{last}");
        let top = s.rates.iter().cloned().fold(f64::MIN, f64::max);
        assert!(top <= 5.0 + MAX_CORRECTION_PPM + 1e-6, "{top}");
    }

    #[test]
    fn removed_target_ramps_down_to_nominal() {
        let mut s = Sim::new();
        s.run(30_000, re_anchored(1.0005), |_, _| {});
        assert!((s.rates.last().unwrap() - 500.0).abs() < PPM_DITHER);
        let from = s.rates.len() - 1;
        s.run(30_000, |_, _| None, |_, _| {});
        let r = &s.rates[from..];
        assert_slew(r);
        for (k, w) in r.windows(2).enumerate() {
            assert!(
                w[1] <= w[0] + 1e-9,
                "period {k}: rose from {} to {} ppm",
                w[0],
                w[1]
            );
        }
        // Exactly 48 kHz at the end, and never below on the way.
        assert_eq!(s.card.ticks_per_frame, 500.0);
        let ticks_per_frame = |p: f64| TPS / (SAMPLE_RATE as f64 * (1.0 + p * 1e-6));
        assert!(
            r.iter().all(|p| ticks_per_frame(*p) <= 500.0 + 1e-9),
            "{r:?}"
        );
        assert!(r.len() >= 26, "{} periods", r.len());
    }

    // ---- the slew limit when advances are sparse --------------------------

    /// Milliseconds in a zero period.
    const PERIOD_MS: f64 = ZERO_PERIOD as f64 * 1e3 / SAMPLE_RATE as f64;

    /// A zero timestamp's host time, its frame error and its rate in ppm.
    type Sample = (u64, f64, f64);

    /// Checks a run on a fixed +500 ppm line, from the zero timestamps the
    /// plug-in returned: the error swung sign at most twice, and it settled
    /// (under a frame, within 1 ppm) and stayed so for at least the last
    /// 60 s. (`Sim` checks the rate limit at every advance.) Returns the
    /// second it settled at.
    fn assert_settles(what: &str, samples: &[Sample]) -> f64 {
        let errors: Vec<f64> = samples.iter().map(|s| s.1).collect();
        let swings = sign_changes(&errors, FRAME_DITHER);
        assert!(swings <= 2, "{what}: the error changed sign {swings} times");
        let k = samples
            .iter()
            .rposition(|(_, e, p)| e.abs() >= 1.0 || (p - 500.0).abs() > 1.0)
            .map_or(0, |k| k + 1);
        assert!(k < samples.len(), "{what}: never settled");
        let secs = |at: u64| (at - START) as f64 / TPS;
        let (settled, end) = (secs(samples[k].0), secs(samples.last().unwrap().0));
        assert!(
            end - settled >= 60.0,
            "{what}: settled at {settled} s, the run ends at {end} s"
        );
        settled
    }

    #[test]
    fn fixed_line_settles_however_sparse_the_advances() {
        let target = ClockTarget {
            host_ticks: START,
            frame: 0.0,
            ratio: 1.0005,
        };
        for periods in [2u64, 3, 5, 7, 10, 50] {
            let every = (periods as f64 * PERIOD_MS).round() as u64;
            // Stepped period by period, it settles as when asked every
            // period (about 40 s in), seen at the next advance.
            let ms = 180_000;
            let mut s = Sim::new();
            let mut samples = Vec::new();
            s.run_sparse(
                ms,
                every,
                |_, _| Some(target),
                |at, e, p| samples.push((at, e, p)),
            );
            assert_settles(&format!("every {periods} periods"), &samples);
        }
    }

    #[test]
    fn idle_gap_in_a_settled_run_settles_again() {
        let target = ClockTarget {
            host_ticks: START,
            frame: 0.0,
            ratio: 1.0005,
        };
        // Up to MAX_STEPS stepped one at a time; beyond, the oldest at the
        // rate in force.
        for periods in [2u64, 3, 5, 10, 20, 50, 64, 65, 200, 1_000] {
            let gap = (periods as f64 * PERIOD_MS).round() as u64;
            let mut s = Sim::new();
            let mut samples = Vec::new();
            let mut look = |at: u64, e: f64, p: f64| samples.push((at, e, p));
            s.run_sparse(90_000, 1, |_, _| Some(target), &mut look);
            s.run_sparse(gap, gap + 1, |_, _| Some(target), &mut look);
            s.run_sparse(90_000, 1, |_, _| Some(target), &mut look);
            assert_settles(&format!("gap of {periods} periods"), &samples);
        }
    }

    #[test]
    fn hours_between_advances_land_on_a_whole_period_before_now() {
        // An owner had the card at +500 ppm or so; then the next advance
        // comes ten hours later (the plug-in's thread held off that long).
        let target = ClockTarget {
            host_ticks: START,
            frame: 0.0,
            ratio: 1.0005,
        };
        let mut clock = CardClock::new(START, TPS);
        let mut t = clock.advance(START, Some(target));
        for _ in 0..30 {
            t = clock.advance(next_period(&t), Some(target));
        }
        let before = t;
        assert!(
            before.ticks_per_frame < 500.0 * (1.0 - 450e-6),
            "{before:?}"
        );
        let later = before.host_ticks + (10.0 * 3_600.0 * TPS) as u64;
        let after = clock.advance(later, None);
        // A whole period at or before now, the frames at most 1000 ppm
        // ahead of 48 kHz (the oldest periods at the rate in force), and
        // the rate home: the last MAX_STEPS periods each moved it 20 ppm.
        assert_eq!(after.frame % ZERO_PERIOD as u64, 0);
        assert!(
            after.host_ticks <= later && later - after.host_ticks < PERIOD,
            "{after:?}"
        );
        let frames = (after.frame - before.frame) as f64;
        let ideal = (after.host_ticks - before.host_ticks) as f64 / 500.0;
        assert!(
            frames >= ideal && frames <= ideal * (1.0 + 1e-3),
            "{frames} {ideal}"
        );
        assert_eq!(after.ticks_per_frame, 500.0);
        // An earlier host time moves nothing.
        assert_eq!(clock.advance(later - PERIOD * 10, None), after);
    }

    fn xorshift(mut seed: u64) -> impl FnMut() -> u64 {
        move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        }
    }

    #[test]
    fn advance_is_the_same_however_often_it_is_called() {
        let targets = [
            Some(ClockTarget {
                host_ticks: START,
                frame: 0.0,
                ratio: 1.0005,
            }),
            Some(ClockTarget {
                host_ticks: START,
                frame: 480.0,
                ratio: 1.000_005,
            }),
            Some(ClockTarget {
                host_ticks: START,
                frame: -300.0,
                ratio: 0.9995,
            }),
            None,
        ];
        for (i, target) in targets.into_iter().enumerate() {
            // One clock asked once a period...
            let mut each = CardClock::new(START, TPS);
            let mut t = each.advance(START, target);
            let mut every = vec![t];
            for _ in 0..3_000 {
                t = each.advance(next_period(&t), target);
                every.push(t);
            }
            // ...and one asked after random gaps of 1 to MAX_STEPS periods.
            let mut rnd = xorshift(0x2545_F491_4F6C_DD1D + i as u64);
            let mut gappy = CardClock::new(START, TPS);
            gappy.advance(START, target);
            let mut k = 0usize;
            loop {
                k += 1 + (rnd() % MAX_STEPS) as usize;
                if k >= every.len() {
                    break;
                }
                let want = every[k];
                // Anywhere in period k: before the next boundary.
                let now = want.host_ticks + rnd() % 8_000_000;
                assert!(now < every[k + 1].host_ticks);
                let got = gappy.advance(now, target);
                assert_eq!(got.frame, want.frame, "target {i}, period {k}");
                assert!(
                    got.host_ticks.abs_diff(want.host_ticks) <= 1,
                    "target {i}, period {k}: {got:?} {want:?}"
                );
                assert_eq!(
                    got.ticks_per_frame, want.ticks_per_frame,
                    "target {i}, period {k}"
                );
            }
        }
    }

    /// Runs `sim` on `target` for at least `ms`, the plug-in asked after
    /// each gap, in milliseconds, that `gap` gives.
    fn run_gaps(
        sim: &mut Sim,
        target: ClockTarget,
        ms: u64,
        mut gap: impl FnMut() -> u64,
    ) -> Vec<Sample> {
        let mut samples = Vec::new();
        let end = sim.now + ms * MS;
        while sim.now < end {
            let g = gap();
            sim.run_sparse(
                g,
                g,
                |_, _| Some(target),
                |at, e, p| samples.push((at, e, p)),
            );
        }
        samples
    }

    #[test]
    fn fixed_line_settles_with_alternating_and_random_cadences() {
        let target = ClockTarget {
            host_ticks: START,
            frame: 0.0,
            ratio: 1.0005,
        };
        let ms_of = |periods: u64| (periods as f64 * PERIOD_MS).round() as u64;
        for long in [10u64, 50] {
            let mut s = Sim::new();
            let mut short = false;
            let samples = run_gaps(&mut s, target, 300_000, || {
                short = !short;
                ms_of(if short { 1 } else { long })
            });
            assert_settles(&format!("1 then {long} periods"), &samples);
        }
        for most in [10u64, 50] {
            let mut s = Sim::new();
            let mut rnd = xorshift(0x9E37_79B9_7F4A_7C15 ^ most);
            let samples = run_gaps(&mut s, target, 300_000, || {
                ms_of(1 + rnd() % most) + rnd() % 300
            });
            assert_settles(&format!("random 1 to {most} periods"), &samples);
        }
    }
}
