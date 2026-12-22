// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The delay a link plays at: measured at the start, then held.
//!
//! `delay = spread of arrivals + 2 round trips + cover`
//!
//! The spread is how far the 99.9th percentile of packets came behind the
//! earliest ones over ten seconds. Two round trips let a lost packet be
//! asked for, and asked for once more. The cover is the preset's: what is
//! left for lost packets in a row, for whole breaks, and for a path that
//! grows longer.
//!
//! After that the delay changes only when it must, and only upward:
//!
//! * when less than half the cover is left for ten seconds, with nothing
//!   late yet, it grows slowly (500 parts per million: 100 ms in 200 s);
//! * when audio comes too late to be played, it grows at once, by one step.
//!
//! It stops growing when the reason passed. And it goes back only from what a
//! full line did to it: packets then come later and later because they queue,
//! which no delay covers ([`Held::line_was_full`]).

use alloc::boxed::Box;
use alloc::vec;
use core::fmt;

use crate::{MS, SECOND};

/// The least delay.
pub const FLOOR_NS: i64 = 20 * MS;
/// The most, unless the caller sets less.
pub const CEILING_NS: i64 = 2 * SECOND;
/// The lowest ceiling a small device may set.
pub const LOWEST_CEILING_NS: i64 = SECOND / 2;
/// How long arrivals are measured at the start.
pub const MEASURE_NS: i64 = 10 * SECOND;
/// How fast a delay grows while audio plays: 500 parts per million.
const BEND_NS_PER_S: i64 = 500_000;
/// Raises less than this apart belong together.
const TOGETHER_NS: i64 = 60 * SECOND;
/// The margin must have been short for this many seconds before it does.
const SHORT_FOR: usize = 10;
/// Audio this long in a row, all of it late, makes a step.
const LATE_FOR_NS: i64 = 20 * MS;

/// How much a link's delay is to cover.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Preset {
    /// For talking: 10 ms of cover. Some dropouts on a home line.
    Short,
    /// For programme and contributions: 150 ms.
    #[default]
    Normal,
    /// For transmitters and cellular lines: 400 ms.
    Safe,
}

impl Preset {
    /// What it adds to the path's own figures.
    pub fn cover_ns(self) -> i64 {
        match self {
            Preset::Short => 10 * MS,
            Preset::Normal => 150 * MS,
            Preset::Safe => 400 * MS,
        }
    }
}

/// How the delay is chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Choice {
    /// Measured, with this cover.
    Preset(Preset),
    /// This many nanoseconds, never changed.
    Fixed(i64),
}

impl Default for Choice {
    fn default() -> Self {
        Choice::Preset(Preset::Normal)
    }
}

/// A delay a user typed that no link can have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotADelay;

impl fmt::Display for NotADelay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a link's delay is short, normal, safe, or 20 to 2000 (milliseconds)")
    }
}

impl core::error::Error for NotADelay {}

impl core::str::FromStr for Choice {
    type Err = NotADelay;

    fn from_str(text: &str) -> Result<Choice, NotADelay> {
        Ok(match text {
            "short" => Choice::Preset(Preset::Short),
            "normal" => Choice::Preset(Preset::Normal),
            "safe" => Choice::Preset(Preset::Safe),
            _ => {
                let delay = text.parse::<u32>().map_err(|_| NotADelay)? as i64 * MS;
                if !(FLOOR_NS..=CEILING_NS).contains(&delay) {
                    return Err(NotADelay);
                }
                Choice::Fixed(delay)
            }
        })
    }
}

/// The delay for a path, between [`FLOOR_NS`] and `ceiling_ns`.
pub fn choose(spread_ns: i64, round_trip_ns: i64, cover_ns: i64, ceiling_ns: i64) -> i64 {
    (spread_ns + 2 * round_trip_ns + cover_ns).clamp(FLOOR_NS, ceiling_ns)
}

/// Measures how far apart packets arrive, against their own timestamps.
#[derive(Debug)]
pub struct Spread {
    /// Packets by their lateness against the first, in steps of
    /// [`Spread::STEP_NS`], the first packet in the middle.
    counts: Box<[u32]>,
    first: Option<i64>,
    packets: u32,
}

impl Spread {
    const STEP_NS: i64 = MS / 2;
    const STEPS: i64 = 8192;

    /// With nothing measured.
    pub fn new() -> Spread {
        Spread {
            counts: vec![0; Self::STEPS as usize].into(),
            first: None,
            packets: 0,
        }
    }

    /// Forgets what was measured.
    pub fn reset(&mut self) {
        self.counts.fill(0);
        self.first = None;
        self.packets = 0;
    }

    /// Takes a packet that came by itself (not a copy asked for): its
    /// arrival less its timestamp's time, in nanoseconds.
    pub fn note(&mut self, transit_ns: i64) {
        let first = *self.first.get_or_insert(transit_ns);
        let step = (transit_ns - first).div_euclid(Self::STEP_NS) + Self::STEPS / 2;
        self.counts[step.clamp(0, Self::STEPS - 1) as usize] += 1;
        self.packets += 1;
    }

    /// Packets measured.
    pub fn packets(&self) -> u32 {
        self.packets
    }

    /// The transit of the earliest packet, and how far behind it the
    /// 99.9th percentile came.
    pub fn figures(&self) -> Option<(i64, i64)> {
        let first = self.first?;
        let earliest = self.counts.iter().position(|count| *count > 0)?;
        let beyond = self.packets / 1000;
        let mut later = 0;
        let latest = self.counts.iter().rposition(|count| {
            later += count;
            later > beyond
        })?;
        let floor = first + (earliest as i64 - Self::STEPS / 2) * Self::STEP_NS;
        Some((floor, (latest - earliest + 1) as i64 * Self::STEP_NS))
    }
}

impl Default for Spread {
    fn default() -> Self {
        Self::new()
    }
}

/// What the delay did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Change {
    /// It began to grow to this, with no break in the audio.
    Growing(i64),
    /// It grew to this at once: one break.
    Stepped(i64),
    /// Audio comes later than the most delay there may be: nothing here can
    /// cover it.
    BeyondCeiling,
}

/// Holds a delay, and raises it when it must (see the module's text).
#[derive(Debug, Clone)]
pub struct Held {
    choice: Choice,
    ceiling_ns: i64,
    /// Whether it may grow while audio plays. Not when both ends are on
    /// common time: growing bends the alignment.
    may_bend: bool,
    from_ns: i64,
    to_ns: i64,
    since_ns: i64,
    /// The latest a packet came in this second, and in the seconds before.
    second_ns: i64,
    latest: i64,
    seconds: [i64; SHORT_FOR],
    filled: usize,
    late_since: Option<i64>,
    late_most: i64,
    beyond_told: bool,
    /// The delay before the last raises that belong together, and when the
    /// last of them was.
    calm: Option<(i64, i64)>,
}

impl Held {
    /// A delay of `delay_ns` from now on.
    pub fn new(
        choice: Choice,
        delay_ns: i64,
        ceiling_ns: i64,
        may_bend: bool,
        now_ns: i64,
    ) -> Held {
        Held {
            choice,
            ceiling_ns,
            may_bend,
            from_ns: delay_ns,
            to_ns: delay_ns,
            since_ns: now_ns,
            second_ns: now_ns,
            latest: i64::MIN,
            seconds: [0; SHORT_FOR],
            filled: 0,
            late_since: None,
            late_most: 0,
            beyond_told: false,
            calm: None,
        }
    }

    /// The delay now.
    pub fn at(&self, now_ns: i64) -> i64 {
        let grown = (now_ns - self.since_ns).max(0) as i128 * BEND_NS_PER_S as i128 / 1_000_000_000;
        self.to_ns.min(
            self.from_ns
                .saturating_add(grown.min(i64::MAX as i128) as i64),
        )
    }

    /// The delay it is growing to, or holds.
    pub fn target(&self) -> i64 {
        self.to_ns
    }

    /// Whether it is growing now.
    pub fn is_growing(&self, now_ns: i64) -> bool {
        self.at(now_ns) != self.to_ns
    }

    /// Moves the delay by `by_ns` with no other change: the line it is
    /// measured from moved the other way.
    pub fn shift(&mut self, by_ns: i64, may_bend: bool) {
        self.from_ns += by_ns;
        self.to_ns += by_ns;
        self.may_bend = may_bend;
        self.forget();
    }

    fn forget(&mut self) {
        self.latest = i64::MIN;
        self.filled = 0;
        self.late_since = None;
        self.late_most = 0;
    }

    /// Takes a packet that came by itself: how far behind the clock's line
    /// it came.
    pub fn packet(&mut self, now_ns: i64, lateness_ns: i64, round_trip_ns: i64) -> Option<Change> {
        self.latest = self.latest.max(lateness_ns);
        let delay = self.at(now_ns);
        let mut change = None;
        if lateness_ns < delay {
            self.late_since = None;
            self.late_most = 0;
        } else {
            self.late_most = self.late_most.max(lateness_ns);
            let since = *self.late_since.get_or_insert(now_ns);
            if now_ns - since >= LATE_FOR_NS {
                change = self.step(now_ns, round_trip_ns);
            }
        }
        if now_ns - self.second_ns >= SECOND {
            self.second_ns = now_ns;
            let latest = core::mem::replace(&mut self.latest, i64::MIN);
            self.seconds.rotate_left(1);
            self.seconds[SHORT_FOR - 1] = latest;
            self.filled = (self.filled + 1).min(SHORT_FOR);
            change = change.or(self.grow(now_ns, round_trip_ns));
        }
        change
    }

    fn raise(&mut self, now_ns: i64, from_ns: i64, to_ns: i64) {
        let calm = match self.calm {
            Some((calm, last)) if now_ns - last < TOGETHER_NS => calm,
            _ => self.at(now_ns),
        };
        self.calm = Some((calm, now_ns));
        (self.from_ns, self.to_ns, self.since_ns) = (from_ns, to_ns, now_ns);
    }

    /// The other end stopped because the line was full: takes back the
    /// raises of the last minute. Nothing plays now, so nothing is heard of
    /// it.
    pub fn line_was_full(&mut self, now_ns: i64) {
        if let Some((calm, last)) = self.calm.take()
            && now_ns - last < TOGETHER_NS
        {
            (self.from_ns, self.to_ns, self.since_ns) = (calm, calm, now_ns);
            self.beyond_told = false;
        }
        self.forget();
    }

    fn cover(&self) -> Option<i64> {
        match self.choice {
            Choice::Preset(preset) => Some(preset.cover_ns()),
            Choice::Fixed(_) => None,
        }
    }

    fn step(&mut self, now_ns: i64, round_trip_ns: i64) -> Option<Change> {
        let wanted = self
            .cover()
            .map(|cover| choose(self.late_most, round_trip_ns, cover, self.ceiling_ns));
        let late = core::mem::take(&mut self.late_most);
        self.forget();
        match wanted {
            Some(to) if to > late && to > self.at(now_ns) => {
                self.raise(now_ns, to, to);
                self.beyond_told = false;
                Some(Change::Stepped(to))
            }
            // A fixed delay stays; past the ceiling there is nothing to do.
            _ if !self.beyond_told => {
                self.beyond_told = true;
                Some(Change::BeyondCeiling)
            }
            _ => None,
        }
    }

    fn grow(&mut self, now_ns: i64, round_trip_ns: i64) -> Option<Change> {
        let cover = self.cover()?;
        if !self.may_bend || self.filled < SHORT_FOR {
            return None;
        }
        // The least late of the ten seconds: short through all of them.
        let least = self.seconds.iter().copied().min()?;
        let most = self.seconds.iter().copied().max()?;
        let to = choose(most, round_trip_ns, cover, self.ceiling_ns);
        if self.is_growing(now_ns) {
            let now = self.at(now_ns);
            if to <= now {
                // What it grew for has passed: held where it is.
                (self.from_ns, self.to_ns) = (now, now);
            }
            return None;
        }
        if self.to_ns - least - 2 * round_trip_ns >= cover / 2 || to <= self.to_ns {
            return None;
        }
        self.raise(now_ns, self.to_ns, to);
        self.filled = 0;
        Some(Change::Growing(to))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_designs_table() {
        for (spread, round_trip, short, normal, safe) in [
            (2, 20, 52, 192, 442),
            (10, 40, 100, 240, 490),
            (40, 80, 210, 350, 600),
        ] {
            for (preset, expected) in [
                (Preset::Short, short),
                (Preset::Normal, normal),
                (Preset::Safe, safe),
            ] {
                let delay = choose(spread * MS, round_trip * MS, preset.cover_ns(), CEILING_NS);
                assert_eq!(delay, expected * MS);
            }
        }
        assert_eq!(choose(0, 0, 10 * MS, CEILING_NS), FLOOR_NS);
        assert_eq!(choose(3 * SECOND, 0, 0, CEILING_NS), CEILING_NS);
    }

    #[test]
    fn a_choice_is_read_from_text() {
        assert_eq!("normal".parse(), Ok(Choice::default()));
        assert_eq!("300".parse(), Ok(Choice::Fixed(300 * MS)));
        for bad in ["", "19", "2001", "-5", "fast", "4294967297"] {
            assert_eq!(bad.parse::<Choice>(), Err(NotADelay), "{bad}");
        }
    }

    #[test]
    fn the_spread_is_the_percentile_behind_the_earliest() {
        let mut spread = Spread::new();
        assert_eq!(spread.figures(), None);
        for n in 0..10_000i64 {
            // 0 to 10 ms, and 5 packets in 10,000 a second late.
            let late = if n % 2000 == 7 {
                SECOND
            } else {
                n * 7919 % 10_000 * 1000
            };
            spread.note(5 * SECOND + 30 * MS + late);
        }
        let (floor, spread) = spread.figures().unwrap();
        assert!((floor - 5 * SECOND - 30 * MS).abs() <= MS);
        assert!((9 * MS..=11 * MS).contains(&spread), "{spread}");
    }

    fn normal() -> Held {
        // Spread 10, round trip 40.
        Held::new(Choice::default(), 240 * MS, CEILING_NS, true, 0)
    }

    /// Feeds 1 ms packets this late; the changes made and when.
    fn feed(held: &mut Held, from: i64, to: i64, late: i64) -> std::vec::Vec<(i64, Change)> {
        (from..to)
            .filter_map(|n| {
                held.packet(n * MS, late * MS, 40 * MS)
                    .map(|change| (n, change))
            })
            .collect()
    }

    #[test]
    fn a_step_within_the_spare_changes_nothing() {
        let mut held = normal();
        assert!(feed(&mut held, 0, 20_000, 10).is_empty());
        assert!(feed(&mut held, 20_000, 60_000, 70).is_empty());
        assert_eq!(held.at(60 * SECOND), 240 * MS);
    }

    #[test]
    fn a_margin_short_for_ten_seconds_grows_the_delay_slowly() {
        let mut held = normal();
        feed(&mut held, 0, 20_000, 10);
        assert!(feed(&mut held, 20_000, 25_000, 100).is_empty(), "too soon");
        assert!(feed(&mut held, 25_000, 40_000, 10).is_empty(), "it passed");
        let changes = feed(&mut held, 40_000, 60_000, 100);
        assert_eq!(changes.len(), 1);
        let (at, change) = changes[0];
        assert_eq!(change, Change::Growing(330 * MS));
        assert!((49_000..52_000).contains(&at), "{at}");
        let begun = at * MS;
        assert_eq!(held.at(begun + 100 * SECOND), 290 * MS);
        assert_eq!(held.at(begun + 180 * SECOND), 330 * MS);
        assert_eq!(held.at(begun + 1000 * SECOND), 330 * MS);
    }

    #[test]
    fn it_stops_growing_when_the_reason_passed() {
        let mut held = normal();
        feed(&mut held, 0, 20_000, 100);
        assert!(held.is_growing(20 * SECOND));
        feed(&mut held, 20_000, 40_000, 5);
        assert!(!held.is_growing(40 * SECOND));
        let delay = held.at(40 * SECOND);
        assert!((250 * MS..258 * MS).contains(&delay), "{delay}");
        assert_eq!(held.at(400 * SECOND), delay);
    }

    #[test]
    fn what_a_full_line_did_to_it_is_taken_back() {
        let mut held = normal();
        for (from, late) in [(0, 10), (1_000, 300), (2_000, 700), (3_000, 1500)] {
            feed(&mut held, from, from + 1_000, late);
        }
        assert_eq!(held.at(4 * SECOND), 1730 * MS);
        held.line_was_full(5 * SECOND);
        assert_eq!(held.at(6 * SECOND), 240 * MS);
        // A raise long before was for another reason.
        feed(&mut held, 10_000, 11_000, 300);
        held.line_was_full(100 * SECOND);
        assert_eq!(held.at(100 * SECOND), 530 * MS);
    }

    #[test]
    fn late_audio_makes_one_step() {
        let mut held = normal();
        feed(&mut held, 0, 1_000, 10);
        let changes = feed(&mut held, 1_000, 9_000, 300);
        assert_eq!(changes, [(1_020, Change::Stepped(530 * MS))]);
    }

    #[test]
    fn a_few_late_packets_do_nothing() {
        let mut held = normal();
        assert!(feed(&mut held, 0, 15, 300).is_empty());
        assert!(feed(&mut held, 15, 16, 10).is_empty());
        assert!(feed(&mut held, 16, 30, 300).is_empty());
    }

    #[test]
    fn a_fixed_delay_never_changes_and_says_so_once() {
        let mut held = Held::new(Choice::Fixed(100 * MS), 100 * MS, CEILING_NS, true, 0);
        assert!(feed(&mut held, 0, 20_000, 99).is_empty());
        let changes = feed(&mut held, 20_000, 22_000, 300);
        assert_eq!(changes, [(20_020, Change::BeyondCeiling)]);
        assert_eq!(held.at(SECOND), 100 * MS);
    }

    #[test]
    fn past_the_ceiling_it_stops_and_says_so() {
        let mut held = normal();
        let changes = feed(&mut held, 0, 1_000, 2_500);
        assert_eq!(changes, [(20, Change::BeyondCeiling)]);
    }

    #[test]
    fn on_common_time_it_never_bends() {
        let mut held = Held::new(Choice::default(), 240 * MS, CEILING_NS, false, 0);
        assert!(feed(&mut held, 0, 60_000, 150).is_empty());
        assert_eq!(feed(&mut held, 60_000, 61_000, 250).len(), 1);
    }
}
