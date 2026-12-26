// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! How far apart the paths of a stream sent twice (SMPTE ST 2022-7) bring
//! its packets, for the clock recovered from the packets themselves
//! ([`crate::stream_clock`]).
//!
//! That clock takes the sender's rate from when the first copy of each
//! packet comes. That is right whatever a path does while the earliest one
//! brings the stream: one that slows down or wanders is passed over as soon
//! as another is before it. It is wrong in one case. When the earliest path
//! is lost, the first copies come later at once, by as much as the paths are
//! apart, and earlier again when it is back. A step under 20 ms is not told
//! from the sender's rate: with a short history it bent the rate by up to
//! 500 ppm for seconds.
//!
//! So this does one thing. When the earliest path has brought nothing for
//! [`LOST_NS`], the difference to the path that is left, as last measured
//! while both came, is taken off its arrivals; when the lost one is back and
//! the earliest again, that is undone, to the nanosecond. While no path is
//! lost the arrivals are given as they are. What is taken off is never more
//! than the receiver class's bound, so nothing can add up: a difference that
//! would go beyond is not taken off, and the clock steps as it did before.
//!
//! One look is taken before: whether the path that is left does come that
//! much behind the clock's line. A path that was the earliest only for a
//! short while, or got earlier faster than the clock follows, never had the
//! line; the other is on it still, and nothing is to be taken off.
//!
//! Until a loss is noticed the clock is given late packets, which it passes
//! over: it goes by the earliest of each second.
//!
//! Plain values, a few additions a packet: no lock, no allocation, no clock.

use crate::merge::MAX_LEGS;
use crate::stream_clock::LONGEST_CUT_NS;

/// A leg that has brought nothing for this long, while another did, is lost.
const LOST_NS: i64 = 200_000_000;
/// How long the legs' earliest packets are compared over, and how many of
/// these are remembered. A difference is thus none older than a second.
const WINDOW_NS: i64 = 200_000_000;
const WINDOWS: usize = 5;
/// Fewer packets of a leg than this in a window say nothing of its path.
const LEAST_PACKETS: u32 = 10;
/// A difference under this is none.
const SAME_NS: i64 = 300_000;
/// A packet this far from where the window's first put it is of another
/// timeline: the window begins again.
const JUMP_NS: i64 = 1_000_000_000;
/// How long [`crate::stream_clock::StreamClock::lateness_ns`] remembers, and
/// a second more.
const LATE_FOR_NS: i64 = 11_000_000_000;
/// How far past the class's bound a leg is measured to be and still counts
/// as within it: paths exactly that far apart, and their jitter.
const EDGE_NS: i64 = 1_000_000;

#[derive(Debug, Clone, Copy)]
struct LegTime {
    /// When its last packet came, while it is not lost.
    last: Option<i64>,
    /// Its earliest packet of the window, against the window's first, and
    /// how many it brought.
    least: i64,
    packets: u32,
    /// The least its packets came behind the clock's line, in this window
    /// and the one before.
    lag: [i64; 2],
    /// Its earliest packet of each of the last windows, if it brought
    /// enough.
    windows: [Option<i64>; WINDOWS],
    /// Lost as the earliest: what was taken off before it was.
    before: Option<i64>,
    /// How much later than the earliest it was when last measured.
    apart: Option<i64>,
}

impl LegTime {
    const NEW: LegTime = LegTime {
        last: None,
        least: i64::MAX,
        packets: 0,
        lag: [i64::MAX; 2],
        windows: [None; WINDOWS],
        before: None,
        apart: None,
    };

    /// How much later than `other` it brings packets: the median over the
    /// windows both were in.
    fn later_than(&self, other: &LegTime) -> Option<i64> {
        let mut apart = [i64::MAX; WINDOWS];
        let mut known = 0;
        for (mine, others) in self.windows.iter().zip(&other.windows) {
            if let (Some(mine), Some(others)) = (mine, others) {
                apart[known] = mine - others;
                known += 1;
            }
        }
        apart.sort_unstable();
        (known > 0).then(|| apart[(known - 1) / 2])
    }
}

/// See the [module](self) documentation.
#[derive(Debug, Clone)]
pub(crate) struct LegTimes {
    rate: i64,
    /// The receiver class's bound on the difference between the paths.
    bound_ns: i64,
    legs: [LegTime; MAX_LEGS],
    /// What is taken off the arrivals; what counted for that in the delay,
    /// and since when it is no longer so (see [`LegTimes::counted`]).
    taken_off: i64,
    counted: (i64, i64),
    /// The first packet of the window: when it came, and its timestamp.
    window: Option<(i64, u32)>,
    /// When the last packet of any leg came.
    last: Option<i64>,
}

impl LegTimes {
    pub(crate) fn new(sample_rate: u32, bound_ns: i64) -> Self {
        LegTimes {
            rate: i64::from(sample_rate.max(1)),
            bound_ns,
            legs: [LegTime::NEW; MAX_LEGS],
            taken_off: 0,
            counted: (0, i64::MIN),
            window: None,
            last: None,
        }
    }

    /// The sender started again: what was being measured is of the stream
    /// before. The paths are the same.
    pub(crate) fn restarted(&mut self) {
        self.window = None;
    }

    /// Notes a packet of the stream, the first copy or a later one, that leg
    /// `leg` brought at `arrival_ns`, `lag_ns` behind the clock's line. The
    /// time to give the clock as its arrival, if it is a first copy.
    pub(crate) fn packet(
        &mut self,
        leg: usize,
        arrival_ns: i64,
        timestamp: u32,
        lag_ns: i64,
    ) -> i64 {
        if leg >= MAX_LEGS {
            return arrival_ns;
        }
        let silent = self
            .last
            .replace(arrival_ns)
            .map_or(0, |last| arrival_ns - last);
        if silent >= LONGEST_CUT_NS {
            // The clock starts again too.
            *self = LegTimes {
                last: self.last,
                ..LegTimes::new(self.rate as u32, self.bound_ns)
            };
        } else if silent > LOST_NS {
            // Every path was lost: which will be the earliest is not known.
            self.window = None;
            for l in &mut self.legs {
                (l.last, l.windows) = (None, [None; WINDOWS]);
            }
        }
        self.compare(leg, arrival_ns, timestamp);
        let l = &mut self.legs[leg];
        l.lag[0] = l.lag[0].min(lag_ns);
        l.last = Some(arrival_ns);
        self.look_for_a_loss(arrival_ns);
        arrival_ns - self.legs[leg].before.unwrap_or(self.taken_off)
    }

    /// What a player has to allow the paths, for packets that come up to
    /// `lateness_ns` behind the clock's line as given: that, with what is
    /// taken off, or the difference to the slowest leg within the class's
    /// bound, if more. So the delay covers the slower path before it is
    /// needed. One beyond the bound is not covered (it is said:
    /// `ReceiveEvent::LegTooLate`).
    pub(crate) fn allow_ns(&self, lateness_ns: i64) -> i64 {
        self.legs
            .iter()
            .filter_map(|l| l.apart)
            .filter(|apart| *apart <= self.bound_ns + EDGE_NS)
            .fold(lateness_ns + self.counted(), i64::max)
    }

    /// What of `taken_off` is to be added to how late packets came as given
    /// over the last ten seconds. For so long after a change it is what it
    /// was before: the late packets given until a loss was noticed show the
    /// rest themselves.
    fn counted(&self) -> i64 {
        let (was, changed_ns) = self.counted;
        let now_ns = self.last.unwrap_or(i64::MIN);
        match now_ns.saturating_sub(changed_ns) < LATE_FOR_NS {
            true => was,
            false => self.taken_off,
        }
    }

    fn take_off(&mut self, taken_off: i64) {
        let was = self.counted().min(taken_off);
        self.counted = (was, self.last.unwrap_or(i64::MIN));
        self.taken_off = taken_off;
    }

    /// Whether the earliest leg was lost while another came: its difference
    /// to the next one is then taken off.
    fn look_for_a_loss(&mut self, now_ns: i64) {
        for lost in 0..MAX_LEGS {
            if self.legs[lost]
                .last
                .is_none_or(|last| now_ns - last <= LOST_NS)
            {
                continue;
            }
            self.legs[lost].last = None;
            let gone = self.legs[lost];
            // The one that is left, or the earliest of them; none if one
            // came before the lost leg all along.
            let left = (0..MAX_LEGS)
                .filter(|n| self.legs[*n].last.is_some())
                .filter_map(|n| Some((self.legs[n].later_than(&gone)?, n)))
                .min();
            let Some((apart, left)) = left.filter(|(apart, _)| *apart >= SAME_NS) else {
                continue;
            };
            self.legs[left].before = None;
            let [now, before] = self.legs[left].lag;
            let off_line = now.min(before) - self.taken_off;
            if off_line > apart / 2 && self.taken_off + apart <= self.bound_ns + EDGE_NS {
                self.legs[lost].before = Some(self.taken_off);
                self.take_off(self.taken_off + apart);
            }
        }
    }

    /// Notes the packet in the window, and closes one that is over.
    fn compare(&mut self, leg: usize, arrival_ns: i64, timestamp: u32) {
        let against = |(from, first): (i64, u32)| {
            let frames = i64::from(timestamp.wrapping_sub(first) as i32);
            arrival_ns - from - (i128::from(frames) * 1_000_000_000 / i128::from(self.rate)) as i64
        };
        let mut place = self.window.map(against);
        if place.is_some_and(|place| place.abs() > JUMP_NS) {
            place = None;
        } else if self
            .window
            .is_some_and(|(from, _)| arrival_ns - from >= WINDOW_NS)
        {
            self.close();
            place = None;
        }
        let place = place.unwrap_or_else(|| {
            self.window = Some((arrival_ns, timestamp));
            for l in &mut self.legs {
                (l.least, l.packets, l.lag) = (i64::MAX, 0, [i64::MAX, l.lag[0]]);
            }
            0
        });
        let l = &mut self.legs[leg];
        l.least = l.least.min(place);
        l.packets += 1;
    }

    fn close(&mut self) {
        for l in &mut self.legs {
            l.windows.rotate_right(1);
            l.windows[0] = (l.packets >= LEAST_PACKETS).then_some(l.least);
        }
        let earliest = (0..MAX_LEGS)
            .filter(|n| self.legs[*n].windows[0].is_some())
            .min_by_key(|n| self.legs[*n].least);
        let Some(earliest) = earliest else {
            return;
        };
        let first = self.legs[earliest];
        if let Some(before) = first.before {
            // Back, and the earliest again: as it was before the loss.
            self.take_off(before);
            for l in &mut self.legs {
                l.before = None;
            }
        }
        for l in &mut self.legs {
            if l.windows[0].is_some() {
                l.apart = l.later_than(&first).or(l.apart);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::MediaClock;
    use crate::stream_clock::{Heard, StreamClock};
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;

    const MS: i64 = 1_000_000;
    const SECOND: i64 = 1_000 * MS;

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: i64) -> i64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            ((z ^ (z >> 31)) % n.max(1) as u64) as i64
        }
        fn from(&mut self, low: i64, high: i64) -> i64 {
            low + self.below(high - low + 1)
        }
        fn percent(&mut self, p: i64) -> bool {
            self.below(100) < p
        }
    }

    /// What a recovered clock did, once settled.
    #[derive(Debug, Clone, Copy)]
    struct Ran {
        /// The furthest its rate was from the sender's.
        ppm: f64,
        /// Where its line stood behind the sender's time: least, most, last.
        line_ms: (f64, f64, f64),
        /// The most a player was asked to allow.
        allow_ms: f64,
        restarts: u32,
    }

    impl Ran {
        fn moved_ms(&self) -> f64 {
            self.line_ms.1 - self.line_ms.0
        }
    }

    /// The same first copies through [`LegTimes`] and as they come, as
    /// before: (new, old), and whether each was given the same. A sender
    /// `ppm` fast, in packets of `frames` at 48 kHz, for `seconds`; `delay`
    /// says how long a packet sent at `ns` takes on a leg, if it comes.
    fn both(
        ppm: i64,
        frames: i64,
        seconds: i64,
        mut delay: impl FnMut(usize, i64) -> Option<i64>,
    ) -> (Ran, Ran, bool) {
        let media = |k: i64| k * frames * SECOND / 48_000;
        let sent = |k: i64| media(k) - media(k) / 1_000_000 * ppm;
        let mut times = LegTimes::new(48_000, 10 * MS);
        let none = Ran {
            ppm: 0.0,
            line_ms: (f64::MAX, f64::MIN, 0.0),
            allow_ms: 0.0,
            restarts: 0,
        };
        let mut runs = [0; 2].map(|_| (StreamClock::new(48_000, false), none));
        let (mut newest, mut same) = (-1, true);
        // Packets on their way, the first to come on top.
        let mut coming = BinaryHeap::new();
        for k in 0..seconds * 48_000 / frames {
            for leg in 0..2 {
                if let Some(late) = delay(leg, media(k)) {
                    coming.push(Reverse((sent(k) + late, leg, k)));
                }
            }
            while let Some(&Reverse((at, leg, k))) = coming.peek().filter(|p| p.0 .0 < sent(k)) {
                coming.pop();
                // From near the wrap.
                let timestamp = ((k * frames) as u32).wrapping_sub(100_000);
                let clocked = MediaClock {
                    sample_rate: 48_000,
                    offset: 0,
                };
                let behind = |clock: &StreamClock| {
                    let now = clock
                        .model()
                        .map_or(timestamp, |m| clocked.timestamp_at(m.ptp_ns(at)));
                    i64::from(now.wrapping_sub(timestamp) as i32) * SECOND / 48_000
                };
                let given = times.packet(leg, at, timestamp, behind(&runs[0].0));
                if k <= newest {
                    continue;
                }
                newest = k;
                same &= given == at;
                for (side, (clock, ran)) in runs.iter_mut().enumerate() {
                    let given = if side == 0 { given } else { at };
                    clock.packet_heard(given, timestamp, Heard::default());
                    if media(k) < 9 * SECOND {
                        continue;
                    }
                    let model = clock.model().unwrap();
                    let due = clocked.timestamp_at(model.ptp_ns(sent(k)));
                    let line = -f64::from(due.wrapping_sub(timestamp) as i32) / 48.0;
                    let (least, most, _) = ran.line_ms;
                    ran.line_ms = (least.min(line), most.max(line), line);
                    ran.ppm = ran.ppm.max((model.drift * 1e6 - ppm as f64).abs());
                    let late = clock.lateness_ns();
                    let late = if side == 0 {
                        times.allow_ns(late)
                    } else {
                        late
                    };
                    ran.allow_ms = ran.allow_ms.max(late as f64 / 1e6);
                    ran.restarts = clock.restarts();
                }
            }
        }
        let [(_, new), (_, old)] = runs;
        (new, old, same)
    }

    /// What may happen to a path, from a time on.
    #[derive(Debug, Clone, Copy)]
    enum Event {
        Step(i64),
        Creep(i64, i64),
        Burst(i64, i64),
        Lost(i64),
    }

    /// A random path: where it is, how it wanders (least delay up to `.0`
    /// more, once each `.1`), jitter, loss, and what happens.
    #[derive(Debug, Clone)]
    struct Path {
        base: i64,
        wander: (i64, i64),
        jitter: i64,
        loss: i64,
        events: Vec<(i64, Event)>,
    }

    impl Path {
        fn any(rng: &mut Rng, seconds: i64, lost: bool) -> Path {
            let mut events = Vec::new();
            for _ in 0..rng.below(3 + seconds / 60) {
                let length = rng.from(1, 400) * 100 * MS;
                let by = rng.from(-12, 12) * MS;
                let event = match rng.below(if lost { 6 } else { 3 }) {
                    0 => Event::Step(by),
                    1 => Event::Creep(by, rng.from(10, 600) * SECOND),
                    2 => Event::Burst(rng.from(5, 80) * MS, length),
                    _ => Event::Lost(length),
                };
                events.push((rng.from(3_000, seconds * 1_000) * MS, event));
            }
            Path {
                base: rng.from(0, 12) * MS,
                wander: (rng.below(3) * MS, rng.from(20, 400) * SECOND),
                jitter: [20_000, 200_000, 2 * MS][rng.below(3) as usize],
                loss: [0, 0, 2, 20][rng.below(4) as usize],
                events,
            }
        }

        fn delay(&self, rng: &mut Rng, at: i64) -> Option<i64> {
            let turn = at as f64 / self.wander.1 as f64 * std::f64::consts::TAU;
            let mut delay = self.base + (self.wander.0 as f64 * (1.0 + turn.sin()) / 2.0) as i64;
            for (from, event) in &self.events {
                let since = at - from;
                match *event {
                    _ if since < 0 => {}
                    Event::Step(by) => delay += by,
                    Event::Creep(by, over) => {
                        delay += (by as f64 * (since.min(over) as f64 / over as f64)) as i64;
                    }
                    Event::Burst(high, length) if since < length => {
                        delay += (high - since % (100 * MS)).max(0);
                    }
                    Event::Lost(length) if since < length => return None,
                    _ => {}
                }
            }
            let wide = if rng.percent(20) { 4 } else { 1 };
            let jitter = rng.below(self.jitter * wide);
            (!rng.percent(self.loss)).then(|| delay.max(0) + jitter)
        }
    }

    /// Two random paths, and what became of the clock.
    fn any(seed: u64, seconds: i64, lost: bool) -> ([Path; 2], (Ran, Ran, bool)) {
        let mut rng = Rng(seed);
        let paths = [0; 2].map(|_| Path::any(&mut rng, seconds, lost));
        let (ppm, frames) = (rng.from(-150, 150), [6, 48, 48, 192][rng.below(4) as usize]);
        let ran = both(ppm, frames, seconds, |leg, at| {
            paths[leg].delay(&mut rng, at)
        });
        (paths, ran)
    }

    /// While no path is lost the clock is given every first copy as it came:
    /// whatever the paths do, all is as before, bit for bit.
    #[test]
    fn with_no_path_lost_nothing_is_changed() {
        for seed in crate::seeds::seeds(0, 40) {
            let (paths, (new, old, same)) = any(seed, 60, false);
            assert!(same, "seed {seed}: {paths:#?}");
            assert_eq!((new.ppm, new.line_ms), (old.ppm, old.line_ms), "{seed}");
        }
        // Two hours of wandering, one slowing by 15 ms: a sender 60 ppm slow.
        let (new, old, same) = both(-60, 192, 7_200, |leg, at| {
            let turn = at as f64 / SECOND as f64 / [20.0, 33.0][leg] * std::f64::consts::TAU;
            let slowed = if leg == 0 && at > 3_600 * SECOND {
                15 * MS
            } else {
                0
            };
            Some((turn.sin() * MS as f64) as i64 + MS + slowed)
        });
        assert!(same && new.line_ms == old.line_ms, "{new:?}, was {old:?}");
        assert!(new.moved_ms() < 2.5, "{new:?}");
    }

    /// 1 ms packets, up to 0.2 ms late, by `delay` in ms of when they were
    /// sent, for `seconds`.
    fn case(seconds: i64, delay: impl Fn(usize, i64) -> Option<i64>) -> (Ran, Ran) {
        let mut rng = Rng(7);
        let (new, old, _) = both(40, 48, seconds, |leg, at| {
            Some(delay(leg, at / MS)? * MS + rng.below(200_000))
        });
        (new, old)
    }

    /// The faster path is lost and comes back, once or many times: the line
    /// stays where it was, where it went after the paths before.
    #[test]
    fn the_line_runs_on_when_the_faster_path_goes_and_comes_back() {
        for apart in [4, 9, 10] {
            for every in [40_000, 13_000] {
                let (new, old) = case(90, |leg, k| match leg {
                    0 => (k < 12_000 || k % every < every / 2).then_some(0),
                    _ => Some(apart),
                });
                assert!(
                    new.ppm < 10.0 && new.moved_ms() < 0.3,
                    "{apart} ms: {new:?}"
                );
                assert!(old.ppm > 40.0, "{apart} ms: was {old:?}");
            }
        }
        // For good, and for an hour.
        let (new, old) = case(60, |leg, k| {
            (leg == 1 || k < 12_000).then_some(9 * leg as i64)
        });
        assert!(
            new.ppm < 10.0 && new.moved_ms() < 0.3,
            "{new:?}, was {old:?}"
        );
        // Back at another distance, but still the earliest: that is a path
        // that changed, as it would be with nothing lost.
        let (new, old) = case(60, |leg, k| match (leg, k) {
            (0, ..12_000) => Some(0),
            (0, ..25_000) => None,
            (0, _) => Some(3),
            _ => Some(9),
        });
        assert!(new.moved_ms() < old.moved_ms(), "{new:?}, was {old:?}");
    }

    /// Nothing is taken off beyond the class's bound, also not in two steps:
    /// it is then as before.
    #[test]
    fn what_is_taken_off_stays_within_the_class() {
        let (new, old) = case(40, |leg, k| {
            (leg == 1 || k < 12_000).then_some(15 * leg as i64)
        });
        assert_eq!((new.ppm, new.line_ms), (old.ppm, old.line_ms));
        let mut times = LegTimes::new(48_000, 10 * MS);
        // 9 ms apart, the first lost; back 9 ms behind the second; that lost.
        for k in 0..9_000i64 {
            for (leg, late, here) in [
                (0, 0, k < 2_000),
                (1, 9, k < 6_000),
                (0, 18, (4_000..).contains(&k)),
            ] {
                if here {
                    times.packet(leg, (k + late) * MS, (k * 48) as u32, late * MS);
                }
            }
            assert!(times.taken_off <= 11 * MS, "{k}: {times:?}");
        }
        assert_eq!(times.taken_off, 9 * MS);
    }

    /// The faster path is lost for 15 s, back for 5 s, and lost again: what a
    /// player is to allow is the difference to the other path, once, not
    /// twice.
    #[test]
    fn a_path_lost_again_soon_after_it_came_back_counts_its_difference_once() {
        use crate::stream_clock::{Heard, StreamClock};
        for (bound, apart) in [(10, 9), (50, 45)] {
            let mut arrivals = vec![];
            let mut rng = Rng(5);
            for k in 0..60_000i64 {
                for leg in 0..2usize {
                    let jitter = rng.below(200_000);
                    // Leg 0 is the faster, and away 10..15 s and 20..35 s.
                    if leg == 0 && k > 10_000 && k % 20_000 < 15_000 {
                        continue;
                    }
                    arrivals.push((k * MS + leg as i64 * apart * MS + jitter, leg, k));
                }
            }
            arrivals.sort_unstable();
            let mut times = LegTimes::new(48_000, bound * MS);
            let mut clock = StreamClock::new(48_000, false);
            let mut seen = vec![false; 60_000];
            let mut most = 0;
            for (at, leg, k) in arrivals {
                let timestamp = (k * 48) as u32;
                let lag = clock.model().map_or(0, |m| {
                    let media = crate::clock::MediaClock {
                        sample_rate: 48_000,
                        offset: 0,
                    };
                    i64::from(media.timestamp_at(m.ptp_ns(at)).wrapping_sub(timestamp) as i32)
                        * 1_000_000_000
                        / 48_000
                });
                let given = times.packet(leg, at, timestamp, lag);
                if !std::mem::replace(&mut seen[k as usize], true) {
                    clock.packet_heard(given, timestamp, Heard::default());
                }
                if k > 9_000 {
                    most = most.max(times.allow_ns(clock.lateness_ns()));
                }
            }
            assert!(
                most < (apart + 1) * MS,
                "{apart} ms apart: allowed up to {} ms",
                most / MS
            );
        }
    }

    /// Hours of wandering with the earlier path lost now and then: what is
    /// taken off is put back each time, so nothing adds up.
    #[test]
    fn nothing_adds_up_over_hours_of_losses() {
        for ppm in [-60, 60] {
            let (new, old, _) = both(ppm, 192, 3 * 3_600, |leg, at| {
                let second = at / SECOND;
                if leg == 0 && second % 100 > 80 {
                    return None;
                }
                let turn = second as f64 / [170.0, 330.0][leg] * std::f64::consts::TAU;
                Some((turn.sin() * MS as f64) as i64 + MS + 6 * leg as i64 * MS)
            });
            assert!(new.line_ms.2.abs() < 3.0, "{new:?}, was {old:?}");
            assert!(new.moved_ms() < 3.0, "{new:?}, was {old:?}");
            assert!(new.moved_ms() < old.moved_ms(), "{new:?}, was {old:?}");
        }
    }

    /// Both lost, and back with the paths changed over: which is the earlier
    /// is not known, so nothing is taken off. After an hour, when the clock
    /// starts again, what was taken off is forgotten too.
    #[test]
    fn after_a_loss_of_both_paths_nothing_is_guessed() {
        for back in [30_000, 3_620_000] {
            let (new, old) = case(back / 1_000 + 30, |leg, k| match k {
                _ if k < 20_000 => Some(9 * leg as i64),
                _ if k < back => None,
                _ => Some(9 * (1 - leg as i64)),
            });
            assert_eq!((new.ppm, new.line_ms), (old.ppm, old.line_ms));
        }
        let mut times = LegTimes::new(48_000, 10 * MS);
        for k in (0..5_000i64).chain(3_605_000..3_606_000) {
            if k < 2_000 {
                times.packet(0, k * MS, (k * 48) as u32, 0);
            }
            times.packet(1, (k + 9) * MS, (k * 48) as u32, 9 * MS);
            let off = if (2_300..5_000).contains(&k) {
                9 * MS
            } else {
                0
            };
            if !(1_900..2_300).contains(&k) {
                assert_eq!(times.taken_off, off, "{k}");
            }
        }
    }

    /// A path gets earlier faster than the clock follows, and is lost: the
    /// other never left the clock's line, and nothing is taken off.
    #[test]
    fn a_path_the_clock_had_not_followed_is_not_missed() {
        let (new, old) = case(40, |leg, k| match leg {
            0 => Some(12),
            _ => (k < 18_000).then_some(if k < 16_000 { 12 } else { 4 }),
        });
        assert!(new.ppm <= old.ppm + 10.0, "{new:?}, was {old:?}");
        assert!(
            new.moved_ms() <= old.moved_ms() + 0.3,
            "{new:?}, was {old:?}"
        );
    }

    #[test]
    fn the_slower_path_is_allowed_for_while_both_come_and_one_beyond_the_class_is_not() {
        for (apart, low, high) in [
            (0, 0.0, 0.4),
            (9, 8.8, 9.5),
            (10, 9.8, 10.5),
            (25, 0.0, 0.4),
        ] {
            let most = case(14, |leg, _| Some(apart * leg as i64)).0.allow_ms;
            assert!((low..high).contains(&most), "{apart} ms apart: {most} ms");
        }
        // Lost and back, the difference is counted once.
        let most = case(60, |leg, k| {
            (leg == 1 || k % 25_000 < 20_000).then_some(9 * leg as i64)
        });
        assert!((8.8..10.0).contains(&most.0.allow_ms), "{most:?}");
    }

    /// Lost paths, and all that random paths do besides.
    #[test]
    fn with_paths_lost_the_clock_is_mostly_better() {
        let (mut bent, mut before) = (0, 0);
        for seed in 0..60 {
            let (_, (new, old, _)) = any(seed, 60, true);
            bent += u32::from(new.ppm > 100.0);
            before += u32::from(old.ppm > 100.0);
            assert!(new.restarts <= old.restarts, "{seed}");
        }
        println!("measured: over 100 ppm off in {bent} of 60 runs, was {before}");
        assert!(bent < before, "{bent}, was {before}");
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
                let given = times.packet(leg as usize, at, (k * 6) as u32, leg * 4 * MS);
                std::hint::black_box(given);
            }
        }
        let ns = from.elapsed().as_nanos() as f64 / packets as f64;
        println!("measured: {ns:.1} ns a packet");
    }

    /// Not a check: what random runs did, the worst against before first.
    /// `RUNS=2000 SECONDS=60 cargo test --release -p anyway-stream --lib random_paths_are_measured -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn random_paths_are_measured() {
        let set = |name, or: i64| {
            std::env::var(name)
                .ok()
                .and_then(|n| n.parse().ok())
                .unwrap_or(or)
        };
        let (runs, seconds) = (set("RUNS", 500), set("SECONDS", 60));
        let mut all: Vec<_> = (0..runs as u64)
            .map(|seed| (seed, any(seed, seconds, true).1))
            .collect();
        type Of = fn(&Ran) -> f64;
        for (what, of) in [
            ("ppm", (|r| r.ppm) as Of),
            ("line moved, ms", |r| r.moved_ms()),
            ("line at the end, ms", |r| r.line_ms.2),
            ("allowed, ms", |r| r.allow_ms),
        ] {
            all.sort_by(|a, b| (of(&b.1 .0) - of(&b.1 .1)).total_cmp(&(of(&a.1 .0) - of(&a.1 .1))));
            let worst: Vec<_> = all
                .iter()
                .take(6)
                .map(|(s, (n, o, _))| (*s, of(n), of(o)))
                .collect();
            println!("{what}: worst against before {worst:.1?}");
            for (name, old) in [("new", false), ("old", true)] {
                let mut v: Vec<f64> = all
                    .iter()
                    .map(|(_, (n, o, _))| of(if old { o } else { n }))
                    .collect();
                v.sort_by(f64::total_cmp);
                let at = |p: usize| v[(v.len() - 1) * p / 100];
                println!(
                    "   {name}: median {:.1}, 90 % {:.1}, 99 % {:.1}, most {:.1}",
                    at(50),
                    at(90),
                    at(99),
                    at(100)
                );
            }
        }
        let restarts = all.iter().map(|(_, (n, o, _))| (n.restarts, o.restarts));
        println!(
            "restarts: {:?}",
            restarts.fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
        );
    }
}
