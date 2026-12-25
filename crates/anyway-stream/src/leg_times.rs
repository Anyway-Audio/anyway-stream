// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! How far apart the paths of a stream sent twice (SMPTE ST 2022-7) bring
//! its packets, for the clock recovered from the packets themselves
//! ([`crate::stream_clock`]).
//!
//! That clock takes the sender's rate from when packets come. Given
//! whichever copy came first, it sees a path that fails, or comes back, as
//! a step in the arrivals as large as the paths are apart. A step under
//! 20 ms is not told from the sender's rate: with a short history it bent
//! the rate by up to 500 ppm for seconds. So the clock follows one leg, the
//! reference, whether its copies come first or not. How much later than the
//! reference every other leg brings the same stream is measured while both
//! do, and when the reference falls silent another takes its place, with
//! that difference taken off its arrivals: the clock sees no step.
//!
//! The difference is that of the earliest packets of a second (of 200 ms
//! at first), as the clock itself goes by the earliest: what a path adds
//! now and then does not count. The median of the last three is used.
//!
//! Plain values, a few additions a packet: no lock, no allocation, no clock.

use crate::merge::MAX_LEGS;

/// How long the legs are compared before each difference is taken, and
/// before the first.
const WINDOW_NS: i64 = 1_000_000_000;
const FIRST_WINDOW_NS: i64 = 200_000_000;
/// Fewer packets of a leg than this in a window say nothing of its path.
const LEAST_PACKETS: u32 = 10;
/// The largest difference taken off. A leg further away than this is
/// followed as one leg whose path changed is.
const MOST_NS: i64 = 200_000_000;
/// A packet this far from where the window's first put it is of another
/// timeline: the window begins again.
const JUMP_NS: i64 = 1_000_000_000;

/// How far past the class's bound a leg is measured to be and still counts
/// as within it: paths exactly that far apart, and their jitter.
const EDGE_NS: i64 = 1_000_000;

#[derive(Debug, Clone, Copy)]
struct LegTime {
    /// When its last packet came.
    last: Option<i64>,
    /// In the window: its earliest packet against the window's first, and
    /// how many it brought.
    least: i64,
    packets: u32,
    /// How much later than the clock's line it brings packets, by the last
    /// windows (the first `known`, newest overwriting oldest).
    recent: [i64; 3],
    known: u8,
    next: u8,
    /// Their median; as fixed when it became the reference.
    behind: Option<i64>,
}

impl LegTime {
    const NEW: LegTime = LegTime {
        last: None,
        least: i64::MAX,
        packets: 0,
        recent: [0; 3],
        known: 0,
        next: 0,
        behind: None,
    };

    fn measured(&mut self, behind: i64) {
        self.recent[self.next as usize] = behind;
        self.next = (self.next + 1) % 3;
        self.known = (self.known + 1).min(3);
        let [a, b, c] = self.recent;
        self.behind = Some(match self.known {
            1 => a,
            2 => a.max(b),
            _ => a.min(b).max(a.max(b).min(c)),
        });
    }
}

/// See the [module](self) documentation.
#[derive(Debug, Clone)]
pub(crate) struct LegTimes {
    rate: i64,
    /// The receiver class's bound on the difference between the paths.
    bound_ns: i64,
    legs: [LegTime; MAX_LEGS],
    reference: Option<usize>,
    /// The first packet of the window: when it came, and its timestamp.
    window: Option<(i64, u32)>,
}

impl LegTimes {
    pub(crate) fn new(sample_rate: u32, bound_ns: i64) -> Self {
        LegTimes {
            rate: i64::from(sample_rate.max(1)),
            bound_ns,
            legs: [LegTime::NEW; MAX_LEGS],
            reference: None,
            window: None,
        }
    }

    /// The sender started again: what was being measured is of the stream
    /// before. The paths, and what is known of them, are the same.
    pub(crate) fn restarted(&mut self) {
        self.window = None;
    }

    /// A packet of the stream, the first copy or a later one, that leg
    /// `leg` brought at `arrival_ns`; `silent_ns` is how long a leg may
    /// bring nothing before another takes its place. When the recovered
    /// clock is to hear of it: the time to give it as its arrival.
    pub(crate) fn packet(
        &mut self,
        leg: usize,
        arrival_ns: i64,
        timestamp: u32,
        silent_ns: i64,
    ) -> Option<i64> {
        if leg >= MAX_LEGS {
            return None;
        }
        self.compare(leg, arrival_ns, timestamp);
        let quiet =
            |last: Option<i64>| last.is_none_or(|last| arrival_ns.saturating_sub(last) > silent_ns);
        if self
            .reference
            .is_none_or(|r| r != leg && quiet(self.legs[r].last))
        {
            self.reference = Some(leg);
            // Never compared, or too far away: taken as it comes.
            let known = self.legs[leg].behind.filter(|b| b.abs() <= MOST_NS);
            self.legs[leg].behind = Some(known.unwrap_or(0));
        }
        self.legs[leg].last = Some(arrival_ns);
        let behind = self.legs[leg].behind.unwrap_or(0);
        (self.reference == Some(leg)).then(|| arrival_ns - behind)
    }

    /// What a player has to allow the paths, for packets that come up to
    /// `lateness_ns` behind the clock's line on the reference: that, with
    /// what is taken off the reference's arrivals, or the difference to the
    /// slowest leg within the class's bound, if more. So the delay covers
    /// the slower path before it is needed. One beyond the bound is not
    /// covered (it is said: `ReceiveEvent::LegTooLate`).
    pub(crate) fn allow_ns(&self, lateness_ns: i64) -> i64 {
        let own = self
            .reference
            .and_then(|r| self.legs[r].behind)
            .map_or(0, |b| b.max(0));
        self.legs
            .iter()
            .filter_map(|l| l.behind)
            .filter(|b| *b <= self.bound_ns + EDGE_NS)
            .fold(lateness_ns + own, i64::max)
    }

    /// Notes the packet in the window, and closes one that is over.
    fn compare(&mut self, leg: usize, arrival_ns: i64, timestamp: u32) {
        let against = |(from, first): (i64, u32)| {
            let frames = i64::from(timestamp.wrapping_sub(first) as i32);
            arrival_ns - from - (i128::from(frames) * 1_000_000_000 / i128::from(self.rate)) as i64
        };
        let mut offset = self.window.map(against);
        let length = match self.legs.iter().any(|l| l.known > 0) {
            true => WINDOW_NS,
            false => FIRST_WINDOW_NS,
        };
        let over = self
            .window
            .is_some_and(|(from, _)| arrival_ns.saturating_sub(from) >= length);
        if offset.is_some_and(|o| o.abs() > JUMP_NS) {
            offset = None;
        } else if over {
            self.close();
            offset = None;
        }
        let offset = offset.unwrap_or_else(|| {
            self.window = Some((arrival_ns, timestamp));
            for l in &mut self.legs {
                (l.least, l.packets) = (i64::MAX, 0);
            }
            0
        });
        let l = &mut self.legs[leg];
        l.least = l.least.min(offset);
        l.packets += 1;
    }

    fn close(&mut self) {
        let Some(reference) = self.reference else {
            return;
        };
        let r = self.legs[reference];
        let Some(line) = r
            .behind
            .filter(|_| r.packets >= LEAST_PACKETS)
            .map(|behind| r.least - behind)
        else {
            return;
        };
        for (n, l) in self.legs.iter_mut().enumerate() {
            if n != reference && l.packets >= LEAST_PACKETS {
                l.measured(l.least - line);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream_clock::{Heard, StreamClock};

    const SILENT: i64 = 50_000_000;
    const MS: i64 = 1_000_000;

    /// What the clock of a stream on two paths did.
    struct Ran {
        /// The furthest its rate was from the sender's, in ppm, and its
        /// line from where it stood after two seconds, in microseconds.
        ppm: f64,
        moved_us: i64,
        restarts: u32,
        /// The most a player was asked to allow, in milliseconds.
        allow_ms: f64,
    }

    /// 48 kHz in packets of `frames`, for `seconds`, from a sender 40 ppm
    /// fast: path 1, and path 2 `apart_ms` later, each packet up to 0.3 ms
    /// late. `away` says in which second which leg brings nothing.
    /// `by_leg`: through [`LegTimes`]; else the first copies, as before.
    fn run(
        apart_ms: i64,
        frames: i64,
        seconds: i64,
        by_leg: bool,
        away: impl Fn(i64, usize) -> bool,
    ) -> Ran {
        let mut random = 7u64;
        let mut jitter = || {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(11);
            (random >> 40) as i64 % 300_000
        };
        let mut arrivals = Vec::new();
        for k in 0..seconds * 48_000 / frames {
            let media = k * frames * 1_000_000_000 / 48_000;
            let sent = media - media / 25_000;
            for (leg, late) in [0, apart_ms * MS].into_iter().enumerate() {
                if !away(media / 1_000_000_000, leg) {
                    arrivals.push((sent + late + jitter(), leg, k));
                }
            }
        }
        arrivals.sort_unstable();
        let mut times = LegTimes::new(48_000, 10 * MS);
        let mut clock = StreamClock::new(48_000, false);
        let mut newest = -1;
        let mut ran = Ran {
            ppm: 0.0,
            moved_us: 0,
            restarts: 0,
            allow_ms: 0.0,
        };
        let mut stood = None;
        for (arrival, leg, k) in arrivals {
            // From near the wrap.
            let timestamp = (k * frames) as u32;
            let timestamp = timestamp.wrapping_sub(100_000);
            let first = k > newest;
            newest = newest.max(k);
            let given = match by_leg {
                true => times.packet(leg, arrival, timestamp, SILENT),
                false => first.then_some(arrival),
            };
            let Some(given) = given else { continue };
            clock.packet_heard(given, timestamp, Heard::default());
            let allow = times.allow_ns(clock.lateness_ns()) as f64 / 1e6;
            ran.allow_ms = ran.allow_ms.max(allow);
            if arrival > 2_000 * MS {
                let model = clock.model().unwrap();
                let media = k * frames * 1_000_000_000 / 48_000;
                let at = model.ptp_ns(media - media / 25_000) - media;
                let from = *stood.get_or_insert(at);
                ran.moved_us = ran.moved_us.max((at - from).abs() / 1_000);
                if clock.settled() && arrival > 7_000 * MS {
                    ran.ppm = ran.ppm.max((model.drift * 1e6 - 40.0).abs());
                }
            }
        }
        ran.restarts = clock.restarts();
        ran
    }

    /// Path 1 away from second 8 to 14, path 2 from 20 to 26.
    fn each_in_turn(second: i64, leg: usize) -> bool {
        match leg {
            0 => (8..14).contains(&second),
            _ => (20..26).contains(&second),
        }
    }

    #[test]
    fn a_path_lost_or_back_moves_neither_the_rate_nor_the_line() {
        for frames in [6, 48, 192] {
            for apart in [-10, -4, 0, 1, 4, 9, 10, 25, 50] {
                let ran = run(apart, frames, 34, true, each_in_turn);
                let said = format!(
                    "{frames} frames, {apart} ms: {:.0} ppm, {} us",
                    ran.ppm, ran.moved_us
                );
                assert!(ran.ppm < 100.0, "{said}");
                assert!(ran.moved_us < 700, "{said}");
                assert_eq!(ran.restarts, 0, "{said}");
            }
        }
        // The fault, as the first copies made it: as far as the rate goes.
        let before = run(9, 48, 34, false, each_in_turn);
        assert!(before.ppm > 400.0, "{} ppm", before.ppm);
    }

    #[test]
    fn the_slower_path_is_allowed_for_while_both_come_and_one_beyond_the_class_is_not() {
        let both = |apart| run(apart, 48, 4, true, |_, _| false).allow_ms;
        let nine = both(9);
        assert!((8.6..9.5).contains(&nine), "{nine} ms");
        let ten = both(10);
        assert!((9.6..10.5).contains(&ten), "{ten} ms");
        for apart in [0, 25] {
            let most = both(apart);
            assert!(most < 0.5, "{apart} ms apart: {most} ms");
        }
        // Once it is the one that brings the stream, it counts.
        let alone = run(25, 48, 14, true, |s, leg| leg == 0 && s >= 8).allow_ms;
        assert!((24.5..26.0).contains(&alone), "{alone} ms");
    }

    /// A stream on one path is given to the clock as it comes.
    #[test]
    fn one_leg_alone_is_passed_on_unchanged() {
        let mut times = LegTimes::new(48_000, 10 * MS);
        for k in 0..3_000i64 {
            let at = k * MS + k % 7;
            assert_eq!(times.packet(1, at, (k * 48) as u32, SILENT), Some(at));
        }
        assert_eq!(times.allow_ns(1_234), 1_234);
        assert_eq!(times.packet(MAX_LEGS, 0, 0, SILENT), None);
    }

    #[test]
    fn a_path_too_far_away_or_never_compared_is_taken_as_it_comes() {
        // 300 ms apart: more than is taken off.
        let mut times = LegTimes::new(48_000, 10 * MS);
        for k in 0..2_000i64 {
            times.packet(0, k * MS, (k * 48) as u32, SILENT);
            if k >= 300 {
                times.packet(1, k * MS, ((k - 300) * 48) as u32, SILENT);
            }
        }
        assert_eq!(times.legs[1].behind, Some(300 * MS));
        let at = 2_051 * MS;
        assert_eq!(times.packet(1, at, 1_751 * 48, SILENT), Some(at));
        // The second never heard before the first went.
        let mut times = LegTimes::new(48_000, 10 * MS);
        times.packet(0, 0, 0, SILENT);
        assert_eq!(times.packet(1, 50 * MS, 0, SILENT), None, "not yet silent");
        assert_eq!(times.packet(1, 51 * MS, 0, SILENT), Some(51 * MS));
    }

    /// A restart of the sender in the middle of a window, with timestamps
    /// 100 ms on: nothing false is learned from it.
    #[test]
    fn a_restart_teaches_nothing_false() {
        let mut times = LegTimes::new(48_000, 10 * MS);
        let feed = |times: &mut LegTimes, from: i64, to: i64, jump: i64| {
            for k in from..to {
                times.packet(0, k * MS, ((k + jump) * 48) as u32, SILENT);
                times.packet(1, (k + 5) * MS, ((k + jump) * 48) as u32, SILENT);
            }
        };
        feed(&mut times, 0, 1_700, 0);
        assert_eq!(times.legs[1].behind, Some(5 * MS));
        times.restarted();
        feed(&mut times, 1_700, 5_000, 100);
        assert_eq!(times.legs[1].behind, Some(5 * MS));
        assert_eq!(times.legs[1].recent, [5 * MS; 3]);
    }

    /// Packets of both legs in the order they come, the second 5 ms later;
    /// from `jump_at` on the timestamps are 100 ms further on.
    fn jumping(times: &mut LegTimes, to: i64, jump_at: i64, told: bool) {
        for at in 0..to {
            for (leg, k) in [(0, at), (1, at - 5)] {
                if k < 0 {
                    continue;
                }
                if told && leg == 0 && k == jump_at {
                    times.restarted();
                }
                let jump = if k >= jump_at { 100 } else { 0 };
                times.packet(leg, at * MS, ((k + jump) * 48) as u32, SILENT);
            }
        }
    }

    #[test]
    fn a_restart_between_the_two_legs_ends_the_window() {
        // The window's last packets are the new stream's on one leg only.
        let mut times = LegTimes::new(48_000, 10 * MS);
        jumping(&mut times, 204, 198, false);
        assert_eq!(times.legs[1].behind, Some(105 * MS), "why it is told");
        let mut times = LegTimes::new(48_000, 10 * MS);
        jumping(&mut times, 204, 198, true);
        assert_eq!(times.legs[1].behind, None);
    }

    #[test]
    fn the_first_difference_is_known_after_200_ms_and_the_next_a_second_later() {
        let mut times = LegTimes::new(48_000, 10 * MS);
        jumping(&mut times, 200, i64::MAX, false);
        assert_eq!(times.legs[1].known, 0);
        let mut times = LegTimes::new(48_000, 10 * MS);
        jumping(&mut times, 1_199, i64::MAX, false);
        assert_eq!(
            (times.legs[1].known, times.legs[1].behind),
            (1, Some(5 * MS))
        );
        // One odd window of three changes nothing.
        let mut leg = LegTime::NEW;
        for (measured, behind) in [(5, 5), (7, 7), (90, 7), (6, 7), (6, 6), (-3, 6), (4, 4)] {
            leg.measured(measured);
            assert_eq!(leg.behind, Some(behind));
        }
    }

    /// Not a check: what it costs a packet.
    /// `cargo test --release -p anyway-stream --lib what_a_packet_costs -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn what_a_packet_costs() {
        let mut times = LegTimes::new(48_000, 10 * MS);
        let from = std::time::Instant::now();
        let packets = 8_000_000i64;
        for k in 0..packets / 2 {
            for leg in 0..2i64 {
                let at = std::hint::black_box(k * MS / 8 + leg * 4 * MS);
                let given = times.packet(leg as usize, at, (k * 6) as u32, SILENT);
                std::hint::black_box(given);
            }
        }
        let ns = from.elapsed().as_nanos() as f64 / packets as f64;
        println!("measured: {ns:.1} ns a packet");
    }
}
