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
//! the rate by up to 500 ppm for seconds.
//!
//! So the clock is given the first copy still, but with what is known of
//! its path taken off: how much later than the clock's line that path
//! brings packets. The line is carried by the *earliest* path. What the
//! others are behind it is measured every 200 ms, by each one's earliest
//! packet. Then:
//!
//! * The earliest path fails: the next one's first copies come with its
//!   difference taken off, and it carries the line on from there.
//! * The earliest path slows down at once: it is seen to have moved and the
//!   other not, so the other carries the line, with the difference it had.
//!   For the 0.4 s until then late packets are given at most, which the
//!   clock, going by the earliest of each second, passes over.
//! * Another path becomes quicker, or comes back: nothing of it is given
//!   until it has been measured.
//! * The earliest path moves at once, either way, and no other brings the
//!   stream as before: once that has lasted 0.6 s it is taken off too.
//! * A path drifts slowly: the first copies are followed as they come, as
//!   without all this.
//! * Every path fails: whichever comes back first is measured against the
//!   clock's line itself.
//!
//! What is taken off the earliest path goes back to nothing by
//! [`BACK_PPM`], too slowly to be heard, so that nothing adds up over many
//! changes and the delay is again that of the earliest path.
//!
//! Plain values, a few additions a packet: no lock, no allocation, no clock.

use crate::merge::MAX_LEGS;

/// How long the legs' earliest packets are compared over. Two of these are
/// well under the second whose earliest packet the clock goes by.
const WINDOW_NS: i64 = 200_000_000;
/// Fewer packets of a leg than this in a window say nothing of its path.
const LEAST_PACKETS: u32 = 10;
/// Legs this close together are taken to be equally far.
const SAME_NS: i64 = 300_000;
/// A path has moved when its earliest packet did by this much from one
/// window to the next, and by [`NOISES`] times what it usually does.
const MOVED_NS: i64 = 1_000_000;
const NOISES: i64 = 4;
/// So many windows in a row the only path must have moved for the move to be
/// taken off. A shorter one is passed over by the clock.
const MOVED_FOR: u8 = 3;
/// How long the first packets are followed as they come, as the clock itself
/// takes any earlier one then: the first may well be late.
const SETTLES_NS: i64 = 8_000_000_000;
/// The most a sender's crystal and this machine's may be apart, for telling
/// a path that moves from a sender's rate.
const SENDER_PPM: i64 = 200;
/// After every leg was silent for this long their paths may have changed
/// places: they are measured against the clock's line. (Packets that come in
/// bunches leave shorter gaps.)
const SILENT_NS: i64 = 500_000_000;
/// A second whose earliest packet is this late is a stall.
const STALL_NS: i64 = 20_000_000;
/// The largest difference taken off. A path further away than this is
/// followed as one leg whose path changed is.
const MOST_NS: i64 = 200_000_000;
/// A packet this far from where the window's first put it is of another
/// timeline: the window begins again.
const JUMP_NS: i64 = 1_000_000_000;
/// How fast what is taken off the earliest path goes back to nothing: 1 ms
/// in 100 s.
const BACK_PPM: i64 = 10;
/// How far past the class's bound a leg is measured to be and still counts
/// as within it: paths exactly that far apart, and their jitter.
const EDGE_NS: i64 = 1_000_000;

#[derive(Debug, Clone, Copy)]
struct LegTime {
    /// In the window: its earliest packet, on the scale of `LegTimes`, the
    /// least it came behind the clock's line, and how many it brought.
    least: i64,
    least_lag: Option<i64>,
    packets: u32,
    /// Its earliest packet of the window before, if it brought enough, and
    /// how much that usually moves between two windows.
    before: Option<i64>,
    noise: i64,
    /// How many windows in a row it was off the line, with `behind` taken
    /// off.
    off: u8,
    /// How much later than the clock's line it brings packets.
    behind: Option<i64>,
    /// `behind` holds now, so its packets are given to the clock.
    holds: bool,
}

impl LegTime {
    const NEW: LegTime = LegTime {
        least: i64::MAX,
        least_lag: None,
        packets: 0,
        before: None,
        noise: 0,
        off: 0,
        behind: None,
        holds: false,
    };

    /// The least that counts as having moved.
    fn moved_ns(&self) -> i64 {
        MOVED_NS.max(NOISES * self.noise)
    }

    /// How far its earliest packet of the window came from the clock's line,
    /// with what is known of its path taken off.
    fn off_line(&self) -> i64 {
        self.least_lag.unwrap_or(0) - self.behind.unwrap_or(0)
    }

    /// Whether it brought enough packets, and on the line.
    fn stands(&self) -> bool {
        self.holds && self.packets >= LEAST_PACKETS && self.off_line().abs() < self.moved_ns()
    }

    /// Its earliest packet of the window, with what is known of its path
    /// taken off.
    fn corrected(&self) -> i64 {
        self.least - self.behind.unwrap_or(0)
    }

    /// How much of what it is off the line is its path's: as far as that
    /// moved since it was on the line, by more than a sender's crystal can
    /// be the reason for. Where it did not, the line is wrong, or its rate:
    /// the clock's to learn.
    fn path_moved(&self, on_line: OnLine, now_ns: i64) -> i64 {
        let off = self.off_line();
        let since = |(place, at): (i64, i64)| {
            let moved = (self.corrected() - place) * off.signum();
            let clocks = (now_ns - at) * SENDER_PPM / 1_000_000;
            if moved > clocks {
                moved
            } else {
                0
            }
        };
        let moved = on_line.into_iter().flatten().map(since).max();
        moved.unwrap_or(0).min(off.abs()) * off.signum()
    }

    /// That is taken off from now on.
    fn take_off(&mut self, on_line: OnLine, now_ns: i64) {
        let behind = self.behind.unwrap_or(0) + self.path_moved(on_line, now_ns);
        self.behind = Some(if behind.abs() <= MOST_NS { behind } else { 0 });
        self.off = 0;
    }
}

/// Where the leg on the line was, with what is known of its path taken off,
/// and when: when it was last near the line, for a path that moves at once,
/// and when it was last right on it, for one that takes its time.
type OnLine = [Option<(i64, i64)>; 2];

/// How late first copies come, second by second, as [`crate::stream_clock`]
/// reckons it for a stream on one leg.
#[derive(Debug, Clone, Copy)]
struct Late {
    /// The second under way: when it began, and the least and the most.
    second: Option<(i64, i64, i64)>,
    seconds: [i64; 10],
    next: usize,
    /// Seconds in a row in which every packet came [`STALL_NS`] late.
    stalled: u8,
}

impl Late {
    const NEW: Late = Late {
        second: None,
        seconds: [0; 10],
        next: 0,
        stalled: 0,
    };

    fn note(&mut self, at_ns: i64, lag_ns: i64) {
        let Some((from, least, most)) = self.second else {
            self.second = Some((at_ns, lag_ns, lag_ns));
            return;
        };
        if at_ns - from < 1_000_000_000 {
            self.second = Some((from, least.min(lag_ns), most.max(lag_ns)));
            return;
        }
        self.second = Some((at_ns, lag_ns, lag_ns));
        self.stalled = if least > STALL_NS {
            self.stalled.saturating_add(1)
        } else {
            0
        };
        // One or two such seconds are a stall, which no delay is made for.
        if self.stalled == 0 || self.stalled > 2 {
            self.seconds[self.next] = most;
            self.next = (self.next + 1) % self.seconds.len();
        }
    }

    fn most(&self) -> i64 {
        self.seconds.iter().copied().fold(0, i64::max)
    }
}

/// See the [module](self) documentation.
#[derive(Debug, Clone)]
pub(crate) struct LegTimes {
    rate: i64,
    /// The receiver class's bound on the difference between the paths.
    bound_ns: i64,
    legs: [LegTime; MAX_LEGS],
    /// The earliest leg, which carries the line.
    earliest: Option<usize>,
    /// The first packet of the window: when it came, its timestamp, and
    /// where that is on the scale all windows share.
    window: Option<(i64, u32, i64)>,
    /// When the last packet of any leg came.
    last: Option<i64>,
    /// Every leg was silent: the first window after is measured against the
    /// clock's line.
    resuming: bool,
    /// Where a packet is on the scale that comes on the clock's line, and how
    /// near to that the leg on it comes.
    line: Option<i64>,
    near_ns: i64,
    on_line: OnLine,
    /// The newest timestamp given to the clock, and the newest to come.
    given: Option<u32>,
    newest: Option<u32>,
    late: Late,
    /// How long legs have been compared, up to [`SETTLES_NS`].
    compared_ns: i64,
    /// The same without an end.
    now_ns: i64,
}

impl LegTimes {
    pub(crate) fn new(sample_rate: u32, bound_ns: i64) -> Self {
        LegTimes {
            rate: i64::from(sample_rate.max(1)),
            bound_ns,
            legs: [LegTime::NEW; MAX_LEGS],
            earliest: None,
            window: None,
            last: None,
            resuming: false,
            line: None,
            near_ns: MOVED_NS,
            on_line: [None; 2],
            given: None,
            newest: None,
            late: Late::NEW,
            compared_ns: 0,
            now_ns: 0,
        }
    }

    /// The sender started again: what was being measured is of the stream
    /// before. The paths, and what is known of them, are the same.
    pub(crate) fn restarted(&mut self) {
        self.begin_again();
        (self.given, self.newest, self.late) = (None, None, Late::NEW);
    }

    fn begin_again(&mut self) {
        (self.window, self.line, self.on_line) = (None, None, [None; 2]);
        for l in &mut self.legs {
            (l.before, l.off) = (None, 0);
        }
    }

    /// A packet of the stream, the first copy or a later one, that leg
    /// `leg` brought at `arrival_ns`, `lag_ns` behind the recovered clock's
    /// line (if it has one). When the clock is to hear of it: the time to
    /// give it as its arrival.
    pub(crate) fn packet(
        &mut self,
        leg: usize,
        arrival_ns: i64,
        timestamp: u32,
        lag_ns: Option<i64>,
    ) -> Option<i64> {
        if leg >= MAX_LEGS {
            return None;
        }
        if self
            .last
            .replace(arrival_ns)
            .is_some_and(|last| arrival_ns.saturating_sub(last) > SILENT_NS)
        {
            self.resuming = true;
            self.begin_again();
            for l in &mut self.legs {
                l.holds = false;
            }
        }
        let newer = |given: u32| timestamp.wrapping_sub(given) as i32 > 0;
        if self.newest.is_none_or(newer) {
            self.newest = Some(timestamp);
            if let Some(lag) = lag_ns.filter(|lag| lag.abs() < JUMP_NS) {
                self.late.note(arrival_ns, lag);
            }
        }
        let place = self.place(leg, arrival_ns, timestamp, lag_ns);
        if self.earliest.is_none() {
            // The first of all: the line begins with it.
            self.earliest = Some(leg);
            self.legs[leg].behind = Some(0);
            self.legs[leg].holds = true;
        }
        let behind = self.legs[leg].behind.filter(|_| self.legs[leg].holds)?;
        if self.quicker(leg, place) {
            self.legs[leg].holds = false;
            return None;
        }
        if !self.given.is_none_or(newer) {
            return None;
        }
        self.given = Some(timestamp);
        Some(arrival_ns - behind)
    }

    /// Whether leg `leg` brings a packet, at `place` on the scale, clearly
    /// before it is due: its path became quicker and is to be measured first.
    fn quicker(&self, leg: usize, place: i64) -> bool {
        let l = &self.legs[leg];
        let (Some(line), Some(behind)) = (self.line, l.behind) else {
            return false;
        };
        // Until the clock has settled it takes any earlier packet of the
        // earliest leg at once: the first may well have been late.
        (self.earliest != Some(leg) || self.compared_ns >= SETTLES_NS)
            && place < line + behind - self.near_ns.max(l.moved_ns())
    }

    /// What a player has to allow the paths: how far behind the clock's line
    /// the first copies came in the last ten seconds, or the difference to
    /// the slowest leg within the class's bound, if more. So the delay
    /// covers the slower path before it is needed. One beyond the bound is
    /// not covered (it is said: `ReceiveEvent::LegTooLate`).
    pub(crate) fn allow_ns(&self) -> i64 {
        self.legs
            .iter()
            .filter_map(|l| l.behind)
            .filter(|b| *b <= self.bound_ns + EDGE_NS)
            .fold(self.late.most(), i64::max)
    }

    /// Where a packet is on the scale the legs are compared on: how much
    /// later it came than its timestamp says, against a packet long ago.
    /// Notes it in the window, and closes one that is over.
    fn place(&mut self, leg: usize, arrival_ns: i64, timestamp: u32, lag_ns: Option<i64>) -> i64 {
        let place = self.window.map(|(from, first, at)| {
            let frames = i64::from(timestamp.wrapping_sub(first) as i32);
            let media = (i128::from(frames) * 1_000_000_000 / i128::from(self.rate)) as i64;
            (arrival_ns - from, at + arrival_ns - from - media, at)
        });
        let place = match place {
            Some((_, place, at)) if (place - at).abs() > JUMP_NS => {
                self.begin_again();
                None
            }
            Some((lasted, place, _)) => {
                if lasted >= WINDOW_NS {
                    self.close(lasted);
                    self.window = None;
                }
                Some(place)
            }
            None => None,
        };
        let place = place.unwrap_or(0);
        if self.window.is_none() {
            self.window = Some((arrival_ns, timestamp, place));
            for l in &mut self.legs {
                (l.least, l.least_lag, l.packets) = (i64::MAX, None, 0);
            }
        }
        let l = &mut self.legs[leg];
        l.least = l.least.min(place);
        l.least_lag = match (l.least_lag, lag_ns) {
            (Some(least), Some(lag)) => Some(least.min(lag)),
            (least, lag) => least.or(lag),
        };
        l.packets += 1;
        place
    }

    /// The earliest leg of the window that `counts`, if any brought enough.
    fn first_of(&self, counts: impl Fn(&LegTime) -> bool) -> Option<usize> {
        (0..MAX_LEGS)
            .filter(|n| self.legs[*n].packets >= LEAST_PACKETS && counts(&self.legs[*n]))
            .min_by_key(|n| self.legs[*n].least)
    }

    fn close(&mut self, lasted_ns: i64) {
        let Some(first) = self.first_of(|_| true) else {
            return;
        };
        let settled = self.compared_ns >= SETTLES_NS;
        self.compared_ns = (self.compared_ns + lasted_ns).min(SETTLES_NS);
        self.now_ns += lasted_ns;
        let old = self.earliest.unwrap_or(first);
        let line = if self.legs[old].stands() {
            old
        } else if let Some(stands) = self.first_of(LegTime::stands) {
            // The earliest leg is gone, or it moved and this one did not:
            // that has the line, with the difference it had.
            stands
        } else if self.resuming || self.first_of(|l| l.holds).is_none() {
            // No leg to go by, but the clock's line itself, which ran on.
            let l = &mut self.legs[first];
            if !self.resuming {
                l.take_off(self.on_line, self.now_ns);
            } else if l.off_line().abs() >= l.moved_ns() {
                let lag = l.least_lag.filter(|lag| lag.abs() <= MOST_NS);
                l.behind = Some(lag.unwrap_or(0));
            }
            first
        } else {
            let line = self.first_of(|l| l.holds).unwrap_or(first);
            let l = &mut self.legs[line];
            l.off += 1;
            if settled && l.off >= MOVED_FOR {
                l.take_off(self.on_line, self.now_ns);
            }
            line
        };
        self.resuming = false;
        let from = self.legs[line];
        let base = from.behind.unwrap_or(0);
        // Where the leg on the line is; while it is off it, where it was.
        let stands = match from.off {
            0 => from.least,
            _ => from.least - from.path_moved(self.on_line, self.now_ns),
        };
        for (n, l) in self.legs.iter_mut().enumerate() {
            if l.packets < LEAST_PACKETS {
                l.holds = false;
                (l.before, l.off) = (None, 0);
                continue;
            }
            if let Some(before) = l.before {
                let moved = (l.least - before).abs();
                if moved < l.moved_ns() {
                    l.noise += (moved - l.noise) / 8;
                }
            }
            l.before = Some(l.least);
            if n == line {
                l.holds = true;
                if l.off_line().abs() < l.moved_ns() {
                    l.off = 0;
                    self.on_line[0] = Some((l.corrected(), self.now_ns));
                }
                if l.off_line().abs() < l.moved_ns() / 3 {
                    self.on_line[1] = self.on_line[0];
                }
                continue;
            }
            l.off = 0;
            let apart = l.least - stands;
            let near = l.moved_ns();
            let drifts = |b: i64| (base + apart - b).abs() < near && (b - base).abs() < near;
            let behind = if apart.abs() < SAME_NS
                // Drifted past the earliest: from here on it is.
                || apart < 0 && l.holds && l.behind.is_some_and(drifts)
            {
                base
            } else {
                base + apart
            };
            (l.behind, l.holds) = (Some(behind), behind.abs() <= MOST_NS);
        }
        let earliest = match self.first_of(|l| l.holds) {
            Some(n) if self.legs[n].least < stands - SAME_NS => n,
            _ => line,
        };
        self.earliest = Some(earliest);
        // The earliest leg goes back to the line, and all others with it.
        let most = lasted_ns.min(2 * WINDOW_NS) * BACK_PPM / 1_000_000;
        let off = self.legs[earliest].behind.unwrap_or(0).clamp(-most, most);
        for l in &mut self.legs {
            l.behind = l.behind.map(|b| b - off);
        }
        self.line = Some(stands - base + off);
        for (place, _) in self.on_line.iter_mut().flatten() {
            *place += off;
        }
        self.near_ns = from.moved_ns();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream_clock::{Heard, StreamClock};

    const MS: i64 = 1_000_000;

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: i64) -> i64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as i64 % n.max(1)
        }
        fn from(&mut self, low: i64, high: i64) -> i64 {
            low + self.below(high - low + 1)
        }
        fn percent(&mut self, p: i64) -> bool {
            self.below(100) < p
        }
    }

    /// What the clock of a stream on two paths did, once settled.
    #[derive(Debug, Clone, Copy, Default)]
    struct Ran {
        /// The furthest its rate was from the sender's.
        ppm: f64,
        /// How far its line went, against the sender's time, from the
        /// earliest it stood to the latest.
        line_ms: f64,
        /// The most a player was asked to allow.
        allow_ms: f64,
        /// How far a first copy came behind the line at most.
        behind_ms: f64,
        restarts: u32,
    }

    /// The same arrivals through [`LegTimes`] and, as before, by the first
    /// copies alone: (new, old). A sender `ppm` fast, in packets of `frames`
    /// at 48 kHz, for `seconds`; `delay` says how long packet `k`, sent at
    /// `ns`, takes on a leg, if it comes at all.
    fn both(
        ppm: i64,
        frames: i64,
        seconds: i64,
        mut delay: impl FnMut(usize, i64) -> Option<i64>,
    ) -> (Ran, Ran) {
        let media = |k: i64| k * frames * 1_000_000_000 / 48_000;
        let sent = |k: i64| media(k) - media(k) / 1_000_000 * ppm;
        let mut arrivals = Vec::new();
        for k in 0..seconds * 48_000 / frames {
            for leg in 0..2 {
                if let Some(late) = delay(leg, media(k)) {
                    arrivals.push((sent(k) + late, leg, k));
                }
            }
        }
        arrivals.sort_unstable();
        let run = |by_leg: bool| {
            let mut times = LegTimes::new(48_000, 10 * MS);
            let mut clock = StreamClock::new(48_000, false);
            let (mut newest, mut ran) = (-1, Ran::default());
            let mut line = (i64::MAX, i64::MIN);
            for &(at, leg, k) in &arrivals {
                // From near the wrap.
                let timestamp = ((k * frames) as u32).wrapping_sub(100_000);
                let first = k > newest;
                newest = newest.max(k);
                let behind = |clock: &StreamClock| {
                    let now = crate::clock::MediaClock {
                        sample_rate: 48_000,
                        offset: 0,
                    }
                    .timestamp_at(clock.model()?.ptp_ns(at));
                    let frames = i64::from(now.wrapping_sub(timestamp) as i32);
                    Some(frames * 1_000_000_000 / 48_000)
                };
                let given = match by_leg {
                    true => times.packet(leg, at, timestamp, behind(&clock)),
                    false => first.then_some(at),
                };
                if let Some(given) = given {
                    clock.packet_heard(given, timestamp, Heard::default());
                }
                let Some(model) = clock.model().filter(|_| media(k) > 7_000 * MS) else {
                    continue;
                };
                let allow = match by_leg {
                    true => times.allow_ns(),
                    false => clock.lateness_ns(),
                };
                ran.allow_ms = ran.allow_ms.max(allow as f64 / 1e6);
                ran.ppm = ran.ppm.max((model.drift * 1e6 - ppm as f64).abs());
                if first {
                    let late = behind(&clock).unwrap_or(0);
                    ran.behind_ms = ran.behind_ms.max(late as f64 / 1e6);
                    let stands = late - (at - sent(k));
                    line = (line.0.min(stands), line.1.max(stands));
                }
            }
            ran.line_ms = (line.1 - line.0) as f64 / 1e6;
            ran.restarts = clock.restarts();
            ran
        };
        (run(true), run(false))
    }

    /// One way a path's delay goes over a run.
    #[derive(Debug, Clone, Copy)]
    enum Event {
        Step(i64),
        Drift(i64, i64),
        Lost(i64),
        Burst(i64, i64),
    }

    #[derive(Debug, Clone)]
    struct Path {
        base: i64,
        /// Most packets come up to this late, one in five up to four times.
        jitter: i64,
        loss: i64,
        events: Vec<(i64, Event)>,
    }

    impl Path {
        fn any(rng: &mut Rng, seconds: i64) -> Path {
            let mut events = Vec::new();
            for _ in 0..rng.below(4) {
                let length = rng.from(1, 400) * 100 * MS;
                let by = rng.from(-15, 25) * MS;
                events.push((
                    rng.from(3_000, seconds * 1_000) * MS,
                    match rng.below(5) {
                        0 => Event::Step(by),
                        1 => Event::Drift(by, length),
                        2 => Event::Burst(rng.from(5, 80) * MS, length),
                        _ => Event::Lost(length),
                    },
                ));
            }
            Path {
                base: rng.from(0, 12) * MS + if rng.percent(10) { 25 * MS } else { 0 },
                jitter: [20_000, 200_000, 2 * MS][rng.below(3) as usize],
                loss: [0, 0, 2, 20][rng.below(4) as usize],
                events,
            }
        }

        fn delay(&self, rng: &mut Rng, at: i64) -> Option<i64> {
            let wide = if rng.percent(20) { 4 } else { 1 };
            let jitter = rng.below(self.jitter * wide);
            let mut delay = self.base;
            for (from, event) in &self.events {
                let since = at - from;
                if since < 0 {
                    continue;
                }
                match *event {
                    Event::Step(by) => delay += by,
                    Event::Drift(by, over) => {
                        delay += (i128::from(by) * i128::from(since.min(over)) / i128::from(over))
                            as i64;
                    }
                    Event::Lost(length) if since < length => return None,
                    Event::Burst(high, length) if since < length => {
                        delay += (high - since % (100 * MS)).max(0);
                    }
                    _ => {}
                }
            }
            (!rng.percent(self.loss)).then(|| delay.max(0) + jitter)
        }
    }

    /// Two random paths, with what became of the clock.
    fn any(seed: u64) -> ([Path; 2], Ran, Ran) {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let seconds = 60;
        let paths = [Path::any(&mut rng, seconds), Path::any(&mut rng, seconds)];
        let (ppm, frames) = (rng.from(-150, 150), [6, 48, 48, 192][rng.below(4) as usize]);
        let (new, old) = both(ppm, frames, seconds, |leg, at| {
            paths[leg].delay(&mut rng, at)
        });
        (paths, new, old)
    }

    /// Not a check: what random runs did, the worst against before first.
    /// `RUNS=2000 cargo test --release -p anyway-stream --lib random_paths_are_measured -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn random_paths_are_measured() {
        let runs = std::env::var("RUNS").ok().and_then(|n| n.parse().ok());
        let runs: u64 = runs.unwrap_or(500);
        let mut all: Vec<_> = (0..runs).map(|seed| (seed, any(seed))).collect();
        type Of = fn(&Ran) -> f64;
        for (what, of) in [
            ("ppm", (|r| r.ppm) as Of),
            ("line, ms", |r| r.line_ms),
            ("allowed, ms", |r| r.allow_ms),
            ("behind, ms", |r| r.behind_ms),
        ] {
            all.sort_by(|a, b| {
                let worse = |x: &(u64, ([Path; 2], Ran, Ran))| of(&x.1 .1) - of(&x.1 .2);
                worse(b).total_cmp(&worse(a))
            });
            let share = |of: &dyn Fn(&Ran, &Ran) -> bool| {
                all.iter().filter(|(_, (_, n, o))| of(n, o)).count() * 100 / all.len()
            };
            println!(
                "{what}: worse than before by most {:.1?}",
                all.iter()
                    .take(8)
                    .map(|(s, (_, n, o))| (*s, of(n), of(o)))
                    .collect::<Vec<_>>()
            );
            let mut sorted: Vec<[f64; 2]> =
                all.iter().map(|(_, (_, n, o))| [of(n), of(o)]).collect();
            for side in 0..2 {
                sorted.sort_by(|a, b| a[side].total_cmp(&b[side]));
                let at = |p: usize| sorted[(sorted.len() - 1) * p / 100][side];
                println!(
                    "   {}: median {:.1}, 90 % {:.1}, 99 % {:.1}, most {:.1}",
                    ["new", "old"][side],
                    at(50),
                    at(90),
                    at(99),
                    at(100)
                );
            }
            println!(
                "   better by a tenth in {} %, worse by a tenth in {} %",
                share(&|n, o| of(n) < 0.9 * of(o) - 0.1),
                share(&|n, o| of(n) > 1.1 * of(o) + 0.1),
            );
        }
        let restarts = all.iter().map(|(_, (_, n, o))| (n.restarts, o.restarts));
        println!(
            "restarts: {:?}",
            restarts.fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
        );
        if let Some(seed) = std::env::var("SEED").ok().and_then(|n| n.parse().ok()) {
            println!("{seed}: {:#?}", any(seed));
        }
    }

    /// Never worse than by the first copies alone, but for a bound: a rate
    /// 150 ppm further off, a line that goes 5 ms further. (Most in 1,500
    /// runs: 118 ppm and 3.1 ms, on paths that got 1 to 3 ms longer each
    /// second.) And far better over all.
    #[test]
    fn on_random_paths_the_clock_is_never_much_worse_and_mostly_better() {
        let (mut bent, mut before) = (0, 0);
        for seed in 0..60 {
            let (paths, new, old) = any(seed);
            let said = || format!("seed {seed}: {new:?}, was {old:?}: {paths:#?}");
            assert!(new.ppm <= old.ppm + 150.0, "{}", said());
            assert!(new.line_ms <= old.line_ms + 5.0, "{}", said());
            assert!(new.restarts <= old.restarts, "{}", said());
            bent += u32::from(new.ppm > 100.0);
            before += u32::from(old.ppm > 100.0);
        }
        println!("measured: over 100 ppm off in {bent} of 60 runs, was {before}");
        assert!(bent * 3 <= before, "{bent}, was {before}");
    }

    /// 1 ms packets on two paths, up to 0.2 ms late: what each case does.
    fn case(seconds: i64, delay: impl Fn(usize, i64) -> Option<i64>) -> (Ran, Ran) {
        let mut rng = Rng(7);
        both(0, 48, seconds, |leg, at| {
            Some(delay(leg, at / MS)? + rng.below(200_000))
        })
    }

    /// The line and the rate stay, whatever one path does while the other
    /// brings every packet on time.
    #[test]
    fn what_one_path_does_is_nothing_to_the_clock_while_the_other_is_on_time() {
        let still = |name: &str, (new, old): (Ran, Ran)| {
            assert!(
                new.ppm < 5.0 && new.line_ms < 0.3,
                "{name}: {new:?}, was {old:?}"
            );
            assert!(new.behind_ms < 0.5, "{name}: {new:?}, was {old:?}");
        };
        for step in [3, 8, 15, 25, 100, 250] {
            for leg in 0..2 {
                let ran = case(30, |l, k| {
                    Some(if l == leg && k > 12_000 { step * MS } else { 0 })
                });
                still(&format!("path {leg} +{step} ms"), ran);
            }
        }
        let drifts = |k: i64| (k - 10_000).clamp(0, 30_000) * 10 * MS / 30_000;
        still(
            "drifts",
            case(50, |l, k| Some(if l == 0 { drifts(k) } else { 0 })),
        );
        let bursts = |k: i64| (80 - k % 100).max(0) * MS;
        still(
            "bursts",
            case(30, |l, k| Some(if l == 0 { bursts(k) } else { 0 })),
        );
        // Both lost for 10 s, and back with the paths changed over.
        let swapped = case(50, |l, k| match k {
            20_000..30_000 => None,
            _ => Some(if (l == 1) == (k < 20_000) { 9 * MS } else { 0 }),
        });
        still("swapped", swapped);
    }

    /// The faster path away, or back at another distance just before the
    /// other goes: 500 ppm before. What is taken off then goes back by
    /// [`BACK_PPM`].
    #[test]
    fn the_line_runs_on_when_the_faster_path_goes() {
        let near = |name: &str, (new, old): (Ran, Ran), line_ms: f64| {
            assert!(new.ppm < 1.5 * BACK_PPM as f64, "{name}: {new:?}");
            assert!(new.line_ms < line_ms, "{name}: {new:?}");
            assert!(old.ppm > 400.0, "{name}: was {old:?}");
        };
        for apart in [4, 9, 15] {
            let ran = case(40, |l, k| match l {
                0 => (!(12_000..20_000).contains(&k)).then_some(0),
                _ => Some(apart * MS),
            });
            near(&format!("{apart} ms apart"), ran, 0.4);
        }
        let back = case(50, |l, k| match l {
            0 if k < 20_000 => Some(0),
            0 => (k > 25_000).then_some(9 * MS),
            _ => (k < 25_500).then_some(0),
        });
        near("back 9 ms later", back, 0.5);
        // The only path left gets longer or shorter at once.
        for step in [-7, 9] {
            let ran = case(40, |l, k| match l {
                0 => (k < 12_000).then_some(10 * MS),
                _ => Some(if k < 20_000 {
                    10 * MS
                } else {
                    (10 + step) * MS
                }),
            });
            near(&format!("alone, {step} ms"), ran, 0.4);
        }
    }

    /// Slowed, failed and back in turn, 20 times: nothing adds up.
    #[test]
    fn nothing_adds_up_over_many_changes() {
        let (new, _) = case(820, |l, k| {
            let t = (k - 20_000).rem_euclid(40_000);
            match (k < 20_000, l) {
                (true, _) => Some(0),
                (_, 0) => (!(10_000..14_000).contains(&t)).then_some(0),
                _ => {
                    (!(30_000..34_000).contains(&t)).then_some(if t < 20_000 { 8 * MS } else { 0 })
                }
            }
        });
        assert!(new.ppm < 5.0 && new.line_ms < 0.5, "{new:?}");
    }

    #[test]
    fn the_slower_path_is_allowed_for_while_both_come_and_one_beyond_the_class_is_not() {
        let allowed = |apart: i64, away: i64| {
            let ran = case(14, |l, k| match l {
                0 => (k < away).then_some(0),
                _ => Some(apart * MS),
            });
            ran.0.allow_ms
        };
        for (apart, low, high) in [
            (0, 0.0, 0.4),
            (9, 8.8, 9.5),
            (10, 9.8, 10.5),
            (25, 0.0, 0.4),
        ] {
            let most = allowed(apart, i64::MAX);
            assert!((low..high).contains(&most), "{apart} ms apart: {most} ms");
        }
        // Once it is the one that brings the stream, it counts.
        let alone = allowed(25, 9_000);
        assert!((24.5..26.0).contains(&alone), "{alone} ms");
    }

    /// Feeds 1 ms packets by `delay` to nothing but a [`LegTimes`].
    fn feed(times: &mut LegTimes, to: i64, delay: impl Fn(usize, i64) -> Option<i64>) {
        let mut all: Vec<_> = (0..to)
            .flat_map(|k| [(0, k), (1, k)])
            .filter_map(|(leg, k)| Some(((k + delay(leg, k)?) * MS, leg, k)))
            .collect();
        all.sort_unstable();
        for (at, leg, k) in all {
            times.packet(leg, at, (k * 48) as u32, Some(at - k * MS));
        }
    }

    /// A stream on one path alone is given to the clock as it comes, once
    /// each.
    #[test]
    fn one_leg_alone_is_passed_on_unchanged() {
        let mut times = LegTimes::new(48_000, 10 * MS);
        for k in 0..20_000i64 {
            let at = k * MS + k % 7;
            let given = times.packet(1, at, (k * 48) as u32, Some(k % 7));
            assert_eq!(given, Some(at));
            assert_eq!(times.packet(1, at, (k * 48) as u32, Some(k % 7)), None);
        }
        assert_eq!(times.allow_ns(), 6);
        assert_eq!(times.packet(MAX_LEGS, 0, 0, None), None);
    }

    #[test]
    fn a_path_is_known_after_a_window_and_one_too_far_away_is_taken_as_it_comes() {
        let mut times = LegTimes::new(48_000, 10 * MS);
        feed(&mut times, 190, |leg, _| Some(5 * leg as i64));
        assert!(times.legs[1].behind.is_none());
        let mut times = LegTimes::new(48_000, 10 * MS);
        feed(&mut times, 400, |leg, _| Some(5 * leg as i64));
        assert_eq!(times.legs[1].behind, Some(5 * MS));
        assert!(times.legs[1].holds);
        // 300 ms apart, and then alone.
        let mut times = LegTimes::new(48_000, 10 * MS);
        feed(&mut times, 2_000, |leg, k| {
            (leg == 1 || k < 1_400).then_some(300 * leg as i64)
        });
        assert_eq!((times.earliest, times.legs[1].behind), (Some(1), Some(0)));
        assert!(times.legs[1].holds);
    }

    /// The sender starts again between the two legs' copies: told, what is
    /// half of each stream is not compared.
    #[test]
    fn a_restart_between_the_two_legs_teaches_nothing_false() {
        let mut times = LegTimes::new(48_000, 10 * MS);
        for at in 0..1_000i64 {
            for (leg, k) in [(0, at), (1, at - 5)] {
                if leg == 0 && k == 398 {
                    times.restarted();
                }
                let jump = if k >= 398 { 100 } else { 0 };
                if k >= 0 {
                    times.packet(leg, at * MS, ((k + jump) * 48) as u32, None);
                }
                assert!(times.legs[1].behind.is_none_or(|b| b == 5 * MS), "{at}");
            }
        }
    }

    /// Seconds in which every packet is late are a stall, up to two of them.
    #[test]
    fn a_stall_of_two_seconds_is_not_allowed_for_and_a_longer_one_is() {
        for (seconds, most) in [(1, 0), (2, 0), (4, 90)] {
            let mut late = Late::NEW;
            for ms in 0..9_000 {
                let stalled = (3_000..3_000 + seconds * 1_000).contains(&ms);
                late.note(ms * MS, if stalled { 90 * MS } else { 0 });
            }
            assert_eq!(late.most(), most * MS, "{seconds} s");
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
                let given = times.packet(leg as usize, at, (k * 6) as u32, Some(leg * 4 * MS));
                std::hint::black_box(given);
            }
        }
        let ns = from.elapsed().as_nanos() as f64 / packets as f64;
        println!("measured: {ns:.1} ns a packet");
    }
}
