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
//! picks the next period's rate: the target's ratio plus a correction that
//! removes the frame error against the line over about one second, the sum
//! held within 1 ± [`MAX_PPM`] ppm. A target whose ratio sits at that limit
//! leaves any phase error uncorrected, by design of the clamp. Without a target (never published, or the
//! owner's heartbeat older than [`STALE_TICKS_SECS`]) the rate eases back to
//! the machine's own clock by at most 50 ppm per period. The frame count never
//! jumps and never restarts.
//!
//! The shared region carries the target (written by the owner, with its
//! heartbeat) and the card time (written by the plug-in), each behind its own
//! sequence counter: odd while its one writer changes it. A reader that sees
//! the same even value before and after reading has a whole update.
//!
//! `CardClock::advance`, `Region::target`, `Region::publish_card_time` and
//! `Region::card_time_rt` run on the plug-in's real-time thread: nothing here
//! locks, allocates or makes a system call.

use std::sync::atomic::{fence, Ordering};

use crate::region::Region;
use crate::SAMPLE_RATE;

/// Frames between Core Audio zero timestamps.
pub const ZERO_PERIOD: u32 = 16_384;
/// Furthest the card's rate may stray from 48 kHz, in parts per million.
pub const MAX_PPM: f64 = 1_000.0;
/// A target whose heartbeat is older than this many seconds is ignored.
pub const STALE_TICKS_SECS: f64 = 0.5;

/// How far the rate moves back toward 1.0 per period without a target.
const EASE_PPM: f64 = 50.0;
/// Time over which the frame error against the target is removed.
const CORRECTION_SECS: f64 = 1.0;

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

/// The card's frame count. Plain data; the plug-in keeps one.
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

    /// Steps over every whole period that ended at or before `now_ticks`, at
    /// the rate in force, and picks the next period's rate from `target`.
    /// The 50 ppm ease toward 48 kHz (no target) happens once per advance that
    /// crosses a period boundary; an idle gap is stepped at the rate in force.
    /// Returns the latest zero timestamp at or before `now_ticks`. Constant
    /// time however long since the last call.
    pub fn advance(&mut self, now_ticks: u64, target: Option<ClockTarget>) -> CardTime {
        let period = ZERO_PERIOD as f64 * self.ticks_per_frame();
        if now_ticks > self.host {
            let since = (now_ticks - self.host) as f64 - self.host_frac;
            let mut n = (since / period).floor().max(0.0) as u64;
            // Rounding must not put the zero timestamp after now.
            while n > 0
                && self
                    .host
                    .saturating_add((n as f64 * period + self.host_frac) as u64)
                    > now_ticks
            {
                n -= 1;
            }
            if n > 0 {
                let span = n as f64 * period + self.host_frac;
                let whole = span.floor();
                self.host += whole as u64;
                self.host_frac = span - whole;
                self.frame += n * ZERO_PERIOD as u64;
                self.rate = self.next_rate(target);
            }
        }
        CardTime {
            host_ticks: self.host,
            frame: self.frame,
            ticks_per_frame: self.ticks_per_frame(),
        }
    }

    /// The rate for the period starting at the current zero timestamp.
    fn next_rate(&self, target: Option<ClockTarget>) -> f64 {
        let max = MAX_PPM * 1e-6;
        let rate = match target {
            Some(t) => {
                let dt = (self.host as i128 - t.host_ticks as i128) as f64 + self.host_frac;
                let want = t.frame + dt * t.ratio * SAMPLE_RATE as f64 / self.ticks_per_second;
                let error = want - self.frame as f64;
                t.ratio + error / (SAMPLE_RATE as f64 * CORRECTION_SECS)
            }
            None => {
                let step = EASE_PPM * 1e-6;
                let off = self.rate - 1.0;
                if off.abs() <= step {
                    1.0
                } else {
                    self.rate - step.copysign(off)
                }
            }
        };
        if rate.is_nan() {
            return self.rate;
        }
        rate.clamp(1.0 - max, 1.0 + max)
    }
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
    pub(crate) fn heartbeat(&self) -> u64 {
        self.header().heartbeat.load(Ordering::Acquire)
    }

    /// Stamps the heartbeat without publishing a target (a fresh claim).
    pub(crate) fn set_heartbeat(&self, now_ticks: u64) {
        self.header().heartbeat.store(now_ticks, Ordering::Release);
    }

    /// Plug-in side: the owner's target, or None if it was never published
    /// in this generation, its heartbeat is more than `STALE_TICKS_SECS` old,
    /// or the owner is in the middle of writing it.
    pub fn target(&self, now_ticks: u64, ticks_per_second: f64) -> Option<ClockTarget> {
        let h = self.header();
        for _ in 0..RT_TRIES {
            let before = h.target_seq.load(Ordering::Acquire);
            if before % 2 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let gen = h.target_gen.load(Ordering::Relaxed);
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
            let fresh =
                (now_ticks.saturating_sub(beat) as f64) <= STALE_TICKS_SECS * ticks_per_second;
            return (gen == self.generation() && fresh).then_some(t);
        }
        None
    }

    /// Plug-in side: publishes the latest zero timestamp. Only the plug-in
    /// calls this, from one thread.
    pub fn publish_card_time(&self, t: CardTime) {
        let h = self.header();
        let s = h.card_seq.load(Ordering::Relaxed);
        h.card_seq.store(s.wrapping_add(1) | 1, Ordering::Relaxed);
        fence(Ordering::Release);
        h.card_host.store(t.host_ticks, Ordering::Relaxed);
        h.card_frame.store(t.frame, Ordering::Relaxed);
        h.card_ticks_per_frame
            .store(t.ticks_per_frame.to_bits(), Ordering::Relaxed);
        h.card_seq.store((s | 1).wrapping_add(1), Ordering::Release);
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
            std::hint::spin_loop();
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
        // 480 frames is 10 ms. At the 1,000 ppm limit the card gains 48
        // frames a second, so it takes about 10 s to close; the brief's
        // "under 5 frames after 5 s" cannot hold within the limit.
        let mut c = CardClock::new(START, TPS);
        let target = ClockTarget {
            host_ticks: START,
            frame: 480.0,
            ratio: 1.0,
        };
        let mut fastest = f64::MIN;
        for i in 1..=150 {
            let now = START + secs(i as f64 * 0.1);
            let t = c.advance(now, Some(target));
            fastest = fastest.max(ppm(&t));
            let err = line(&target, now) - t.frame_at(now);
            if i == 50 {
                assert!(err > 200.0, "closed faster than the limit allows: {err}");
            }
            if i == 150 {
                assert!(err.abs() < 5.0, "{err}");
            }
        }
        assert!(fastest <= MAX_PPM + 1e-6, "{fastest}");
        assert!(fastest >= MAX_PPM - 1e-6, "{fastest}");
    }

    #[test]
    fn clamps_wild_ratio() {
        for (ratio, rate) in [(1.5, 1.001), (0.5, 0.999)] {
            let mut c = CardClock::new(START, TPS);
            let target = ClockTarget {
                host_ticks: START,
                frame: 0.0,
                ratio,
            };
            let t = c.advance(START + PERIOD + 1, Some(target));
            assert_eq!(
                t.ticks_per_frame,
                TPS / (SAMPLE_RATE as f64 * rate),
                "{ratio}"
            );
        }
    }

    #[test]
    fn eases_home_when_target_goes() {
        let mut c = CardClock::new(START, TPS);
        let target = ClockTarget {
            host_ticks: START,
            frame: 0.0,
            ratio: 1.5,
        };
        let mut t = c.advance(START + PERIOD, Some(target));
        assert!((ppm(&t) - 1_000.0).abs() < 1e-6);
        let mut seen = Vec::new();
        for _ in 0..25 {
            // host_ticks drops the fraction of a tick, so step one tick past.
            let next = t.host_ticks + (ZERO_PERIOD as f64 * t.ticks_per_frame).ceil() as u64 + 1;
            t = c.advance(next, None);
            seen.push(ppm(&t));
        }
        for (k, p) in seen.iter().enumerate() {
            let want = (950.0 - 50.0 * k as f64).max(0.0);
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
}
